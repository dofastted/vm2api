use super::*;

#[tokio::test]
async fn openai_platform_schedules_expands_all_models_and_probes_codex_slots() {
    let policy = Arc::new(ModelPolicy::new(json!({ "models": {} })));
    let calls = Arc::new(AtomicUsize::new(0));
    let world = Arc::new(MockOpenAiWorld {
        policy: policy.clone(),
        targets: vec![
            json!({
                "id": "codex-slot-1",
                "platform": "openai",
                "codex_kernel": true,
                "status": "running",
                "schedulable": true,
                "codex": { "access_token": "tok-1" }
            }),
            json!({
                "id": "codex-slot-revoked",
                "platform": "openai",
                "codex_kernel": true,
                "status": "running",
                "schedulable": true,
                "codex": {
                    "access_token": "tok-2",
                    "refresh_error": "oauth_revoked"
                }
            }),
            json!({
                "id": "claude-slot-1",
                "status": "running",
                "schedulable": true,
                "claude": { "access_token": "claude-tok" }
            }),
        ],
        gpt_models: vec![
            json!({ "id": "gpt-5.4", "display_name": "GPT-5.4", "family": "codex", "enabled": true }),
            json!({ "id": "gpt-5.4-mini", "display_name": "GPT-5.4 Mini", "family": "codex", "enabled": true }),
            json!({ "id": "gpt-5.3-codex", "display_name": "GPT-5.3 Codex", "family": "codex", "enabled": false }),
        ],
        calls: calls.clone(),
    });

    let cfg = json!({
        "realtime_probe": true,
        "run_on_start": true,
        "openai": {
            "enabled": true,
            "interval_sec": 180,
            "all_models": true
        }
    });
    let monitor = HealthProbeMonitor::new(world, Some(&cfg), Arc::new(|| 1_700_000_000_000));

    assert_eq!(monitor.schedule("openai"), Some(180_000));
    assert_eq!(
        HealthProbePort::schedule(monitor.as_ref(), ProbePlatform::OpenAi),
        Some(Some(180_000))
    );

    let norm_cfg = monitor.config();
    let expanded = resolve_probe_models_with_gpt(
        &policy,
        "openai",
        &norm_cfg,
        None,
        &monitor.world.gpt_models(),
    );
    assert_eq!(expanded, vec!["gpt-5.4", "gpt-5.4-mini"]);

    let snap = monitor.run_real_probe("openai", "").await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(snap["platform"], "openai");
    assert_eq!(snap["ok"], true);
    assert_eq!(snap["total_models"], 2);
    assert_eq!(snap["ok_models"], 2);
    assert_eq!(snap["failed_models"], 0);
    let models = snap["models"].as_array().expect("models array");
    assert_eq!(models[0]["vm_id"], "codex-slot-1");
    assert_eq!(models[0]["model"], "gpt-5.4");
    assert_eq!(models[1]["model"], "gpt-5.4-mini");
}

#[test]
fn v2_p2_health_probe_multibyte_model_id_does_not_panic() {
    let policy = ModelPolicy::new(json!({ "models": {} }));
    assert_eq!(
        canonical_key(&policy, "google", "一二三/gemini-2.5-flash"),
        "gemini-2.5-flash"
    );
    assert_eq!(
        google_base_key("一二三/gemini-2.5-flash"),
        "gemini-2.5-flash"
    );
    assert_eq!(
        canonical_key(&policy, "google", "ag-一二三/gemini-2.5-flash"),
        "gemini-2.5-flash"
    );
    assert_eq!(google_base_key("ag-一二三测试"), "ag-一二三测试");
    assert_eq!(
        canonical_key(&policy, "google", "google/gemini-2.5-flash"),
        "gemini-2.5-flash"
    );
}
