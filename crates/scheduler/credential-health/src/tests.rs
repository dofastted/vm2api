use serde::Deserialize;
use serde_json::{Value, json};

use crate::adapters::{Origin, claude, codex, gemini};
use crate::*;

#[derive(Deserialize)]
struct Case {
    name: String,
    initial: Initial,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Initial {
    channel: Channel,
    operator_pause: Option<OperatorPause>,
}

#[derive(Deserialize)]
struct Step {
    now_ms: u64,
    #[serde(flatten)]
    origin: Origin,
    raw: Option<Value>,
    signals: Option<Vec<Signal>>,
    expected: Value,
    #[serde(default)]
    expected_import_generation: Option<Value>,
    expected_events: Option<Vec<Value>>,
}

fn assert_recovery_contract(verdict: &Verdict) {
    for finding in &verdict.findings {
        assert_eq!(
            finding.recovery == Recovery::Manual,
            finding.code == AccountBanned
        );
        match finding.recovery {
            Recovery::Manual => assert_eq!(verdict.credential, CredentialState::Banned),
            Recovery::Auto { .. } => {
                assert!(matches!(finding.axis, Axis::Capacity | Axis::Operator))
            }
            Recovery::Probe { .. } => {
                assert!(
                    finding.axis == Axis::Path
                        || finding.code == AuthRejected
                        || finding.code == BanSuspected
                )
            }
            Recovery::UserAction { .. } => assert_eq!(finding.axis, Axis::Credential),
        }
    }
    let expected_quarantined = matches!(
        verdict.credential,
        CredentialState::SuspectedBan { .. }
            | CredentialState::NeedsUserAction { .. }
            | CredentialState::Revoked
            | CredentialState::Banned
    );
    assert_eq!(verdict.quarantined, expected_quarantined);
    if expected_quarantined {
        assert!(
            verdict
                .findings
                .iter()
                .any(|finding| finding.axis == Axis::Credential)
        );
    }
    if verdict
        .capacity
        .iter()
        .any(|state| *state != CapacityState::Ok)
    {
        assert!(
            verdict
                .findings
                .iter()
                .any(|finding| finding.axis == Axis::Capacity)
        );
    }
    if verdict.path != PathState::Ok {
        assert!(
            verdict
                .findings
                .iter()
                .any(|finding| finding.axis == Axis::Path)
        );
    }
}

#[test]
fn golden() {
    let cases: Vec<Case> = serde_json::from_str(include_str!(
        "../../../../test/fixtures/credential-health-golden.json"
    ))
    .unwrap();
    for case in cases {
        let mut state =
            HealthState::new(case.initial.channel).with_operator_pause(case.initial.operator_pause);
        for (index, step) in case.steps.into_iter().enumerate() {
            let label = format!("{} step {}", case.name, index + 1);
            let origin = step.origin;
            let observation = match (step.signals, step.raw) {
                (Some(signals), None) => Observation {
                    channel: origin.channel,
                    source: origin.source,
                    observed_at_ms: origin.observed_at_ms,
                    signals,
                },
                (None, Some(raw)) => match origin.channel.platform() {
                    Platform::Claude => {
                        claude::observe(origin, &serde_json::from_value(raw).unwrap())
                    }
                    Platform::Gemini => {
                        gemini::observe(origin, &serde_json::from_value(raw).unwrap())
                    }
                    Platform::Codex => {
                        let raw: codex::Evidence = serde_json::from_value(raw).unwrap();
                        if let Some(expected) = step.expected_import_generation {
                            let health = raw.health.as_ref().unwrap();
                            let generation = codex::import_generation(raw.http.http_status, health);
                            assert_eq!(
                                json!({ "value": generation }),
                                expected,
                                "{label} import generation"
                            );
                        }
                        codex::observe(origin, &raw)
                    }
                },
                _ => panic!("{label}: expected exactly one input"),
            };
            let transition = apply(state, observation, step.now_ms);
            state = transition.state;
            if let Some(expected) = step.expected_events {
                assert_eq!(
                    json!(transition.events),
                    json!(expected),
                    "{label} accepted events"
                );
            }
            let result = verdict(&state, step.now_ms);
            assert_eq!(json!(result), step.expected, "{label}");
            assert_recovery_contract(&result);
        }
    }
}

#[test]
fn every_reachable_finding_has_recovery() {
    let channel = Channel::ClaudeApi;
    let scopes = [
        Scope::Account,
        Scope::Model("model".into()),
        Scope::QuotaGroup("group".into()),
    ];
    let sources = [
        Source::Inference,
        Source::Refresh,
        Source::KernelHealth,
        Source::UsageProbe,
        Source::AuxiliaryEndpoint,
        Source::Timer,
    ];
    for &first in ReasonCode::ALL {
        for &second in ReasonCode::ALL {
            for source in sources {
                for scope in &scopes {
                    let event = |code, source, time| Observation {
                        channel,
                        source,
                        observed_at_ms: time,
                        signals: vec![Signal::scoped(code, scope.clone(), Some(30))],
                    };
                    let state = apply(
                        HealthState::new(channel),
                        event(first, Source::Inference, 10),
                        10,
                    )
                    .state;
                    for time in [9, 10, 11] {
                        let state = apply(state.clone(), event(second, source, time), 11).state;
                        assert_recovery_contract(&verdict(&state, 11));
                        assert_recovery_contract(&verdict(&state, 30));
                    }
                }
            }
        }
    }
    for code in ReasonCode::ALL {
        for alias in code.legacy_aliases() {
            assert_eq!(ReasonCode::from_legacy_alias(alias), Some(*code));
        }
    }
    assert_eq!(ReasonCode::from_legacy_alias("unregistered"), None);
}

#[test]
fn reset_for_new_credential_clears_all_faults_and_capacity() {
    let t = reset_for_new_credential(Channel::ClaudeNode, Source::Refresh, 5_000, 5_000);
    let v = verdict(&t.state, 5_000);
    assert_eq!(v.credential, CredentialState::Valid);
    assert!(!v.quarantined);
    assert_eq!(v.capacity, vec![CapacityState::Ok]);
    assert_eq!(v.schedulability, Schedulability::Eligible);

    // Invalid source (e.g. UsageProbe) returns clean state with no events
    let t_noop = reset_for_new_credential(Channel::ClaudeNode, Source::UsageProbe, 5_000, 5_000);
    assert!(t_noop.events.is_empty());
    assert_eq!(
        verdict(&t_noop.state, 5_000).credential,
        CredentialState::Unknown
    );
}

#[test]
fn manual_unban_clears_banned_and_suspected_but_refuses_stale_and_revoked() {
    let banned = apply(
        HealthState::new(Channel::ClaudeNode),
        Observation {
            channel: Channel::ClaudeNode,
            source: Source::Inference,
            observed_at_ms: 1_000,
            signals: vec![Signal::account(AccountBanned)],
        },
        1_000,
    )
    .state;
    // Older timestamp is ignored
    let stale = manual_unban(banned.clone(), 900, 1_500);
    assert!(stale.events.is_empty());
    assert_eq!(
        verdict(&stale.state, 1_500).credential,
        CredentialState::Banned
    );

    let cleared = manual_unban(banned, 1_500, 1_500);
    assert_eq!(cleared.events.len(), 1);
    assert_eq!(
        verdict(&cleared.state, 1_500).credential,
        CredentialState::Valid
    );

    let suspected = apply(
        HealthState::new(Channel::GeminiHost),
        Observation {
            channel: Channel::GeminiHost,
            source: Source::Inference,
            observed_at_ms: 2_000,
            signals: vec![Signal::account(BanSuspected)],
        },
        2_000,
    )
    .state;
    let cleared_susp = manual_unban(suspected, 2_500, 2_500);
    assert_eq!(
        verdict(&cleared_susp.state, 2_500).credential,
        CredentialState::Valid
    );

    // Revoked requires CredentialReplaced, manual_unban does not touch it
    let revoked = apply(
        HealthState::new(Channel::CodexKernel),
        Observation {
            channel: Channel::CodexKernel,
            source: Source::Inference,
            observed_at_ms: 3_000,
            signals: vec![Signal::account(CredentialRevoked)],
        },
        3_000,
    )
    .state;
    let unban_revoked = manual_unban(revoked, 4_000, 4_000);
    assert!(unban_revoked.events.is_empty());
    assert_eq!(
        verdict(&unban_revoked.state, 4_000).credential,
        CredentialState::Revoked
    );
}

#[test]
fn can_accept_control_plane_enable_blocks_only_when_quarantined() {
    let base = HealthState::new(Channel::ClaudeNode);
    assert!(can_accept_control_plane_enable(&base, 1_000));

    for code in [BanSuspected, Reauth, CredentialRevoked, AccountBanned] {
        let quarantined_state = apply(
            HealthState::new(Channel::ClaudeNode),
            Observation {
                channel: Channel::ClaudeNode,
                source: Source::Inference,
                observed_at_ms: 1_000,
                signals: vec![Signal::account(code)],
            },
            1_000,
        )
        .state;
        assert!(
            !can_accept_control_plane_enable(&quarantined_state, 1_000),
            "{code:?} must block control-plane enable"
        );
    }

    // Transient 429 capacity limit is NOT credential quarantine
    let limited = apply(
        HealthState::new(Channel::ClaudeNode),
        Observation {
            channel: Channel::ClaudeNode,
            source: Source::Inference,
            observed_at_ms: 1_000,
            signals: vec![Signal::scoped(RateLimited, Scope::Account, Some(120_000))],
        },
        1_000,
    )
    .state;
    assert!(can_accept_control_plane_enable(&limited, 1_000));
}

#[test]
fn long_lived_persistence_roundtrip_excludes_short_capacity_and_path_faults() {
    let obs = Observation {
        channel: Channel::ClaudeNode,
        source: Source::Inference,
        observed_at_ms: 10_000,
        signals: vec![
            Signal::account(BanSuspected),
            Signal::scoped(RateLimited, Scope::Model("short".into()), Some(70_000)),
            Signal::scoped(QuotaExhausted, Scope::Model("long".into()), Some(130_000)),
            Signal::account(Timeout),
        ],
    };
    let state = apply(HealthState::new(Channel::ClaudeNode), obs, 10_000).state;
    assert!(!is_long_lived_entry(RateLimited, 10_000, 70_000, 10_000));
    assert!(is_long_lived_entry(QuotaExhausted, 10_000, 130_000, 10_000));
    assert!(!is_long_lived_entry(AuthRejected, 10_000, 999_999, 10_000));
    assert!(!is_long_lived_entry(Timeout, 10_000, 999_999, 10_000));

    let slots = export_long_lived_slots(&state, 10_000);
    assert_eq!(slots.len(), 2);
    assert!(slots.iter().any(|s| s.code == BanSuspected));
    assert!(slots.iter().any(|s| s.code == QuotaExhausted));

    let hydrated = hydrate_from_persisted(Channel::ClaudeNode, &slots, 20_000);
    let v = verdict(&hydrated, 20_000);
    assert!(v.quarantined);
    assert!(matches!(
        v.credential,
        CredentialState::SuspectedBan {
            until_ms: 310_000,
            confirm_deadline_ms: 2_110_000
        }
    ));
    assert_eq!(
        v.capacity,
        vec![CapacityState::QuotaExhausted {
            scope: Scope::Model("long".into()),
            until_ms: 130_000
        }]
    );
    assert_eq!(v.path, PathState::Ok);
}

#[test]
fn fleet_breaker_thresholds_dedup_isolation_window_and_reset() {
    use crate::breaker::{BREAKER_WINDOW_MS, FleetBreaker};

    let mut b = FleetBreaker::new();
    // total_nodes=20 -> threshold = max(5, ceil(20/10)=2) = 5; trips strictly above 5 (at 6)
    for i in 0..5 {
        assert!(!b.record_incident(
            Platform::Claude,
            &format!("claude_vm:n{i}"),
            1_000 + i as u64,
            20
        ));
    }
    // Duplicate node does not count twice
    assert!(!b.record_incident(Platform::Claude, "claude_vm:n0", 1_500, 20));
    // Other platforms remain isolated
    assert!(!b.record_incident(Platform::Gemini, "gemini_env:g0", 1_500, 20));
    assert!(!b.is_tripped(Platform::Claude));
    assert!(b.record_incident(Platform::Claude, "claude_vm:n5", 2_000, 20));
    assert!(b.is_tripped(Platform::Claude));
    assert!(!b.is_tripped(Platform::Gemini));

    // total_nodes=100 -> threshold = max(5, 10) = 10; trips at 11
    for i in 0..10 {
        assert!(!b.record_incident(Platform::Codex, &format!("codex_vm:c{i}"), 1_000, 100));
    }
    assert!(b.record_incident(Platform::Codex, "codex_vm:c10", 2_000, 100));

    // Reset clears Claude tripped status
    b.reset(Platform::Claude, 3_000);
    assert!(!b.is_tripped(Platform::Claude));
    assert!(b.is_tripped(Platform::Codex));

    // Sliding 1h window pruning prevents ancient incidents from tripping
    assert!(!b.record_incident(
        Platform::Gemini,
        "gemini_env:g1",
        1_000 + BREAKER_WINDOW_MS + 5_000,
        10
    ));
    let snap = b.snapshot(1_000 + BREAKER_WINDOW_MS + 5_000);
    assert_eq!(snap[&Platform::Gemini].incident_count, 1);
}

#[test]
fn claude_400_classifications_and_fable_window_recovery() {
    let origin = |ms| Origin {
        channel: Channel::ClaudeNode,
        source: Source::Inference,
        observed_at_ms: ms,
    };

    for (code, msg, expected_cred, expected_reason) in [
        (
            "organization_disabled",
            Some("This organization has been disabled.".to_owned()),
            CredentialState::Banned,
            ReasonCode::AccountBanned,
        ),
        (
            "credit_balance",
            Some("Your credit balance is too low".to_owned()),
            CredentialState::NeedsUserAction {
                action: UserAction::CheckEligibility,
            },
            ReasonCode::AccountIneligible,
        ),
        (
            "identity_verification_required",
            Some("Identity verification is required".to_owned()),
            CredentialState::NeedsUserAction {
                action: UserAction::VerifyAccount,
            },
            ReasonCode::VerifyAccount,
        ),
    ] {
        let obs = claude::observe(
            origin(1_000),
            &claude::Evidence {
                http: adapters::HttpEvidence {
                    http_status: Some(400),
                    error_code: Some(code.to_owned()),
                    message: msg,
                    ..Default::default()
                },
                quota_headers: vec![],
            },
        );
        let tr = apply(HealthState::new(Channel::ClaudeNode), obs, 1_000);
        let v = verdict(&tr.state, 1_000);
        assert_eq!(v.credential, expected_cred, "{code}");
        assert_eq!(v.findings[0].code, expected_reason, "{code}");
        assert_eq!(v.findings[0].http_status, Some(400), "{code}");
        assert!(v.findings[0].message.is_some(), "{code}");
        assert_recovery_contract(&v);
    }

    // Fable 7d_oi limit is model-scoped and clears automatically on recovered <95% header
    let rejected = claude::observe(
        origin(2_000),
        &claude::Evidence {
            http: adapters::HttpEvidence {
                http_status: Some(429),
                ..Default::default()
            },
            quota_headers: vec![claude::QuotaWindow {
                scope: Scope::Model("claude-fable-5".into()),
                reset_at_ms: 500_000,
                rejected: true,
                recovered: false,
            }],
        },
    );
    let s1 = apply(HealthState::new(Channel::ClaudeNode), rejected, 2_000).state;
    let v1 = verdict(&s1, 2_000);
    assert_eq!(
        v1.schedulability,
        Schedulability::Restricted {
            scopes: vec![Scope::Model("claude-fable-5".into())]
        }
    );

    let recovered = claude::observe(
        origin(3_000),
        &claude::Evidence {
            http: adapters::HttpEvidence {
                http_status: Some(200),
                ..Default::default()
            },
            quota_headers: vec![claude::QuotaWindow {
                scope: Scope::Model("claude-fable-5".into()),
                reset_at_ms: 500_000,
                rejected: false,
                recovered: true,
            }],
        },
    );
    let s2 = apply(s1, recovered, 3_000).state;
    let v2 = verdict(&s2, 3_000);
    assert_eq!(v2.schedulability, Schedulability::Eligible);
    assert_eq!(v2.capacity, vec![CapacityState::Ok]);
}

#[test]
fn codex_401_402_403_strikes_and_transient_429_alignment() {
    let origin = |ms| Origin {
        channel: Channel::CodexKernel,
        source: Source::Inference,
        observed_at_ms: ms,
    };

    // 1. 402 deactivated_workspace -> permanent AccountBanned with http_status=402
    let banned_402 = codex::observe(
        origin(1_000),
        &codex::Evidence {
            http: adapters::HttpEvidence {
                http_status: Some(402),
                error_code: Some("deactivated_workspace".into()),
                message: Some("workspace deactivated".into()),
                ..Default::default()
            },
            health: None,
            codex_limited_until_ms: None,
            grant_dead: false,
        },
    );
    let v402 = verdict(
        &apply(HealthState::new(Channel::CodexKernel), banned_402, 1_000).state,
        1_000,
    );
    assert_eq!(v402.credential, CredentialState::Banned);
    assert_eq!(v402.findings[0].http_status, Some(402));

    // 2. 401 token_invalidated -> CredentialRevoked; generic 401 -> AuthRejected 10m
    for code in ["token_invalidated", "unauthorized_detail"] {
        let obs = codex::observe(
            origin(1_000),
            &codex::Evidence {
                http: adapters::HttpEvidence {
                    http_status: Some(401),
                    error_code: Some(code.into()),
                    ..Default::default()
                },
                health: None,
                codex_limited_until_ms: None,
                grant_dead: false,
            },
        );
        let v = verdict(
            &apply(HealthState::new(Channel::CodexKernel), obs, 1_000).state,
            1_000,
        );
        assert_eq!(v.credential, CredentialState::Revoked, "{code}");
    }

    let plain_401 = codex::observe(
        origin(1_000),
        &codex::Evidence {
            http: adapters::HttpEvidence {
                http_status: Some(401),
                ..Default::default()
            },
            health: None,
            codex_limited_until_ms: None,
            grant_dead: false,
        },
    );
    let v401 = verdict(
        &apply(HealthState::new(Channel::CodexKernel), plain_401, 1_000).state,
        1_000,
    );
    assert_eq!(v401.findings[0].code, AuthRejected);
    assert_eq!(
        v401.findings[0].recovery,
        Recovery::Probe {
            next_probe_at_ms: 1_000 + codex::OPENAI_401_REFRESH_COOLDOWN_MS
        }
    );

    // 3. HTML/Edge 403 -> Path::ProxyEgress only (never penalizes credential)
    let html_403 = codex::observe(
        origin(1_000),
        &codex::Evidence {
            http: adapters::HttpEvidence {
                http_status: Some(403),
                html_or_edge_403: true,
                ..Default::default()
            },
            health: None,
            codex_limited_until_ms: None,
            grant_dead: false,
        },
    );
    let v_edge = verdict(
        &apply(HealthState::new(Channel::CodexKernel), html_403, 1_000).state,
        1_000,
    );
    assert_eq!(v_edge.credential, CredentialState::Unknown);
    assert_eq!(
        v_edge.path,
        PathState::Fault {
            fault: PathFault::ProxyEgress
        }
    );

    // 4. Structured 403 sliding-window 3-strike escalation (10m cooldown -> 3/3 permanent ban)
    let mk_403 = |ms| {
        codex::observe(
            origin(ms),
            &codex::Evidence {
                http: adapters::HttpEvidence {
                    http_status: Some(403),
                    error_code: Some("upstream_403".into()),
                    message: Some("Forbidden".into()),
                    ..Default::default()
                },
                health: None,
                codex_limited_until_ms: None,
                grant_dead: false,
            },
        )
    };
    let s1 = apply(HealthState::new(Channel::CodexKernel), mk_403(1_000), 1_000).state;
    let v1 = verdict(&s1, 1_000);
    assert!(matches!(
        v1.credential,
        CredentialState::SuspectedBan {
            until_ms: 601_000,
            ..
        }
    ));
    assert_eq!(
        v1.findings[0].strikes,
        Some(StrikeProgress {
            count: 1,
            threshold: 3,
            window_ms: codex::OPENAI_403_STRIKE_WINDOW_MS
        })
    );

    let s2 = apply(s1, mk_403(2_000), 2_000).state;
    let v2 = verdict(&s2, 2_000);
    assert!(matches!(
        v2.credential,
        CredentialState::SuspectedBan { .. }
    ));
    assert_eq!(v2.findings[0].strikes.unwrap().count, 2);

    let s3 = apply(s2, mk_403(3_000), 3_000).state;
    let v3 = verdict(&s3, 3_000);
    assert_eq!(v3.credential, CredentialState::Banned);
    assert_eq!(v3.findings[0].strikes.unwrap().count, 3);
    assert_recovery_contract(&v3);

    // Strike pruning outside 180m window does not escalate on 2nd strike
    let s_old = apply(HealthState::new(Channel::CodexKernel), mk_403(1_000), 1_000).state;
    let late_ms = 1_000 + codex::OPENAI_403_STRIKE_WINDOW_MS + 1;
    let s_late = apply(s_old, mk_403(late_ms), late_ms).state;
    let v_late = verdict(&s_late, late_ms);
    assert!(matches!(
        v_late.credential,
        CredentialState::SuspectedBan { .. }
    ));
    assert_eq!(v_late.findings[0].strikes.unwrap().count, 1);

    // 5. Codex 429 transient (used_percent < 100) uses short cooldown even if resets_at is huge
    let transient_429 = codex::observe(
        origin(10_000),
        &codex::Evidence {
            http: adapters::HttpEvidence {
                http_status: Some(429),
                quota_exhausted_confirmed: Some(false),
                ..Default::default()
            },
            health: None,
            codex_limited_until_ms: Some(9_000_000),
            grant_dead: false,
        },
    );
    let vt = verdict(
        &apply(
            HealthState::new(Channel::CodexKernel),
            transient_429,
            10_000,
        )
        .state,
        10_000,
    );
    assert_eq!(
        vt.capacity,
        vec![CapacityState::RateLimited {
            scope: Scope::Account,
            until_ms: 40_000
        }]
    );

    let confirmed_429 = codex::observe(
        origin(10_000),
        &codex::Evidence {
            http: adapters::HttpEvidence {
                http_status: Some(429),
                quota_exhausted_confirmed: Some(true),
                ..Default::default()
            },
            health: None,
            codex_limited_until_ms: Some(9_000_000),
            grant_dead: false,
        },
    );
    let vc = verdict(
        &apply(
            HealthState::new(Channel::CodexKernel),
            confirmed_429,
            10_000,
        )
        .state,
        10_000,
    );
    assert_eq!(
        vc.capacity,
        vec![CapacityState::QuotaExhausted {
            scope: Scope::Account,
            until_ms: 9_000_000
        }]
    );
}

#[test]
fn gemini_tier_recheck_never_launders_other_credential_faults_or_clears_capacity() {
    let channel = Channel::GeminiHost;
    let metadata = |at, raw| {
        gemini::observe(
            Origin {
                channel,
                source: Source::KernelHealth,
                observed_at_ms: at,
            },
            &serde_json::from_value(raw).unwrap(),
        )
    };
    let denied = metadata(2_000, json!({"http_status":403,"error_code":"ineligible"}));
    let ok = metadata(3_000, json!({"http_status":200,"eligibility":"eligible"}));
    let initial = |source, code| {
        apply(
            HealthState::new(channel),
            Observation {
                channel,
                source,
                observed_at_ms: 1_000,
                signals: vec![Signal::account(code)],
            },
            1_000,
        )
        .state
    };

    for (source, code) in [
        (Source::Inference, AccountIneligible),
        (Source::Inference, AccountBanned),
        (Source::Refresh, CredentialRevoked),
        (Source::KernelHealth, VerifyAccount),
        (Source::KernelHealth, Reauth),
        (Source::Inference, LocationUnsupported),
        (Source::Inference, ClientUnsupported),
    ] {
        let state = initial(source, code);
        assert_eq!(apply(state.clone(), ok.clone(), 3_000).state, state);
        let repeated = apply(state.clone(), denied.clone(), 2_000);
        assert_eq!(
            apply(repeated.state, ok.clone(), 3_000).state,
            state,
            "{code:?}"
        );
    }

    let state = apply(initial(Source::Inference, RateLimited), denied, 2_000).state;
    // Legacy snapshots may have a stronger, unrecovered failure underneath
    // a newer metadata diagnosis. Repeated checks must not evict that evidence.
    let mut slots = export_long_lived_slots(&state, 2_000);
    let slot = slots
        .iter_mut()
        .find(|s| s.axis == Axis::Credential)
        .unwrap();
    slot.history.insert(
        0,
        Evidence {
            source: Source::Inference,
            code: AccountIneligible,
            observed_at_ms: 1_000,
        },
    );
    let mut mixed = hydrate_from_persisted(channel, &slots, 2_000);
    for at in 2_001..2_005 {
        mixed = apply(mixed, metadata(at, json!({"eligibility":"ineligible"})), at).state;
    }
    assert!(apply(mixed, ok.clone(), 3_000).events.is_empty());

    for raw in [
        json!({"http_status":200}),
        json!({"http_status":200,"eligibility":"eligible","error_code":"unknown"}),
        json!({"http_status":200,"eligibility":"eligible","validation_url":"pending"}),
        json!({"http_status":403,"eligibility":"eligible"}),
    ] {
        assert_eq!(
            apply(state.clone(), metadata(3_000, raw), 3_000).state,
            state
        );
    }
    let recovered = verdict(&apply(state, ok, 3_000).state, 3_000);
    assert_eq!(recovered.credential, CredentialState::Valid);
    assert_eq!(recovered.findings.len(), 1);
    assert_eq!(recovered.findings[0].code, RateLimited);
}

#[test]
fn gemini_structured_location_reason_precedes_generic_403() {
    for reason in [
        "UNSUPPORTED_REGION",
        "LOCATION_NOT_SUPPORTED",
        "USER_LOCATION_UNSUPPORTED",
    ] {
        let obs = gemini::observe(
            Origin {
                channel: Channel::GeminiHost,
                source: Source::Inference,
                observed_at_ms: 1000,
            },
            &serde_json::from_value(serde_json::json!({
                "http_status": 403, "error_code": "auth_dead", "upstream_reason": reason
            }))
            .unwrap(),
        );
        assert_eq!(obs.signals[0].code, LocationUnsupported, "{reason}");
    }
}

#[test]
fn gemini_health_auth_failures_require_reauthorization() {
    for code in [
        "auth_dead",
        "gemini_auth_failed",
        "reauth_required",
        "crag_license_denied",
        "license_invalid",
    ] {
        let obs = gemini::observe(
            Origin {
                channel: Channel::GeminiHost,
                source: Source::Inference,
                observed_at_ms: 1000,
            },
            &serde_json::from_value(serde_json::json!({"http_status":403,"error_code":code}))
                .unwrap(),
        );
        assert_eq!(obs.signals.first().map(|s| s.code), Some(Reauth), "{code}");
    }
}

#[test]
fn gemini_generic_403_is_not_credential_evidence() {
    let origin = Origin {
        channel: Channel::GeminiHost,
        source: Source::Inference,
        observed_at_ms: 1000,
    };
    for code in ["upstream_403", "upstream_403_empty", "PERMISSION_DENIED"] {
        let obs = gemini::observe(
            origin,
            &serde_json::from_value(json!({"http_status":403,"error_code":code})).unwrap(),
        );
        assert!(obs.signals.is_empty(), "{code}");
    }
    let unauthorized = gemini::observe(
        origin,
        &serde_json::from_value(json!({"http_status":401})).unwrap(),
    );
    assert_eq!(unauthorized.signals[0].code, Reauth);
}

#[test]
fn gemini_503_model_capacity_exhausted_and_action_urls() {
    let origin = Origin {
        channel: Channel::GeminiHost,
        source: Source::Inference,
        observed_at_ms: 1_000,
    };
    let cap_503 = gemini::observe(
        origin,
        &gemini::Evidence {
            http: adapters::HttpEvidence {
                http_status: Some(503),
                error_code: Some("model_capacity_exhausted".into()),
                ..Default::default()
            },
            eligibility: None,
            upstream_reason: Some("MODEL_CAPACITY_EXHAUSTED".into()),
            validation_url: None,
            appeal_url: None,
        },
    );
    assert!(cap_503.signals.is_empty());

    let verify = gemini::observe(
        origin,
        &gemini::Evidence {
            http: adapters::HttpEvidence {
                http_status: Some(403),
                message: Some("Please verify".into()),
                ..Default::default()
            },
            eligibility: Some("VALIDATION_REQUIRED".into()),
            upstream_reason: Some("VALIDATION_REQUIRED".into()),
            validation_url: Some("https://accounts.google.com/signin/continue?sarp=1".into()),
            appeal_url: None,
        },
    );
    let vv = verdict(
        &apply(HealthState::new(Channel::GeminiHost), verify, 1_000).state,
        1_000,
    );
    assert_eq!(
        vv.findings[0].action_url.as_deref(),
        Some("https://accounts.google.com/signin/continue?sarp=1")
    );

    let unsafe_url = gemini::observe(
        origin,
        &gemini::Evidence {
            http: adapters::HttpEvidence {
                http_status: Some(403),
                ..Default::default()
            },
            eligibility: None,
            upstream_reason: Some("TOS_VIOLATION".into()),
            validation_url: Some("https://forms.gle/bad?x=1".into()),
            appeal_url: Some("https://forms.gle/bad?x=1".into()),
        },
    );
    let vu = verdict(
        &apply(HealthState::new(Channel::GeminiHost), unsafe_url, 1_000).state,
        1_000,
    );
    assert_eq!(vu.findings[0].action_url, None);
}

#[test]
fn clear_recoverable_clears_transient_and_keeps_ban_unless_requested() {
    let susp = apply(
        HealthState::new(Channel::CodexKernel),
        Observation {
            channel: Channel::CodexKernel,
            source: Source::Inference,
            observed_at_ms: 1_000,
            signals: vec![
                Signal::account(BanSuspected),
                Signal::scoped(RateLimited, Scope::Model("gpt-5".into()), Some(90_000)),
                Signal::account(Timeout),
            ],
        },
        1_000,
    )
    .state;
    let c1 = clear_recoverable(susp, false, 2_000, 2_000);
    let v1 = verdict(&c1.state, 2_000);
    assert_eq!(v1.credential, CredentialState::Valid);
    assert_eq!(v1.schedulability, Schedulability::Eligible);

    let banned = apply(
        HealthState::new(Channel::ClaudeNode),
        Observation {
            channel: Channel::ClaudeNode,
            source: Source::Inference,
            observed_at_ms: 1_000,
            signals: vec![Signal::account(AccountBanned)],
        },
        1_000,
    )
    .state;
    let c_keep = clear_recoverable(banned.clone(), false, 2_000, 2_000);
    assert_eq!(
        verdict(&c_keep.state, 2_000).credential,
        CredentialState::Banned
    );
    let c_clear = clear_recoverable(banned, true, 2_000, 2_000);
    assert_eq!(
        verdict(&c_clear.state, 2_000).credential,
        CredentialState::Valid
    );
}
