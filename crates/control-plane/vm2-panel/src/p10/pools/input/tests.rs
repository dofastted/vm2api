use serde_json::json;

#[test]
fn foreign_session_override_inherits_and_survives_partial_updates() {
    use super::validate_pool_input;
    let pool = json!({"name":"Claude", "slug":"claude", "provider_scope":"anthropic", "system_prompt_mode":"inherit_global", "reject_foreign_session":"observe"});
    let patched = validate_pool_input(&json!({"name":"Renamed"}), Some(&pool), &json!({})).unwrap();
    assert_eq!(patched["reject_foreign_session"], "observe");
    for v in [
        json!(null),
        json!("off"),
        json!("observe"),
        json!("enforce"),
    ] {
        let out = validate_pool_input(
            &json!({"reject_foreign_session":v}),
            Some(&pool),
            &json!({}),
        )
        .unwrap();
        assert_eq!(out["reject_foreign_session"], v);
    }
    assert!(
        validate_pool_input(
            &json!({"reject_foreign_session":true}),
            Some(&pool),
            &json!({})
        )
        .is_err()
    );
}

#[test]
fn zero_inject_thinking_signature_replace_mode_validates_and_normalizes() {
    use super::validate_pool_input;

    let created = validate_pool_input(
            &json!({"name": "ZeroPool", "provider_scope": "anthropic", "system_prompt_mode": "zero_inject"}),
            None,
            &json!({}),
        )
        .unwrap();
    assert_eq!(created["thinking_signature_replace_mode"], "inherit");

    for mode in ["on", "off", "inherit"] {
        let out = validate_pool_input(
            &json!({
                "name": "ZeroPool",
                "provider_scope": "anthropic",
                "system_prompt_mode": "zero_inject",
                "thinking_signature_replace_mode": mode
            }),
            None,
            &json!({}),
        )
        .unwrap();
        assert_eq!(out["thinking_signature_replace_mode"], mode);
    }

    let existing_zero = json!({
        "name": "ZeroPool",
        "slug": "zero-pool",
        "provider_scope": "anthropic",
        "system_prompt_mode": "zero_inject",
        "thinking_signature_replace_mode": "on"
    });
    let renamed = validate_pool_input(
        &json!({"name": "ZeroPool2"}),
        Some(&existing_zero),
        &json!({}),
    )
    .unwrap();
    assert_eq!(renamed["thinking_signature_replace_mode"], "on");

    let switched_official = validate_pool_input(
        &json!({"system_prompt_mode": "official"}),
        Some(&existing_zero),
        &json!({}),
    )
    .unwrap();
    assert_eq!(
        switched_official["thinking_signature_replace_mode"],
        "inherit"
    );

    let official_with_on = validate_pool_input(
        &json!({
            "name": "OfficialPool",
            "provider_scope": "anthropic",
            "system_prompt_mode": "official",
            "thinking_signature_replace_mode": "on"
        }),
        None,
        &json!({}),
    )
    .unwrap();
    assert_eq!(
        official_with_on["thinking_signature_replace_mode"],
        "inherit"
    );

    let err = validate_pool_input(
        &json!({
            "name": "ZeroPool",
            "provider_scope": "anthropic",
            "system_prompt_mode": "zero_inject",
            "thinking_signature_replace_mode": "bogus"
        }),
        None,
        &json!({}),
    )
    .unwrap_err();
    assert_eq!(err.code, "invalid_thinking_signature_replace_mode");
}

#[test]
fn service_tier_policy_validates_openai_only_and_rejects_non_openai_overrides() {
    use super::validate_pool_input;

    let created = validate_pool_input(
        &json!({"name": "OpenAIPool", "provider_scope": "openai"}),
        None,
        &json!({}),
    )
    .unwrap();
    assert_eq!(created["service_tier_policy"], "follow_client");

    for policy in ["follow_client", "force_fast", "force_standard"] {
        let out = validate_pool_input(
            &json!({
                "name": "OpenAIPool",
                "provider_scope": "openai",
                "service_tier_policy": policy
            }),
            None,
            &json!({}),
        )
        .unwrap();
        assert_eq!(out["service_tier_policy"], policy);
    }

    let existing = json!({
        "name": "OpenAIPool",
        "slug": "openai-pool",
        "provider_scope": "openai",
        "system_prompt_mode": "passthrough",
        "service_tier_policy": "force_fast"
    });
    let renamed =
        validate_pool_input(&json!({"name": "OpenAIPool2"}), Some(&existing), &json!({})).unwrap();
    assert_eq!(renamed["service_tier_policy"], "force_fast");

    for policy in [json!("unknown"), json!(["force_fast"]), json!([])] {
        let err = validate_pool_input(
            &json!({ "service_tier_policy": policy }),
            Some(&existing),
            &json!({}),
        )
        .unwrap_err();
        assert_eq!(err.code, "invalid_service_tier_policy");
    }

    for scope in ["anthropic", "google", "mixed", "api"] {
        for policy in ["force_fast", "force_standard"] {
            let err = validate_pool_input(
                &json!({
                    "name": format!("Pool-{scope}"),
                    "provider_scope": scope,
                    "service_tier_policy": policy
                }),
                None,
                &json!({}),
            )
            .unwrap_err();
            assert_eq!(err.code, "pool_service_tier_unsupported_provider");
        }
        let default_ok = validate_pool_input(
            &json!({
                "name": format!("Pool-{scope}-ok"),
                "provider_scope": scope,
                "service_tier_policy": "follow_client"
            }),
            None,
            &json!({}),
        )
        .unwrap();
        assert_eq!(default_ok["service_tier_policy"], "follow_client");
    }

    let bad = validate_pool_input(
        &json!({
            "name": "OpenAIPool",
            "provider_scope": "openai",
            "service_tier_policy": "ultra_fast"
        }),
        None,
        &json!({}),
    )
    .unwrap_err();
    assert_eq!(bad.code, "invalid_service_tier_policy");
}

#[test]
fn pool_input_intra_tier_strategy_defaults_to_inherit_preserves_existing_and_validates() {
    use super::validate_pool_input;

    assert_eq!(
        vm2_store::repos::scheduler_pools::DEFAULT_INTRA_TIER_STRATEGY,
        "inherit"
    );
    let created = validate_pool_input(&json!({ "name": "New Pool" }), None, &json!({})).unwrap();
    assert_eq!(created.get("intra_tier_strategy"), Some(&json!("inherit")));

    for raw in [json!(null), json!(""), json!("inherit"), json!(" InHeRiT ")] {
        let out = validate_pool_input(
            &json!({ "name": "Inherit Pool", "intra_tier_strategy": raw }),
            None,
            &json!({}),
        )
        .unwrap();
        assert_eq!(
            out.get("intra_tier_strategy"),
            Some(&json!("inherit")),
            "raw={raw}"
        );
    }

    for explicit in [
        "least_inflight_swrr",
        "balanced",
        "quota_balanced",
        "fill",
        "cache_first",
        "ordered",
    ] {
        let existing = json!({
            "name": "Existing",
            "slug": "existing",
            "provider_scope": "anthropic",
            "system_prompt_mode": "inherit_global",
            "intra_tier_strategy": explicit,
        });
        let patched = validate_pool_input(
            &json!({ "name": "Existing 2" }),
            Some(&existing),
            &json!({}),
        )
        .unwrap();
        assert_eq!(
            patched.get("intra_tier_strategy"),
            Some(&json!(explicit)),
            "must preserve {explicit} when omitted on PATCH"
        );

        let reset = validate_pool_input(
            &json!({ "intra_tier_strategy": null }),
            Some(&existing),
            &json!({}),
        )
        .unwrap();
        assert_eq!(reset.get("intra_tier_strategy"), Some(&json!("inherit")));
    }

    for invalid in [json!("bogus"), json!(123), json!(true)] {
        let err = validate_pool_input(
            &json!({ "name": "Bad Pool", "intra_tier_strategy": invalid }),
            None,
            &json!({}),
        )
        .unwrap_err();
        assert_eq!(err.code, "invalid_intra_tier_strategy", "invalid={invalid}");
    }
}
