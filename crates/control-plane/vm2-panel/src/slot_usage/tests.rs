use super::*;

fn mk_vm_mirror(id: &str, vm: Value) -> vm2_store::repos::vms::VmMirror {
    vm2_store::repos::vms::VmMirror {
        id: id.into(),
        name: None,
        status: Some("running".into()),
        schedulable: true,
        email: vm.get("email").and_then(Value::as_str).map(str::to_owned),
        account_uuid: vm
            .get("account_uuid")
            .and_then(Value::as_str)
            .map(str::to_owned),
        org_uuid: vm
            .get("org_uuid")
            .and_then(Value::as_str)
            .map(str::to_owned),
        access_token: None,
        refresh_token: None,
        session_key: None,
        oauth_expires_at: None,
        oauth_source: None,
        proxy_id: None,
        claude_code_version: None,
        timezone: None,
        locale: None,
        owner_user_id: vm
            .get("owner_user_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        origin: None,
        encrypted: false,
        file_mtime_ms: None,
        synced_at: None,
        created_at: vm
            .get("created_at")
            .and_then(Value::as_str)
            .map(str::to_owned),
        updated_at: None,
        prompt_mask_override: None,
        vm: Some(vm),
    }
}

fn mk_lifecycle(
    slot_id: &str,
    provider: &str,
    credential_key: &str,
    ext_id: Option<&str>,
    email: Option<&str>,
    owner_user_id: Option<&str>,
) -> vm2_store::repos::credential_lifecycles::Lifecycle {
    vm2_store::repos::credential_lifecycles::Lifecycle {
        lifecycle_id: "lc-1".into(),
        credential_key: credential_key.into(),
        provider: provider.into(),
        auth_method: "oauth".into(),
        slot_id: slot_id.into(),
        slot_code: None,
        external_account_id: ext_id.map(str::to_owned),
        email: email.map(str::to_owned),
        status: "active".into(),
        loaded_at: "2026-12-19T00:00:00.000Z".into(),
        first_used_at: None,
        last_used_at: None,
        ended_at: None,
        end_reason: None,
        active_since: None,
        active_ms: 0,
        last_state: None,
        refresh_count: 0,
        refresh_fail_count: 0,
        last_refreshed_at: None,
        requests: 0,
        success_requests: 0,
        error_requests: 0,
        status_429_count: 0,
        status_401_count: 0,
        status_403_count: 0,
        status_5xx_count: 0,
        status_529_count: 0,
        attempt_errors: 0,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        total_cost: 0.0,
        actual_cost: 0.0,
        duration_ms_sum: 0,
        ttft_ms_sum: 0,
        ttft_count: 0,
        created_at: "2026-12-19T00:00:00.000Z".into(),
        updated_at: "2026-12-19T00:00:00.000Z".into(),
        owner_user_id: owner_user_id.map(str::to_owned),
        load_source: None,
        end_detail: None,
        actor: None,
        last_reason: None,
        last_detail: None,
        usage_source: None,
    }
}

#[test]
fn seal_target_guards_prevent_cross_credential_contamination_on_swaps_and_lagged_mirrors() {
    let now_ms =
        vm2_core::jscompat_local::time::date_parse("2026-12-20T12:00:00.000Z").unwrap() as i64;
    let hist = json!({
        "5h": { "prev": { "start": "2026-12-20T05:00:00.000Z", "end": "2026-12-20T10:00:00.000Z", "used_ratio": 0.7 } }
    });

    let rec_alice = vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord {
        vm_id: "vm-team".into(),
        chatgpt_account_id: Some("org-team-1".into()),
        email: Some("alice@team.com".into()),
        window_history: Some(hist.clone()),
        used_5h_pct: Some(85.0),
        reset_5h_at: Some("2026-12-20T15:00:00.000Z".into()),
        ..Default::default()
    };
    let vm_bob = mk_vm_mirror(
        "vm-team",
        json!({
            "id": "vm-team",
            "platform": "openai",
            "org_uuid": "org-team-1",
            "email": "bob@team.com",
            "codex": { "has_access": true, "chatgpt_account_id": "org-team-1", "email": "bob@team.com" }
        }),
    );
    let lc_bob = mk_lifecycle(
        "vm-team",
        "openai",
        "openai:org-team-1:bob@team.com",
        Some("org-team-1"),
        Some("bob@team.com"),
        None,
    );
    assert!(
        build_codex_seal_target(&rec_alice, Some(&vm_bob), Some(&lc_bob), None, now_ms).is_none(),
        "stale Codex runtime row for Alice must never seal into Bob's credential_key"
    );

    let vm_claude_repurposed = mk_vm_mirror(
        "vm-team",
        json!({
            "id": "vm-team",
            "platform": "anthropic",
            "claude": { "has_access": true, "account_uuid": "acct-cc" }
        }),
    );
    assert!(
        build_codex_seal_target(&rec_alice, Some(&vm_claude_repurposed), None, None, now_ms)
            .is_none(),
        "leftover codex_slot_runtime on Claude slot must be rejected"
    );

    let acc_scoped_old = vm2_store::repos::accounts::AccountRecord {
        account_id: "claude:11111111-1111-4111-8111-222222222222:org-old".into(),
        vm_id: Some("vm-cc".into()),
        email: Some("alice@example.com".into()),
        org_uuid: None,
        name: None,
        platform: "claude".into(),
        kind: "oauth".into(),
        status: "active".into(),
        priority: 50,
        rate_multiplier: 1.0,
        schedulable: true,
        max_concurrency: None,
        concurrency_override: 0,
        max_rpm: 0,
        rpm_override: 0,
        requests: 0,
        tokens_in: 0,
        tokens_out: 0,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        unified: Value::Null,
        last_blocked: Value::Null,
        last_cli_rate_limit: Value::Null,
        window_history: hist.clone(),
        created_at: None,
        updated_at: None,
    };
    let vm_cc_new_org = mk_vm_mirror(
        "vm-cc",
        json!({
            "id": "vm-cc",
            "platform": "anthropic",
            "account_uuid": "11111111-1111-4111-8111-222222222222",
            "org_uuid": "org-new",
            "claude": { "has_access": true, "account_uuid": "11111111-1111-4111-8111-222222222222", "org_uuid": "org-new" }
        }),
    );
    assert!(
        build_claude_seal_target(&acc_scoped_old, Some(&vm_cc_new_org), None, None, now_ms)
            .is_none(),
        "scoped uuid::org-old row must be rejected against org-new even when acc.org_uuid is None"
    );

    let acc_a = vm2_store::repos::accounts::AccountRecord {
        account_id: "acct-a".into(),
        vm_id: Some("vm-lag".into()),
        email: Some("a@example.com".into()),
        org_uuid: Some("org-1".into()),
        ..acc_scoped_old.clone()
    };
    let vm_lagged = mk_vm_mirror(
        "vm-lag",
        json!({
            "id": "vm-lag",
            "platform": "anthropic",
            "account_uuid": "acct-a",
            "org_uuid": "org-1",
            "claude": { "has_access": true, "account_uuid": "acct-a", "org_uuid": "org-1" }
        }),
    );
    let lc_new_b = mk_lifecycle(
        "vm-lag",
        "anthropic",
        "claude:acct-b",
        Some("acct-b"),
        Some("b@example.com"),
        None,
    );
    assert!(
        build_claude_seal_target(&acc_a, Some(&vm_lagged), Some(&lc_new_b), None, now_ms).is_none(),
        "stale accounts row must never be sealed under newly swapped credential_key when vms mirror lags"
    );

    let vm_tenant_2 = mk_vm_mirror(
        "vm-lag",
        json!({
            "id": "vm-lag",
            "platform": "anthropic",
            "account_uuid": "acct-a",
            "org_uuid": "org-1",
            "owner_user_id": "tenant-2",
            "created_at": "2026-12-15T00:00:00.000Z",
            "claude": { "has_access": true, "account_uuid": "acct-a", "org_uuid": "org-1" }
        }),
    );
    let lc_foreign = mk_lifecycle(
        "vm-lag",
        "anthropic",
        "claude:foreign-key",
        Some("acct-a"),
        Some("a@example.com"),
        Some("tenant-1"),
    );
    let target = build_claude_seal_target(
        &acc_a,
        Some(&vm_tenant_2),
        Some(&lc_foreign),
        effective_owner_since_ms(Some("2026-12-10T00:00:00.000Z"), Some(&vm_tenant_2)),
        now_ms,
    )
    .expect("valid target with foreign lifecycle ignored");
    assert_eq!(target.credential_key, "anthropic:acct-a");
    assert_eq!(target.lifecycle_id, None);
    assert_eq!(target.owner_user_id.as_deref(), Some("tenant-2"));
    assert_eq!(target.owner_since_ms, None);
}

#[test]
fn persisted_summary_dominates_skips_redundant_writes_and_allows_upgrades() {
    let base = build_summary_record(
        "vm-01",
        "anthropic:acct-1",
        "anthropic",
        None,
        None,
        "5h",
        "2026-12-20T05:00:00.000Z",
        "2026-12-20T10:00:00.000Z",
        vm2_store::repos::credential_window_summaries::WINDOW_STATUS_OPEN,
        0.5,
        &json!({ "requests": 10, "total_cost": 10.0, "input_tokens": 1000 }),
        0,
        false,
        None,
        "2026-12-20T08:00:00.000Z",
    );
    assert!(persisted_summary_dominates(
        std::slice::from_ref(&base),
        &base
    ));

    let mut closed = base.clone();
    closed.status = vm2_store::repos::credential_window_summaries::WINDOW_STATUS_CLOSED.into();
    assert!(!persisted_summary_dominates(
        std::slice::from_ref(&base),
        &closed
    ));

    let mut cov_up = base.clone();
    cov_up.coverage_complete = true;
    assert!(!persisted_summary_dominates(
        std::slice::from_ref(&base),
        &cov_up
    ));

    let mut grown = base.clone();
    grown.total_cost = 12.0;
    assert!(!persisted_summary_dominates(
        std::slice::from_ref(&base),
        &grown
    ));
}
