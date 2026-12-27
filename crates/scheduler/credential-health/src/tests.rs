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
        HealthState::new(Channel::ClaudeNode),
        Observation {
            channel: Channel::ClaudeNode,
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

    // 2. 401 token_invalidated -> CredentialRevoked; unauthorized_detail -> BanSuspected; generic 401 -> AuthRejected 10m
    {
        let obs = codex::observe(
            origin(1_000),
            &codex::Evidence {
                http: adapters::HttpEvidence {
                    http_status: Some(401),
                    error_code: Some("token_invalidated".into()),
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
        assert_eq!(v.credential, CredentialState::Revoked, "token_invalidated");
    }
    {
        let obs = codex::observe(
            origin(1_000),
            &codex::Evidence {
                http: adapters::HttpEvidence {
                    http_status: Some(401),
                    error_code: Some("unauthorized_detail".into()),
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
        assert_eq!(
            v.credential,
            CredentialState::SuspectedBan {
                until_ms: 1_000 + BAN_SUSPECT_QUARANTINE_MS,
                confirm_deadline_ms: 1_000
                    + BAN_SUSPECT_QUARANTINE_MS
                    + BAN_SUSPECT_CONFIRM_WINDOW_MS,
            },
            "unauthorized_detail must enter BanSuspected buffer instead of instant Revoked"
        );
        assert_eq!(v.findings[0].code, BanSuspected);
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
fn gemini_only_model_tests_admit_and_deadlines_never_auto_release() {
    let channel = Channel::GeminiHost;
    let step = |state, source, at, raw| {
        let obs = gemini::observe(
            Origin {
                channel,
                source,
                observed_at_ms: at,
            },
            &serde_json::from_value(raw).unwrap(),
        );
        apply(state, obs, at).state
    };
    let test: Source = Source::ModelTest;
    let initial = HealthState::new(channel);
    assert_eq!(verdict(&initial, 0).schedulability, Schedulability::Blocked);
    let logged_out = step(
        initial.clone(),
        Source::Refresh,
        1,
        json!({"error_code":"host_reauth_required"}),
    );
    let restored = hydrate_from_persisted(channel, &export_long_lived_slots(&logged_out, 2), 2);
    assert_eq!(
        verdict(&restored, 2).gemini.unwrap().status,
        "reauth_required"
    );
    let login = reset_for_new_credential(channel, Source::Refresh, 3, 3).state;
    assert!(
        verdict(&login, 3).gemini.unwrap().status == "initializing"
            && verdict(&step(login, test, 4, json!({"http_status":200})), 4)
                .gemini
                .unwrap()
                .available()
    );
    let valid = step(initial, test, 1, json!({"http_status":200}));
    assert_eq!(verdict(&valid, 1).schedulability, Schedulability::Eligible);
    for status in [400, 401, 403, 429, 503] {
        assert_eq!(
            step(
                valid.clone(),
                Source::Inference,
                2,
                json!({"http_status":status})
            ),
            valid
        );
        let held = step(valid.clone(), test, 2, json!({"http_status":status}));
        let v = verdict(&held, 9_000_000);
        assert_eq!(v.schedulability, Schedulability::Blocked);
        assert!(matches!(v.findings[0].recovery, Recovery::Probe { .. }));
        let restored = step(held, test, 9_000_001, json!({"http_status":200}));
        assert_eq!(
            verdict(&restored, 9_000_001).schedulability,
            Schedulability::Eligible
        );
    }
    let local_failure = step(
        valid.clone(),
        test,
        2,
        json!({"http_status":401,"error_code":"oauth_refresh_failed"}),
    );
    assert_eq!(
        verdict(&local_failure, 2).findings[0].recovery,
        Recovery::Probe {
            next_probe_at_ms: 2 + 300_000
        }
    );
    let revoked = step(
        valid.clone(),
        Source::Refresh,
        3,
        json!({"error_code":"invalid_grant"}),
    );
    assert_eq!(
        verdict(&revoked, 3).credential,
        CredentialState::NeedsUserAction {
            action: UserAction::Reauth
        }
    );
    // Regression: OAuth refresh HTTP 401 returning `oauth_reauth_required` during model_test
    // must transition to `reauth_required` instead of spinning in 60s Overloaded.
    let reauth = step(
        valid.clone(),
        test,
        4,
        json!({"http_status":401,"error_code":"gemini_auth_failed","upstream_reason":"oauth_reauth_required","model":"gemini-4-neon"}),
    );
    let v = verdict(&reauth, 4);
    assert_eq!(
        v.credential,
        CredentialState::NeedsUserAction {
            action: UserAction::Reauth
        }
    );
    let g = v.gemini.expect("gemini projection");
    assert_eq!(g.status, "reauth_required");
    assert_eq!(g.next_probe_at_ms, None);
    let restored = hydrate_from_persisted(channel, &export_long_lived_slots(&reauth, 5), 5);
    assert_eq!(
        verdict(&restored, 5).gemini.unwrap().status,
        "reauth_required"
    );
    // These codes label any 401, so on their own they keep the 300s retry.
    for code in ["gemini_oauth_required", "gemini_auth_failed"] {
        let held = step(
            valid.clone(),
            test,
            4,
            json!({"http_status":401,"error_code":code,"model":"gemini-4-neon"}),
        );
        let g = verdict(&held, 4).gemini.expect("gemini projection");
        assert_eq!(g.status, "restricted", "{code}");
        assert_eq!(g.next_probe_at_ms, Some(300_004), "{code}");
    }
    let refresh_reauth = step(
        valid,
        Source::Refresh,
        4,
        json!({"http_status":401,"error_code":"oauth_reauth_required"}),
    );
    assert_eq!(
        verdict(&refresh_reauth, 4).gemini.unwrap().status,
        "reauth_required"
    );
}

#[test]
fn gemini_scoped_limit_and_verification_retain_upstream_facts() {
    let channel = Channel::GeminiHost;
    let test = |state, at, raw| {
        let source = Source::ModelTest;
        apply(
            state,
            gemini::observe(
                Origin {
                    channel,
                    source,
                    observed_at_ms: at,
                },
                &serde_json::from_value(raw).unwrap(),
            ),
            at,
        )
        .state
    };
    let first_limit = test(
        HealthState::new(channel),
        1,
        json!({
            "model":"gemini-2.5-pro", "http_status":429, "upstream_reason":"QUOTA_EXHAUSTED",
            "retry_at_ms":456, "quota_scope":{"kind":"quota_group","id":"pro"}
        }),
    );
    // An account-level failure invalidates the older success. A subsequent
    // quota group failure supplies the new retry deadline, not a new success.
    for status in [404, 503] {
        let mut blocked = test(
            HealthState::new(channel),
            1,
            json!({"http_status":200,"model":"gemini-hydrogen"}),
        );
        for at in [2, 70_002, 140_002] {
            blocked = test(
                blocked,
                at,
                json!({"http_status":status,"model":"gemini-4-neon"}),
            );
        }
        let reset = 210_002 + 304_175_800;
        let held = test(
            blocked,
            210_002,
            json!({
                "model":"gemini-helium", "http_status":429, "upstream_reason":"RESOURCE_EXHAUSTED",
                "retry_at_ms":reset, "quota_scope":{"kind":"quota_group","id":"gemini"}
            }),
        );
        let current = verdict(&held, 220_002).gemini.unwrap();
        assert_eq!(current.next_probe_at_ms, Some(reset));
        assert!(current.initial_group_limit && !current.available());
        let other = test(
            held,
            220_002,
            json!({"model":"claude-sonnet", "http_status":200, "quota_scope":{"kind":"quota_group","id":"3p"}}),
        );
        let recovered = verdict(&other, 220_003).gemini.unwrap();
        assert!(recovered.available() && recovered.next_probe_at_ms == Some(reset));
    }
    let first = verdict(&first_limit, 2);
    let health = first.gemini.unwrap();
    assert_eq!(
        (
            first.schedulability,
            health.status,
            health.reason.as_deref(),
            health.next_probe_at_ms,
            health.initial_group_limit
        ),
        (
            Schedulability::Blocked,
            "restricted",
            Some("QUOTA_EXHAUSTED"),
            Some(456),
            true
        )
    );
    let state = test(
        first_limit,
        2,
        json!({"http_status":200,"quota_scope":{"kind":"quota_group","id":"other"}}),
    );
    let recovered = verdict(&state, 2).gemini.unwrap();
    assert!(recovered.available() && !recovered.initial_group_limit && recovered.groups.len() == 1);
    let state = test(HealthState::new(channel), 1, json!({"http_status":200}));
    let state = test(
        state,
        2,
        json!({"http_status":429,"retry_at_ms":456,"quota_scope":{"kind":"quota_group","id":"pro"}}),
    );
    assert_eq!(
        verdict(&state, 3).findings[0].recovery,
        Recovery::Probe {
            next_probe_at_ms: 456
        }
    );
    let state = test(
        state,
        4,
        json!({"http_status":403,"upstream_reason":"VALIDATION_REQUIRED","validation_url":"https://accounts.google.com/check"}),
    );
    let v_verify = verdict(&state, 4);
    assert_eq!(
        v_verify.credential,
        CredentialState::NeedsUserAction {
            action: UserAction::VerifyAccount
        }
    );
    assert!(v_verify.quarantined);
    assert_eq!(
        v_verify.findings[0].action_url.as_deref(),
        Some("https://accounts.google.com/check")
    );
    let gh = verdict(&state, 457).gemini.unwrap();
    assert_eq!(gh.status, "verification_required");
    assert_eq!(gh.next_probe_at_ms, None);
    assert_eq!(
        gh.action_url.as_deref(),
        Some("https://accounts.google.com/check")
    );
    let state = test(state, 5, json!({"http_status":200}));
    assert!(matches!(
        verdict(&state, 5).schedulability,
        Schedulability::Restricted { .. }
    ));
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

#[test]
fn gemini_host_classifies_ab_errors_on_model_test_and_inference_and_persists() {
    let channel = Channel::GeminiHost;
    let run = |state, source, at, raw| {
        let obs = gemini::observe(
            Origin {
                channel,
                source,
                observed_at_ms: at,
            },
            &serde_json::from_value(raw).unwrap(),
        );
        apply(state, obs, at).state
    };
    let valid = run(
        HealthState::new(channel),
        Source::ModelTest,
        1_000,
        json!({"http_status": 200, "model": "gemini-2.5-pro"}),
    );

    // 1. A-class: TOS_VIOLATION / gemini_account_suspended -> AccountBanned (persisted, no 1h Overloaded loop)
    for (source, raw) in [
        (
            Source::ModelTest,
            json!({"http_status": 403, "upstream_reason": "TOS_VIOLATION", "model": "gemini-2.5-pro"}),
        ),
        (
            Source::Inference,
            json!({"http_status": 403, "error_code": "gemini_account_suspended"}),
        ),
        (
            Source::ModelTest,
            json!({"http_status": 403, "upstream_reason": "ACCOUNT_SUSPENDED", "model": "gemini-2.5-pro"}),
        ),
    ] {
        let st = run(valid.clone(), source, 2_000, raw);
        let v = verdict(&st, 2_000);
        assert_eq!(v.credential, CredentialState::Banned);
        assert!(v.quarantined);
        assert_eq!(v.schedulability, Schedulability::Blocked);
        assert_eq!(v.capacity, vec![CapacityState::Ok]);
        let gh = v.gemini.unwrap();
        assert_eq!(gh.status, "account_banned");
        assert_eq!(gh.next_probe_at_ms, None);
        let slots = export_long_lived_slots(&st, 2_000);
        assert!(slots.iter().any(|s| s.code == AccountBanned));
        let restored = hydrate_from_persisted(channel, &slots, 3_000);
        assert_eq!(
            verdict(&restored, 3_000).credential,
            CredentialState::Banned
        );
    }

    // 2. B-class: definitive reauth markers (401) -> Reauth / NeedsUserAction (persisted)
    for (source, raw) in [
        (
            Source::ModelTest,
            json!({"http_status": 401, "error_code": "gemini_auth_failed", "upstream_reason": "oauth_reauth_required", "model": "gemini-2.5-pro"}),
        ),
        (
            Source::Inference,
            json!({"http_status": 401, "error_code": "gemini_auth_failed"}),
        ),
        (
            Source::Inference,
            json!({"http_status": 403, "error_code": "crag_license_denied"}),
        ),
        (
            Source::Inference,
            json!({"http_status": 401, "error_code": "invalid_grant"}),
        ),
    ] {
        let st = run(valid.clone(), source, 2_000, raw);
        let v = verdict(&st, 2_000);
        assert_eq!(
            v.credential,
            CredentialState::NeedsUserAction {
                action: UserAction::Reauth
            }
        );
        assert!(v.quarantined);
        assert_eq!(v.capacity, vec![CapacityState::Ok]);
        let gh = v.gemini.unwrap();
        assert_eq!(gh.status, "reauth_required");
        assert_eq!(gh.next_probe_at_ms, None);
        let slots = export_long_lived_slots(&st, 2_000);
        assert!(slots.iter().any(|s| s.code == Reauth));
        let restored = hydrate_from_persisted(channel, &slots, 3_000);
        assert_eq!(
            verdict(&restored, 3_000).credential,
            CredentialState::NeedsUserAction {
                action: UserAction::Reauth
            }
        );
    }

    // 3. B-class: VALIDATION_REQUIRED, UNSUPPORTED_REGION, gemini_account_ineligible
    let cases = [
        (
            json!({"http_status": 403, "upstream_reason": "VALIDATION_REQUIRED", "validation_url": "https://accounts.google.com/v"}),
            UserAction::VerifyAccount,
            VerifyAccount,
            "verification_required",
        ),
        (
            json!({"http_status": 403, "upstream_reason": "UNSUPPORTED_REGION"}),
            UserAction::ChangeLocation,
            LocationUnsupported,
            "location_unsupported",
        ),
        (
            json!({"http_status": 403, "error_code": "gemini_account_ineligible"}),
            UserAction::CheckEligibility,
            AccountIneligible,
            "account_ineligible",
        ),
    ];
    for (raw, expected_action, expected_code, expected_status) in cases {
        for source in [Source::ModelTest, Source::Inference] {
            let st = run(valid.clone(), source, 2_000, raw.clone());
            let v = verdict(&st, 2_000);
            assert_eq!(
                v.credential,
                CredentialState::NeedsUserAction {
                    action: expected_action
                }
            );
            assert!(v.quarantined);
            let gh = v.gemini.unwrap();
            assert_eq!(gh.status, expected_status);
            assert_eq!(gh.next_probe_at_ms, None);
            let slots = export_long_lived_slots(&st, 2_000);
            assert!(slots.iter().any(|s| s.code == expected_code));
            let restored = hydrate_from_persisted(channel, &slots, 3_000);
            assert_eq!(
                verdict(&restored, 3_000).credential,
                CredentialState::NeedsUserAction {
                    action: expected_action
                }
            );
        }
    }
}

#[test]
fn consecutive_non_edge_upstream_403_escalates_on_third_hit_and_resets_on_success() {
    // Test Claude, GeminiNative, and GeminiHost
    for channel in [
        Channel::ClaudeNode,
        Channel::GeminiNative,
        Channel::GeminiHost,
    ] {
        let mut st = if channel == Channel::GeminiHost {
            apply(
                HealthState::new(channel),
                gemini::observe(
                    Origin {
                        channel,
                        source: Source::ModelTest,
                        observed_at_ms: 100,
                    },
                    &serde_json::from_value(json!({"http_status": 200, "model": "gemini-2.5-pro"}))
                        .unwrap(),
                ),
                100,
            )
            .state
        } else {
            HealthState::new(channel)
        };

        let obs_403 = |at: u64, edge: bool, code: &str| {
            let origin = Origin {
                channel,
                source: Source::Inference,
                observed_at_ms: at,
            };
            let http = adapters::HttpEvidence {
                http_status: Some(403),
                error_code: Some(code.into()),
                html_or_edge_403: edge,
                ..Default::default()
            };
            match channel.platform() {
                Platform::Claude => claude::observe(
                    origin,
                    &claude::Evidence {
                        http,
                        quota_headers: vec![],
                    },
                ),
                Platform::Gemini => gemini::observe(
                    origin,
                    &gemini::Evidence {
                        http,
                        model: None,
                        eligibility: None,
                        upstream_reason: None,
                        validation_url: None,
                        appeal_url: None,
                    },
                ),
                Platform::Codex => unreachable!(),
            }
        };

        let obs_ok = |at: u64| Observation {
            channel,
            source: Source::Inference,
            observed_at_ms: at,
            signals: vec![Signal::account(InferenceSucceeded)],
        };

        // Edge 403 must never count toward 403 strikes
        for i in 0..4u64 {
            let at = 1_000 + i * 1_000;
            st = apply(st, obs_403(at, true, "upstream_403"), at).state;
            assert!(
                !verdict(&st, at).quarantined,
                "channel={channel:?} edge={i}"
            );
        }

        // 2 consecutive non-edge 403 hits -> NOT quarantined
        st = apply(st, obs_403(10_000, false, "upstream_403"), 10_000).state;
        assert!(
            !verdict(&st, 10_000).quarantined,
            "channel={channel:?} hit 1"
        );
        st = apply(st, obs_403(20_000, false, "permission_denied"), 20_000).state;
        assert!(
            !verdict(&st, 20_000).quarantined,
            "channel={channel:?} hit 2"
        );

        // InferenceSucceeded resets the counter
        st = apply(st, obs_ok(25_000), 25_000).state;
        assert!(!verdict(&st, 25_000).quarantined);

        // Next 2 hits after reset -> still NOT quarantined
        st = apply(st, obs_403(30_000, false, "upstream_403"), 30_000).state;
        st = apply(st, obs_403(40_000, false, "upstream_403"), 40_000).state;
        assert!(
            !verdict(&st, 40_000).quarantined,
            "channel={channel:?} post-reset hit 2"
        );

        // 3rd hit OUTSIDE 10-minute window (from hit 1 at 30_000) prunes hit 1 -> still 2 hits, no quarantine
        let outside = 30_000 + CONSECUTIVE_403_STRIKE_WINDOW_MS + 1;
        st = apply(st, obs_403(outside, false, "upstream_403"), outside).state;
        assert!(
            !verdict(&st, outside).quarantined,
            "channel={channel:?} pruned hit outside 10m"
        );

        // 3rd hit WITHIN 10-minute window -> escalates to NeedsUserAction (Reauth), quarantined & persisted!
        let escalate_at = outside + 1_000;
        st = apply(st, obs_403(escalate_at, false, "upstream_403"), escalate_at).state;
        let v = verdict(&st, escalate_at);
        assert!(
            v.quarantined,
            "channel={channel:?} must quarantine on 3rd hit"
        );
        assert_eq!(
            v.credential,
            CredentialState::NeedsUserAction {
                action: UserAction::Reauth
            }
        );
        let slots = export_long_lived_slots(&st, escalate_at);
        assert!(
            slots.iter().any(|s| s.code == Reauth),
            "channel={channel:?} escalated Reauth must be persisted"
        );
    }
}

#[test]
fn upstream_403_empty_never_triggers_three_strike_reauth() {
    for channel in [
        Channel::ClaudeNode,
        Channel::GeminiNative,
        Channel::GeminiHost,
    ] {
        let mut st = if channel == Channel::GeminiHost {
            apply(
                HealthState::new(channel),
                gemini::observe(
                    Origin {
                        channel,
                        source: Source::ModelTest,
                        observed_at_ms: 100,
                    },
                    &serde_json::from_value(json!({"http_status": 200, "model": "gemini-2.5-pro"}))
                        .unwrap(),
                ),
                100,
            )
            .state
        } else {
            HealthState::new(channel)
        };

        for i in 0..5u64 {
            let at = 1_000 + i * 1_000;
            let origin = Origin {
                channel,
                source: Source::Inference,
                observed_at_ms: at,
            };
            let http = adapters::HttpEvidence {
                http_status: Some(403),
                error_code: Some("upstream_403_empty".into()),
                ..Default::default()
            };
            let obs = match channel.platform() {
                Platform::Claude => claude::observe(
                    origin,
                    &claude::Evidence {
                        http,
                        quota_headers: vec![],
                    },
                ),
                Platform::Gemini => gemini::observe(
                    origin,
                    &gemini::Evidence {
                        http,
                        model: None,
                        eligibility: None,
                        upstream_reason: None,
                        validation_url: None,
                        appeal_url: None,
                    },
                ),
                Platform::Codex => unreachable!(),
            };
            st = apply(st, obs, at).state;
            assert!(
                !verdict(&st, at).quarantined,
                "channel={channel:?} upstream_403_empty hit {i} must never quarantine"
            );
        }
    }
}

#[test]
fn gemini_host_manual_unban_and_clear_recoverable_unquarantine() {
    let channel = Channel::GeminiHost;
    let valid = apply(
        HealthState::new(channel),
        gemini::observe(
            Origin {
                channel,
                source: Source::ModelTest,
                observed_at_ms: 100,
            },
            &serde_json::from_value(json!({"http_status": 200, "model": "gemini-2.5-pro"}))
                .unwrap(),
        ),
        100,
    )
    .state;

    // 1. AccountBanned cleared by manual_unban
    let banned = apply(
        valid.clone(),
        gemini::observe(
            Origin {
                channel,
                source: Source::Inference,
                observed_at_ms: 1_000,
            },
            &serde_json::from_value(json!({
                "http_status": 403,
                "upstream_reason": "TOS_VIOLATION"
            }))
            .unwrap(),
        ),
        1_000,
    )
    .state;
    assert_eq!(verdict(&banned, 1_000).credential, CredentialState::Banned);

    let unbanned = manual_unban(banned.clone(), 2_000, 2_000);
    assert!(!unbanned.events.is_empty());
    let v = verdict(&unbanned.state, 2_000);
    assert_eq!(v.credential, CredentialState::Valid);
    assert!(!v.quarantined);
    assert_eq!(v.gemini.unwrap().status, "available");

    // 2. clear_recoverable(clear_ban=false) keeps AccountBanned, clear_ban=true clears it
    let kept = clear_recoverable(banned.clone(), false, 2_000, 2_000);
    assert_eq!(
        verdict(&kept.state, 2_000).credential,
        CredentialState::Banned
    );
    let cleared = clear_recoverable(banned, true, 2_000, 2_000);
    assert!(!cleared.events.is_empty());
    let v2 = verdict(&cleared.state, 2_000);
    assert_eq!(v2.credential, CredentialState::Valid);
    assert!(!v2.quarantined);
    assert_eq!(v2.gemini.unwrap().status, "available");
}

#[test]
fn gemini_host_accepts_ban_suspected_client_unsupported_and_model_test_403_strikes() {
    let channel = Channel::GeminiHost;
    let valid = apply(
        HealthState::new(channel),
        gemini::observe(
            Origin {
                channel,
                source: Source::ModelTest,
                observed_at_ms: 100,
            },
            &serde_json::from_value(json!({"http_status": 200, "model": "gemini-2.5-pro"}))
                .unwrap(),
        ),
        100,
    )
    .state;

    // 1. BanSuspected accepted on GeminiHost Inference
    let suspected = apply(
        valid.clone(),
        gemini::observe(
            Origin {
                channel,
                source: Source::Inference,
                observed_at_ms: 1_000,
            },
            &serde_json::from_value(json!({
                "http_status": 403,
                "error_code": "ban_suspected"
            }))
            .unwrap(),
        ),
        1_000,
    )
    .state;
    let v_susp = verdict(&suspected, 1_000);
    let until_ms = match v_susp.credential {
        CredentialState::SuspectedBan { until_ms, .. } => until_ms,
        other => panic!("expected SuspectedBan, got {other:?}"),
    };
    let g_susp = v_susp.gemini.as_ref().expect("gemini view");
    assert_eq!(g_susp.status, "ban_suspected");
    assert_eq!(g_susp.next_probe_at_ms, Some(until_ms));

    // 2. ClientUnsupported accepted on GeminiHost Inference
    let client_unsup = apply(
        valid.clone(),
        gemini::observe(
            Origin {
                channel,
                source: Source::Inference,
                observed_at_ms: 1_000,
            },
            &serde_json::from_value(json!({
                "http_status": 403,
                "upstream_reason": "UNSUPPORTED_CLIENT"
            }))
            .unwrap(),
        ),
        1_000,
    )
    .state;
    assert_eq!(
        verdict(&client_unsup, 1_000).credential,
        CredentialState::NeedsUserAction {
            action: UserAction::ChangeClient
        }
    );

    // 3. ModelTest non-edge 403 accumulates 3 strikes -> Reauth (not Overloaded on strike 1)
    let mut st = valid;
    for i in 0..2u64 {
        let at = 2_000 + i * 1_000;
        st = apply(
            st,
            gemini::observe(
                Origin {
                    channel,
                    source: Source::ModelTest,
                    observed_at_ms: at,
                },
                &serde_json::from_value(json!({
                    "http_status": 403,
                    "upstream_reason": "PERMISSION_DENIED",
                    "model": "gemini-2.5-pro"
                }))
                .unwrap(),
            ),
            at,
        )
        .state;
        let v = verdict(&st, at);
        assert!(
            !v.quarantined,
            "ModelTest strike {i} must not quarantine yet"
        );
        assert_eq!(v.credential, CredentialState::Valid);
    }
    st = apply(
        st,
        gemini::observe(
            Origin {
                channel,
                source: Source::ModelTest,
                observed_at_ms: 4_000,
            },
            &serde_json::from_value(json!({
                "http_status": 403,
                "upstream_reason": "PERMISSION_DENIED",
                "model": "gemini-2.5-pro"
            }))
            .unwrap(),
        ),
        4_000,
    )
    .state;
    let v = verdict(&st, 4_000);
    assert!(v.quarantined);
    assert_eq!(
        v.credential,
        CredentialState::NeedsUserAction {
            action: UserAction::Reauth
        }
    );
}

#[test]
fn auth_403_strikes_preserved_across_capacity_and_path_signals() {
    for channel in [Channel::ClaudeNode, Channel::GeminiNative] {
        let mut st = HealthState::new(channel);
        let obs_403 = |at: u64| {
            let origin = Origin {
                channel,
                source: Source::Inference,
                observed_at_ms: at,
            };
            let http = adapters::HttpEvidence {
                http_status: Some(403),
                error_code: Some("upstream_403".into()),
                ..Default::default()
            };
            match channel.platform() {
                Platform::Claude => claude::observe(
                    origin,
                    &claude::Evidence {
                        http,
                        quota_headers: vec![],
                    },
                ),
                Platform::Gemini => gemini::observe(
                    origin,
                    &gemini::Evidence {
                        http,
                        model: None,
                        eligibility: None,
                        upstream_reason: None,
                        validation_url: None,
                        appeal_url: None,
                    },
                ),
                Platform::Codex => unreachable!(),
            }
        };

        // 2 non-edge 403 strikes
        st = apply(st, obs_403(1_000), 1_000).state;
        st = apply(st, obs_403(2_000), 2_000).state;
        assert!(!verdict(&st, 2_000).quarantined);

        // Interleaved Axis::Capacity (429, 529) and Axis::Path (Timeout, Transport) must NOT clear strikes
        for (idx, sig) in [
            Signal::scoped(RateLimited, Scope::Account, Some(5_000)),
            Signal::scoped(Overloaded, Scope::Account, Some(6_000)),
            Signal::account(Timeout),
            Signal::account(Transport),
        ]
        .into_iter()
        .enumerate()
        {
            let at = 3_000 + idx as u64 * 100;
            st = apply(
                st,
                Observation {
                    channel,
                    source: Source::Inference,
                    observed_at_ms: at,
                    signals: vec![sig],
                },
                at,
            )
            .state;
        }

        // 3rd non-edge 403 must still escalate to Reauth!
        st = apply(st, obs_403(4_000), 4_000).state;
        let v = verdict(&st, 4_000);
        assert!(
            v.quarantined,
            "channel={channel:?} 3rd 403 after 429/529/timeout must still escalate"
        );
        assert_eq!(
            v.credential,
            CredentialState::NeedsUserAction {
                action: UserAction::Reauth
            }
        );
    }
}

#[test]
fn claude_account_on_hold_maps_to_banned_and_403_forbidden_uses_three_strikes() {
    // 1. Explicit `account_on_hold` error_code on 400/401/403 -> immediate AccountBanned.
    for status in [400u16, 401, 403] {
        let st = HealthState::new(Channel::ClaudeNode);
        let obs = claude::observe(
            Origin {
                channel: Channel::ClaudeNode,
                source: Source::Inference,
                observed_at_ms: 1_000,
            },
            &claude::Evidence {
                http: adapters::HttpEvidence {
                    http_status: Some(status),
                    error_code: Some("account_on_hold".into()),
                    ..Default::default()
                },
                quota_headers: vec![],
            },
        );
        let next = apply(st, obs, 1_000).state;
        let v = verdict(&next, 1_000);
        assert!(
            v.quarantined,
            "status={status} account_on_hold must quarantine"
        );
        assert_eq!(v.credential, CredentialState::Banned);
    }

    // 2. Prose-only "account is on hold" in message on 403 -> immediate AccountBanned.
    let st_msg = HealthState::new(Channel::ClaudeNode);
    let obs_msg = claude::observe(
        Origin {
            channel: Channel::ClaudeNode,
            source: Source::Inference,
            observed_at_ms: 2_000,
        },
        &claude::Evidence {
            http: adapters::HttpEvidence {
                http_status: Some(403),
                error_code: Some("permission_error".into()),
                message: Some("Your account is on hold due to a policy review.".into()),
                ..Default::default()
            },
            quota_headers: vec![],
        },
    );
    let next_msg = apply(st_msg, obs_msg, 2_000).state;
    assert_eq!(
        verdict(&next_msg, 2_000).credential,
        CredentialState::Banned
    );

    // 3. Non-edge 403 with `forbidden` / `access_denied` escalates on 3rd strike.
    let mut st_403 = HealthState::new(Channel::ClaudeNode);
    for (i, code) in ["forbidden", "access_denied", "forbidden"]
        .into_iter()
        .enumerate()
    {
        let at = 10_000 + (i as u64) * 1_000;
        let obs = claude::observe(
            Origin {
                channel: Channel::ClaudeNode,
                source: Source::Inference,
                observed_at_ms: at,
            },
            &claude::Evidence {
                http: adapters::HttpEvidence {
                    http_status: Some(403),
                    error_code: Some(code.into()),
                    ..Default::default()
                },
                quota_headers: vec![],
            },
        );
        st_403 = apply(st_403, obs, at).state;
        if i < 2 {
            assert!(!verdict(&st_403, at).quarantined);
        } else {
            assert!(verdict(&st_403, at).quarantined);
            assert_eq!(
                verdict(&st_403, at).credential,
                CredentialState::NeedsUserAction {
                    action: UserAction::Reauth
                }
            );
        }
    }
}

#[test]
fn codex_unauthorized_detail_enters_ban_suspected_escalates_on_confirm_and_self_heals_on_200() {
    let origin = |ms| Origin {
        channel: Channel::CodexKernel,
        source: Source::Inference,
        observed_at_ms: ms,
    };
    let mk_unauth = |ms, wording_only: bool, code: &str| {
        codex::observe(
            origin(ms),
            &codex::Evidence {
                http: adapters::HttpEvidence {
                    http_status: Some(401),
                    error_code: Some(code.into()),
                    wording_only_ban: wording_only,
                    message: Some(r#"{"detail":"Unauthorized"}"#.into()),
                    ..Default::default()
                },
                health: None,
                codex_limited_until_ms: None,
                grant_dead: false,
            },
        )
    };
    let mk_ok = |ms| {
        codex::observe(
            origin(ms),
            &codex::Evidence {
                http: adapters::HttpEvidence {
                    http_status: Some(200),
                    ..Default::default()
                },
                health: None,
                codex_limited_until_ms: None,
                grant_dead: false,
            },
        )
    };

    // Test both direct `error_code = "unauthorized_detail"` and scheduler-bridged `wording_only_ban = true`
    for (wording_only, code) in [(false, "unauthorized_detail"), (true, "ban_suspected")] {
        // 1. First hit -> BanSuspected (5m quarantine + 30m confirm window), NOT Revoked/Banned
        let t1 = 10_000;
        let s1 = apply(
            HealthState::new(Channel::CodexKernel),
            mk_unauth(t1, wording_only, code),
            t1,
        )
        .state;
        let v1 = verdict(&s1, t1);
        let until_ms = t1 + BAN_SUSPECT_QUARANTINE_MS;
        let confirm_deadline_ms = until_ms + BAN_SUSPECT_CONFIRM_WINDOW_MS;
        assert_eq!(
            v1.credential,
            CredentialState::SuspectedBan {
                until_ms,
                confirm_deadline_ms,
            },
            "first hit ({code}, wording_only={wording_only})"
        );
        assert_eq!(v1.findings[0].code, BanSuspected);
        assert_recovery_contract(&v1);

        // 2a. Second hit within 30m confirmation window after 5m quarantine -> escalates to terminal Banned
        let t_confirm = until_ms + 5_000;
        let s_banned = apply(
            s1.clone(),
            mk_unauth(t_confirm, wording_only, code),
            t_confirm,
        )
        .state;
        let v_banned = verdict(&s_banned, t_confirm);
        assert_eq!(v_banned.credential, CredentialState::Banned);
        assert_eq!(v_banned.findings[0].code, AccountBanned);
        assert_eq!(v_banned.findings[0].recovery, Recovery::Manual);
        assert_recovery_contract(&v_banned);

        // 2b. Single 200 success after 5m quarantine -> self-heals to Valid & Eligible
        let t_heal = until_ms + 1_000;
        let s_healed = apply(s1, mk_ok(t_heal), t_heal).state;
        let v_healed = verdict(&s_healed, t_heal);
        assert_eq!(v_healed.credential, CredentialState::Valid);
        assert!(!v_healed.quarantined);
        assert_eq!(v_healed.schedulability, Schedulability::Eligible);
        assert_recovery_contract(&v_healed);

        // After self-heal, a later hit starts a fresh BanSuspected buffer instead of instant Banned
        let t_next = t_heal + 10_000;
        let s_next = apply(s_healed, mk_unauth(t_next, wording_only, code), t_next).state;
        let v_next = verdict(&s_next, t_next);
        assert!(matches!(
            v_next.credential,
            CredentialState::SuspectedBan { .. }
        ));
    }
}

#[test]
fn claude_portal_verification_maps_to_verify_account_and_filters_malicious_urls() {
    let origin = |ms| Origin {
        channel: Channel::ClaudeNode,
        source: Source::Inference,
        observed_at_ms: ms,
    };

    // 1. Claude 403 carrying https://portal.anthropic.com/verify?org=xxx immediately enters VerifyAccount
    //    (even when error_code is generic permission_error/upstream_403) and extracts whitelisted action_url.
    for (status, error_code) in [
        (403u16, Some("permission_error")),
        (403, Some("upstream_403")),
        (403, Some("verification_required")),
        (400, None),
    ] {
        let obs = claude::observe(
            origin(1_000),
            &claude::Evidence {
                http: adapters::HttpEvidence {
                    http_status: Some(status),
                    error_code: error_code.map(str::to_owned),
                    message: Some(
                        "Identity check needed. Visit https://portal.anthropic.com/verify?org=xxx to continue."
                            .into(),
                    ),
                    ..Default::default()
                },
                quota_headers: vec![],
            },
        );
        let st = apply(HealthState::new(Channel::ClaudeNode), obs, 1_000).state;
        let v = verdict(&st, 1_000);
        assert!(v.quarantined, "status={status} code={error_code:?}");
        assert_eq!(
            v.credential,
            CredentialState::NeedsUserAction {
                action: UserAction::VerifyAccount
            },
            "status={status} code={error_code:?}"
        );
        assert_eq!(v.findings[0].code, VerifyAccount);
        assert_eq!(
            v.findings[0].action_url.as_deref(),
            Some("https://portal.anthropic.com/verify?org=xxx")
        );
        assert_recovery_contract(&v);

        // Persisted slot roundtrip keeps VerifyAccount and action_url intact
        let slots = export_long_lived_slots(&st, 1_000);
        let hydrated = hydrate_from_persisted(Channel::ClaudeNode, &slots, 2_000);
        let vh = verdict(&hydrated, 2_000);
        assert_eq!(
            vh.findings[0].action_url.as_deref(),
            Some("https://portal.anthropic.com/verify?org=xxx")
        );
    }

    // 2. Malicious / non-whitelisted URLs are stripped (action_url == None) even when VerifyAccount matches
    for bad_msg in [
        "Identity verification is required at https://evil.example/verify?org=xxx",
        "Verify your account at http://portal.anthropic.com/verify?org=xxx",
        "Verify your account at https://portal.anthropic.com.evil.example/verify?org=xxx",
        "Verify your account at https://portal.anthropic.com@evil.example/verify?org=xxx",
        "Verify your account at https://portal.anthropic.com:8443/verify?org=xxx",
        "Verify your account at https://portal.anthropic.com/verify#frag",
        "Verify your account at https://portal.anthropic.com/verify\x00evil",
        "Verify your account at https://evil.example/redirect?next=https://portal.anthropic.com/verify",
    ] {
        let obs = claude::observe(
            origin(2_000),
            &claude::Evidence {
                http: adapters::HttpEvidence {
                    http_status: Some(403),
                    error_code: Some("verification_required".into()),
                    message: Some(bad_msg.into()),
                    ..Default::default()
                },
                quota_headers: vec![],
            },
        );
        let st = apply(HealthState::new(Channel::ClaudeNode), obs, 2_000).state;
        let v = verdict(&st, 2_000);
        assert_eq!(
            v.credential,
            CredentialState::NeedsUserAction {
                action: UserAction::VerifyAccount
            }
        );
        assert_eq!(
            v.findings[0].action_url, None,
            "malicious URL must be filtered out: {bad_msg:?}"
        );
    }

    // 3. Direct sanitizer rejects control characters / CRLF / non-https / foreign hosts
    assert_eq!(
        adapters::sanitize_anthropic_validation_url(Some(
            "https://portal.anthropic.com/verify?org=xxx"
        ))
        .as_deref(),
        Some("https://portal.anthropic.com/verify?org=xxx")
    );
    for bad_url in [
        "http://portal.anthropic.com/verify?org=xxx",
        "https://evil.example/verify",
        "https://portal.anthropic.com.evil.example/verify",
        "https://portal.anthropic.com/verify\r\nInjected: 1",
        "https://portal.anthropic.com/verify\x00",
        "https://portal.anthropic.com/verify#frag",
    ] {
        assert_eq!(
            adapters::sanitize_anthropic_validation_url(Some(bad_url)),
            None,
            "sanitizer must reject {bad_url:?}"
        );
    }

    // 4. Spoofed host in generic 403 permission_error must NOT falsely trigger VerifyAccount
    let obs_spoof = claude::observe(
        origin(3_000),
        &claude::Evidence {
            http: adapters::HttpEvidence {
                http_status: Some(403),
                error_code: Some("permission_error".into()),
                message: Some("Visit https://portal.anthropic.com.evil.example/verify".into()),
                ..Default::default()
            },
            quota_headers: vec![],
        },
    );
    let st_spoof = apply(HealthState::new(Channel::ClaudeNode), obs_spoof, 3_000).state;
    let v_spoof = verdict(&st_spoof, 3_000);
    assert!(!v_spoof.quarantined);
    assert_ne!(
        v_spoof.credential,
        CredentialState::NeedsUserAction {
            action: UserAction::VerifyAccount
        }
    );
}
