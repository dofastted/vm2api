use super::*;
use vm2_store::repos::credential_window_summaries::{
    WINDOW_STATUS_CLOSED, WINDOW_STATUS_OPEN, WindowSummaryRecord,
};

#[allow(clippy::too_many_arguments)]
fn persisted_row(
    slot: &str,
    cred: &str,
    kind: &str,
    start: &str,
    end: &str,
    status: &str,
    used_ratio: f64,
    total_cost: f64,
    coverage_complete: bool,
) -> WindowSummaryRecord {
    let mut r = WindowSummaryRecord {
        slot_id: slot.into(),
        credential_key: cred.into(),
        window_kind: kind.into(),
        window_start: start.into(),
        window_end: end.into(),
        provider: "anthropic".into(),
        owner_user_id: None,
        lifecycle_id: None,
        status: status.into(),
        used_ratio,
        requests: 40,
        success_requests: 39,
        error_requests: 1,
        input_tokens: 1_000_000,
        output_tokens: 200_000,
        cache_read_tokens: 3_000_000,
        cache_creation_tokens: 100_000,
        total_tokens: 4_300_000,
        input_cost: total_cost * 0.3,
        output_cost: total_cost * 0.5,
        cache_read_cost: total_cost * 0.1,
        cache_creation_cost: total_cost * 0.1,
        total_cost,
        unpriced: 0,
        estimated_total_usd: None,
        coverage_complete,
        closed_at: (status == WINDOW_STATUS_CLOSED).then(|| end.into()),
        updated_at: end.into(),
    };
    r.estimated_total_usd = r.compute_estimated_total_usd();
    r
}

#[test]
fn detail_prefers_per_account_window_starts_over_fleet_min_and_computes_7d_projection() {
    let now = super::super::js::date_parse("2026-12-20T12:00:00.000Z").unwrap();
    let raw = json!({
        "id": "vm-01",
        "platform": "anthropic",
        "claude": { "has_access": true, "account_uuid": "acct-a", "email": "a@example.com" }
    });
    let inputs = ListInputs {
        account_snapshot: Some(json!({
            "accounts": [{
                "account_id": "acct-a",
                "vm_id": "vm-01",
                "unified": {
                    "headers": {
                        "5h": { "utilization": 0.5, "reset": "2026-12-20T15:00:00.000Z", "status": "allowed" },
                        "7d": { "utilization": 0.02, "reset": "2026-12-26T00:00:00.000Z", "status": "allowed" }
                    }
                },
                "window_history": {
                    "5h": { "prev": { "start": "2026-12-20T05:00:00.000Z", "end": "2026-12-20T10:00:00.000Z", "used_ratio": 0.8 } },
                    "7d": { "prev": { "start": "2026-12-12T00:00:00.000Z", "end": "2026-12-19T00:00:00.000Z", "used_ratio": 0.5 } }
                }
            }]
        })),
        billing: Some(json!({
            "log_coverage_start": "2026-12-10T00:00:00.000Z",
            "window_5h_start": "2026-12-20T07:00:00.000Z",
            "window_7d_start": "2026-12-13T00:00:00.000Z",
            "accounts": [{
                "account_id": "acct-a",
                "vm_id": "vm-01",
                "window_5h_start": "2026-12-20T10:00:00.000Z",
                "window_7d_start": "2026-12-19T00:00:00.000Z",
                "window_5h_cost": 12.0,
                "window_5h_tokens": 500000,
                "window_5h": { "requests": 10, "total_cost": 12.0, "input_tokens": 500000 },
                "window_7d_cost": 5.0,
                "window_7d_tokens": 200000,
                "window_7d": { "requests": 4, "total_cost": 5.0, "input_tokens": 200000 },
                "total_cost": 100.0
            }]
        })),
        ..Default::default()
    };
    let mut facts = DetailFacts::default();
    facts.prev_window_costs.insert(
        "7d".into(),
        json!({ "requests": 120, "total_cost": 100.0, "input_tokens": 2000000, "unpriced": 0 }),
    );
    let detail = build_vm_detail(
        "vm-01",
        Some(&raw),
        &[],
        &inputs,
        &facts,
        "admin",
        None,
        false,
        now,
    )
    .unwrap();
    let billing = &detail["data"]["billing"];
    assert_eq!(
        billing["window_5h_start"],
        json!("2026-12-20T10:00:00.000Z")
    );
    assert_eq!(
        billing["window_7d_start"],
        json!("2026-12-19T00:00:00.000Z")
    );
    assert_eq!(billing["window_5h_projection"]["source"], json!("current"));
    assert_eq!(billing["window_5h_projection"]["total_usd"], json!(24));
    assert_eq!(billing["window_5h_projection"]["remaining_usd"], json!(12));
    assert_eq!(billing["window_7d_projection"]["source"], json!("previous"));
    assert_eq!(billing["window_7d_projection"]["total_usd"], json!(200));
    assert_eq!(billing["window_7d_projection"]["remaining_usd"], json!(195));
    assert_eq!(
        billing["cycle_comparison"]["storage"],
        json!("summary_only")
    );
    assert_eq!(
        billing["cycle_comparison"]["window_7d"]["delta"]["cost_diff_usd"],
        json!(-95)
    );
}

#[test]
fn persisted_summaries_survive_empty_logs_and_short_retention_without_log_gap() {
    let now = super::super::js::date_parse("2026-12-20T12:00:00.000Z").unwrap();
    let raw = json!({
        "id": "vm-02",
        "platform": "anthropic",
        "claude": { "has_access": true, "account_uuid": "acct-b", "email": "b@example.com" }
    });
    let inputs = ListInputs {
        account_snapshot: Some(json!({
            "accounts": [{
                "account_id": "acct-b",
                "vm_id": "vm-02",
                "unified": {
                    "headers": {
                        "5h": { "utilization": 0.4, "reset": "2026-12-20T15:00:00.000Z", "status": "allowed" },
                        "7d": { "utilization": 0.5, "reset": "2026-12-25T00:00:00.000Z", "status": "allowed" }
                    }
                }
            }]
        })),
        billing: Some(json!({
            "log_coverage_start": "2026-12-20T10:30:00.000Z",
            "accounts": []
        })),
        ..Default::default()
    };
    let facts = DetailFacts {
        persisted_window_summaries: vec![
            persisted_row(
                "vm-02",
                "anthropic:acct-b",
                "5h",
                "2026-12-20T10:00:00.000Z",
                "2026-12-20T15:00:00.000Z",
                WINDOW_STATUS_OPEN,
                0.4,
                8.0,
                true,
            ),
            persisted_row(
                "vm-02",
                "anthropic:acct-b",
                "5h",
                "2026-12-20T05:00:00.000Z",
                "2026-12-20T10:00:00.000Z",
                WINDOW_STATUS_CLOSED,
                0.8,
                16.0,
                true,
            ),
            persisted_row(
                "vm-02",
                "anthropic:acct-b",
                "7d",
                "2026-12-18T00:00:00.000Z",
                "2026-12-25T00:00:00.000Z",
                WINDOW_STATUS_OPEN,
                0.5,
                120.0,
                true,
            ),
            persisted_row(
                "vm-02",
                "anthropic:acct-b",
                "7d",
                "2026-12-11T00:00:00.000Z",
                "2026-12-18T00:00:00.000Z",
                WINDOW_STATUS_CLOSED,
                0.9,
                180.0,
                true,
            ),
        ],
        ..Default::default()
    };
    let scope = detail_billing_scope(&raw, &inputs, &facts, "admin", None, false, now);
    assert!(scope.reads_window_summaries());
    assert_eq!(scope.credential_key.as_deref(), Some("anthropic:acct-b"));

    let detail = build_vm_detail(
        "vm-02",
        Some(&raw),
        &[],
        &inputs,
        &facts,
        "admin",
        None,
        false,
        now,
    )
    .unwrap();
    let vm = &detail["data"]["vm"];
    let billing = &detail["data"]["billing"];
    assert!(billing.is_object());
    assert_eq!(vm["estimate_5h"]["status"], json!("ok"));
    assert_eq!(vm["estimate_5h"]["total_usd"], json!(20));
    assert_eq!(vm["estimate_7d"]["status"], json!("ok"));
    assert_eq!(vm["estimate_7d"]["total_usd"], json!(240));
    assert_eq!(billing["prev_window_5h"]["total_cost"], json!(16));
    assert_eq!(billing["prev_window_5h"]["source"], json!("persisted"));
    assert_eq!(billing["prev_window_7d"]["total_cost"], json!(180));
    assert_eq!(billing["window_7d_projection"]["total_usd"], json!(240));
    assert_eq!(billing["window_7d_projection"]["remaining_usd"], json!(120));
}

#[test]
fn codex_detail_reads_window_history_from_codex_runtime_and_unbound_slot_has_no_cred_key() {
    let now = super::super::js::date_parse("2026-12-20T12:00:00.000Z").unwrap();
    let raw_codex = json!({
        "id": "vm-cx-1",
        "platform": "openai",
        "codex": {
            "has_access": true,
            "chatgpt_account_id": "org-1",
            "email": "cx@example.com",
            "window_history": {
                "5h": { "prev": { "start": "2026-12-20T05:00:00.000Z", "end": "2026-12-20T10:00:00.000Z", "used_ratio": 0.75 } },
                "7d": { "prev": { "start": "2026-12-13T00:00:00.000Z", "end": "2026-12-20T00:00:00.000Z", "used_ratio": 0.6 } }
            }
        }
    });
    let scope = detail_billing_scope(
        &raw_codex,
        &ListInputs::default(),
        &DetailFacts::default(),
        "admin",
        None,
        false,
        now,
    );
    assert_eq!(scope.closed_windows.len(), 2);
    assert_eq!(scope.credential_key.as_deref(), Some("openai:org-1"));

    let unbound = json!({
        "id": "vm-empty",
        "platform": "anthropic",
        "claude": { "has_access": false }
    });
    let unbound_scope = detail_billing_scope(
        &unbound,
        &ListInputs::default(),
        &DetailFacts::default(),
        "admin",
        None,
        false,
        now,
    );
    assert_eq!(unbound_scope.credential_key, None);
}

#[test]
fn closed_window_recomputes_estimate_on_cost_growth_and_invalidates_on_unpriced() {
    let now = super::super::js::date_parse("2026-12-20T12:00:00.000Z").unwrap();
    let history = json!({
        "5h": {
            "prev": {
                "start": "2026-12-20T05:00:00.000Z",
                "end": "2026-12-20T10:00:00.000Z",
                "used_ratio": 0.5
            }
        }
    });
    let persisted = persisted_row(
        "vm-01",
        "anthropic:acct-a",
        "5h",
        "2026-12-20T05:00:00.000Z",
        "2026-12-20T10:00:00.000Z",
        WINDOW_STATUS_CLOSED,
        0.5,
        10.0,
        true,
    );
    assert_eq!(persisted.estimated_total_usd, Some(20.0));

    let mut prev_costs = Map::new();
    prev_costs.insert(
        "5h".into(),
        json!({ "requests": 50, "total_cost": 15.0, "unpriced": 0 }),
    );
    let facts_grown = DetailFacts {
        prev_window_costs: prev_costs,
        persisted_window_summaries: vec![persisted.clone()],
        ..Default::default()
    };
    let v_grown = closed_window_view(
        Some(&history),
        "5h",
        Some(&json!("2026-12-20T15:00:00.000Z")),
        None,
        None,
        &facts_grown,
        now,
    );
    assert_eq!(v_grown["total_cost"], json!(15));
    assert_eq!(v_grown["estimated_total_usd"], json!(30));

    let mut prev_costs_unp = Map::new();
    prev_costs_unp.insert(
        "5h".into(),
        json!({ "requests": 51, "total_cost": 15.0, "unpriced": 1 }),
    );
    let facts_unp = DetailFacts {
        prev_window_costs: prev_costs_unp,
        persisted_window_summaries: vec![persisted],
        ..Default::default()
    };
    let v_unp = closed_window_view(
        Some(&history),
        "5h",
        Some(&json!("2026-12-20T15:00:00.000Z")),
        None,
        None,
        &facts_unp,
        now,
    );
    assert_eq!(v_unp["unpriced"], json!(1));
    assert_eq!(v_unp["estimated_total_usd"], Value::Null);
}

#[test]
fn open_cycle_preserves_persisted_ratio_when_live_utilization_is_transiently_null() {
    let now = super::super::js::date_parse("2026-12-20T12:00:00.000Z").unwrap();
    let raw = json!({
        "id": "vm-03",
        "platform": "anthropic",
        "claude": { "has_access": true, "account_uuid": "acct-c", "email": "c@example.com" }
    });
    let inputs = ListInputs {
        account_snapshot: Some(json!({
            "accounts": [{
                "account_id": "acct-c",
                "vm_id": "vm-03",
                "unified": {
                    "headers": {
                        "5h": { "utilization": null, "reset": "2026-12-20T15:00:00.000Z", "status": "allowed" }
                    }
                }
            }]
        })),
        ..Default::default()
    };
    let facts = DetailFacts {
        persisted_window_summaries: vec![persisted_row(
            "vm-03",
            "anthropic:acct-c",
            "5h",
            "2026-12-20T10:00:00.000Z",
            "2026-12-20T15:00:00.000Z",
            WINDOW_STATUS_OPEN,
            0.4,
            8.0,
            true,
        )],
        ..Default::default()
    };
    let detail = build_vm_detail(
        "vm-03",
        Some(&raw),
        &[],
        &inputs,
        &facts,
        "admin",
        None,
        false,
        now,
    )
    .unwrap();
    assert_eq!(detail["data"]["vm"]["estimate_5h"]["status"], json!("ok"));
    assert_eq!(detail["data"]["vm"]["estimate_5h"]["total_usd"], json!(20));
    assert_eq!(
        detail["data"]["billing"]["cycle_comparison"]["window_5h"]["current"]["used_ratio"],
        json!(0.4)
    );
}

mod history {
    use super::*;

    #[test]
    fn recent_cycles_and_partial_rollup_gap_and_loaded_at_scope_work() {
        let now = super::super::js::date_parse("2026-12-20T12:00:00.000Z").unwrap();
        let raw = json!({
            "id": "vm-04",
            "platform": "anthropic",
            "claude": { "has_access": true, "account_uuid": "acct-d", "email": "d@example.com" }
        });
        let inputs = ListInputs {
            account_snapshot: Some(json!({
                "accounts": [{
                    "account_id": "acct-d",
                    "vm_id": "vm-04",
                    "unified": {
                        "headers": {
                            "5h": { "utilization": 0.25, "reset": "2026-12-20T15:00:00.000Z", "status": "allowed" },
                            "7d": { "utilization": 0.30, "reset": "2026-12-27T00:00:00.000Z", "status": "allowed" }
                        }
                    },
                    "window_history": {
                        "5h": { "prev": { "start": "2026-12-20T05:23:00.000Z", "end": "2026-12-20T10:23:00.000Z", "used_ratio": 0.5 } }
                    }
                }]
            })),
            billing: Some(json!({
                "log_coverage_start": "2026-12-01T00:00:00.000Z",
                "accounts": []
            })),
            ..Default::default()
        };
        let mut prev_costs = Map::new();
        prev_costs.insert(
            "5h".into(),
            json!({ "requests": 10, "total_cost": 12.0, "unpriced": 0, "partial_rollup_gap": true }),
        );
        let facts = DetailFacts {
            lifecycle_detail: Some(json!({
                "credential_lifecycle": {
                    "lifecycle_id": "lc-d",
                    "credential_key": "anthropic:acct-d",
                    "loaded_at": "2026-12-20T08:00:00.000Z"
                }
            })),
            prev_window_costs: prev_costs,
            persisted_window_summaries: vec![
                persisted_row(
                    "vm-04",
                    "anthropic:acct-d",
                    "5h",
                    "2026-12-20T10:00:00.000Z",
                    "2026-12-20T15:00:00.000Z",
                    WINDOW_STATUS_OPEN,
                    0.25,
                    5.0,
                    true,
                ),
                persisted_row(
                    "vm-04",
                    "anthropic:acct-d",
                    "7d",
                    "2026-12-06T00:00:00.000Z",
                    "2026-12-13T00:00:00.000Z",
                    WINDOW_STATUS_CLOSED,
                    0.7,
                    140.0,
                    true,
                ),
                persisted_row(
                    "vm-04",
                    "anthropic:acct-d",
                    "7d",
                    "2026-12-13T00:00:00.000Z",
                    "2026-12-20T00:00:00.000Z",
                    WINDOW_STATUS_CLOSED,
                    0.8,
                    160.0,
                    true,
                ),
            ],
            ..Default::default()
        };
        let scope = detail_billing_scope(&raw, &inputs, &facts, "admin", None, true, now);
        assert_eq!(
            scope.credential_loaded_at_ms,
            Some(super::super::js::date_parse("2026-12-20T08:00:00.000Z").unwrap() as i64)
        );
        let detail = build_vm_detail(
            "vm-04",
            Some(&raw),
            &[],
            &inputs,
            &facts,
            "admin",
            None,
            true,
            now,
        )
        .unwrap();
        let billing = &detail["data"]["billing"];
        assert_eq!(billing["prev_window_5h"]["coverage_complete"], json!(false));
        assert_eq!(
            billing["prev_window_5h"]["estimated_total_usd"],
            Value::Null
        );
        assert_eq!(billing["cycle_comparison"]["recent_cycles_5h"], json!([]));
        let r7 = billing["cycle_comparison"]["recent_cycles_7d"]
            .as_array()
            .expect("recent_cycles_7d array");
        assert_eq!(r7.len(), 2);
        assert_eq!(r7[0]["start"], json!("2026-12-13T00:00:00.000Z"));
        assert_eq!(r7[0]["total_cost"], json!(160));
        assert_eq!(r7[0]["estimated_total_usd"], json!(200));
        assert_eq!(r7[1]["start"], json!("2026-12-06T00:00:00.000Z"));
        assert_eq!(r7[1]["total_cost"], json!(140));
    }

    #[test]
    fn reused_and_unbound_slots_never_leak_prior_window_history_or_mismatched_scoped_key() {
        let now = super::super::js::date_parse("2026-12-20T12:00:00.000Z").unwrap();
        let stale_history = json!({
            "5h": { "prev": { "start": "2026-12-20T05:00:00.000Z", "end": "2026-12-20T10:00:00.000Z", "used_ratio": 0.65 } }
        });

        let unbound = json!({
            "id": "vm-unbound",
            "platform": "anthropic",
            "claude": { "has_access": false }
        });
        let unbound_inputs = ListInputs {
            account_snapshot: Some(json!({
                "accounts": [{ "account_id": "vm-unbound", "vm_id": "vm-unbound", "window_history": stale_history }]
            })),
            ..Default::default()
        };
        let unbound_scope = detail_billing_scope(
            &unbound,
            &unbound_inputs,
            &DetailFacts::default(),
            "admin",
            None,
            false,
            now,
        );
        assert_eq!(unbound_scope.credential_key, None);
        assert!(unbound_scope.closed_windows.is_empty());
        let unbound_detail = build_vm_detail(
            "vm-unbound",
            Some(&unbound),
            &[],
            &unbound_inputs,
            &DetailFacts::default(),
            "admin",
            None,
            false,
            now,
        )
        .unwrap();
        assert_eq!(unbound_detail["data"]["billing"], Value::Null);

        let reused = json!({
            "id": "vm-reused",
            "platform": "openai",
            "codex": {
                "has_access": true,
                "chatgpt_account_id": "org-team-1",
                "email": "member-c@example.com",
                "window_history": stale_history
            }
        });
        let reused_facts = DetailFacts {
            lifecycle_detail: Some(json!({
                "credential_lifecycle": {
                    "lifecycle_id": "lc-c",
                    "credential_key": "openai:org-team-1:member-c@example.com",
                    "loaded_at": "2026-12-20T10:30:00.000Z"
                }
            })),
            ..Default::default()
        };
        let reused_inputs = ListInputs {
            billing: Some(
                json!({ "log_coverage_start": "2026-12-01T00:00:00.000Z", "accounts": [] }),
            ),
            ..Default::default()
        };
        let reused_scope = detail_billing_scope(
            &reused,
            &reused_inputs,
            &reused_facts,
            "admin",
            None,
            true,
            now,
        );
        assert!(
            reused_scope.closed_windows.is_empty(),
            "prior credential's closed window must be skipped when loaded_at > end"
        );
        let reused_detail = build_vm_detail(
            "vm-reused",
            Some(&reused),
            &[],
            &reused_inputs,
            &reused_facts,
            "admin",
            None,
            true,
            now,
        )
        .unwrap();
        assert_eq!(reused_detail["data"]["billing"], Value::Null);

        let mid_facts = DetailFacts {
            lifecycle_detail: Some(json!({
                "credential_lifecycle": {
                    "lifecycle_id": "lc-b",
                    "credential_key": "openai:org-team-1:member-b@example.com",
                    "loaded_at": "2026-12-20T08:00:00.000Z"
                }
            })),
            prev_window_costs: {
                let mut m = Map::new();
                m.insert(
                    "5h".into(),
                    json!({ "requests": 4, "total_cost": 12.0, "unpriced": 0 }),
                );
                m
            },
            ..Default::default()
        };
        let mid_detail = build_vm_detail(
            "vm-reused",
            Some(&reused),
            &[],
            &reused_inputs,
            &mid_facts,
            "admin",
            None,
            true,
            now,
        )
        .unwrap();
        assert_eq!(
            mid_detail["data"]["billing"]["prev_window_5h"]["coverage_complete"],
            json!(false)
        );
        assert_eq!(
            mid_detail["data"]["billing"]["prev_window_5h"]["estimated_total_usd"],
            Value::Null
        );

        let scoped_raw = json!({
            "id": "vm-scoped",
            "platform": "anthropic",
            "claude": { "has_access": true }
        });
        let scoped_inputs = ListInputs {
            account_snapshot: Some(json!({
                "accounts": [{
                    "account_id": "claude:11111111-1111-4111-8111-222222222222:org-alpha",
                    "vm_id": "vm-scoped",
                    "unified": {
                        "headers": {
                            "5h": { "utilization": 0.25, "reset": "2026-12-20T15:00:00.000Z", "status": "allowed" }
                        }
                    }
                }]
            })),
            ..Default::default()
        };
        let scoped_scope = detail_billing_scope(
            &scoped_raw,
            &scoped_inputs,
            &DetailFacts::default(),
            "admin",
            None,
            false,
            now,
        );
        assert_eq!(
            scoped_scope.credential_key.as_deref(),
            Some("anthropic:11111111-1111-4111-8111-222222222222")
        );
    }
}
