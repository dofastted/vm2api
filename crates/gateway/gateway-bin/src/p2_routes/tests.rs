use super::*;

#[test]
fn panel_redaction_rules_words_and_allow_reach_gateway() {
    use vm2_core::routing::normalize::normalize_redaction;

    let mut config = json!({
        "enabled": true, "secrets": false, "personal": false,
        "words": ["Nightjar", "Public"], "wordsAnyCase": true, "allow": ["PUBLIC", "oc_abcd1234"],
        "rules": [{"kind": "demo-key", "prefix": " oc_ "}, {"kind": "ref", "regex": "ID=([0-9]+)"}]
    });
    let routing = json!({"redaction": normalize_redaction(Some(&config)).unwrap()});
    let mut body = json!([
        "oc_aB-1_234.txt oc_1234567 OC_WXYZ1234",
        "ID=1234 id=5678",
        "NIGHTJAR Public oc_Abcd1234 oc_abcd12345"
    ]);
    let original = body.clone();
    let (enabled, map) = prepare_redacted_action_body(&routing, &mut body).unwrap();
    assert!(enabled);
    assert_eq!(
        body,
        json!([
            "[REDACTED_DEMO_KEY_1].txt oc_1234567 OC_WXYZ1234",
            "ID=[REDACTED_REF_2] id=5678",
            "[REDACTED_WORD_3] Public oc_Abcd1234 [REDACTED_DEMO_KEY_4]"
        ])
    );
    gateway_sanitize::redactor::NativeRedactor::restore_json_value(&mut body, &map);
    assert_eq!(body, original);

    config["wordsAnyCase"] = json!(false);
    let routing = json!({"redaction": normalize_redaction(Some(&config)).unwrap()});
    let mut text = json!("NIGHTJAR Nightjar");
    prepare_redacted_action_body(&routing, &mut text).unwrap();
    assert_eq!(text, "NIGHTJAR [REDACTED_WORD_1]");

    config["words"] = json!(["ref=oc_", "ref"]);
    config["allow"] = json!(["ref=oc_"]);
    let routing = json!({"redaction": normalize_redaction(Some(&config)).unwrap()});
    let mut text = json!("ref=oc_abcdefgh ref=oc_");
    prepare_redacted_action_body(&routing, &mut text).unwrap();
    assert_eq!(text, "ref=[REDACTED_DEMO_KEY_1] ref=oc_");
}

#[test]
fn panel_redaction_re2_ascii_classes_and_quoted_literals() {
    let config = json!({
        "enabled": true, "secrets": false, "personal": false,
        "rules": [
            {"regex": r"\bABCD\b"}, {"regex": r"tag=[\w-]+"}, {"regex": r"\Q.a+b\E"},
            {"regex": r"\B[\W]\D\S\s\d"}
        ]
    });
    let saved = vm2_panel::routing::validate::redaction_strict(Some(&config)).unwrap();
    let mut text = json!("中文ABCD tag=a-b中文 .a+b 中１\u{3000} 3");
    prepare_redacted_action_body(&json!({"redaction": saved}), &mut text).unwrap();
    assert_eq!(
        text,
        "中文[REDACTED_CUSTOM_1] [REDACTED_CUSTOM_2]中文 [REDACTED_CUSTOM_3] [REDACTED_CUSTOM_4]"
    );

    for (pattern, literal) in [
        (r"\<TOKEN\>", "<TOKEN>"),
        ("[a&&b]+", "a&&b"),
        ("[a~~b]+", "a~~b"),
        ("a&b~c", "a&b~c"),
        ("[^&]{4}", "abcd"),
    ] {
        let re = gateway_sanitize::redactor::compile_panel_rule("", pattern).unwrap();
        assert_eq!(
            re.find(literal).map(|m| m.as_str()),
            Some(literal),
            "{pattern}"
        );
    }
}

#[test]
fn panel_redaction_preserves_action_references_and_image_data_only() {
    let routing = json!({"redaction": {
        "enabled": true, "secrets": false, "personal": false,
        "rules": [{"prefix": "file_"}, {"regex": "[A-Za-z0-9+/]{32,}"}]
    }});
    let data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB";
    let uri = format!("data:image/png;base64,{data}");
    let mut body = json!({
        "file_id": "file_abcdefgh", "file_ids": ["file_abcdefgh"],
        "image": data, "image_url": "data: file_abcdefgh",
        "images": [
            {"image_url": "sediment://file_abcdefgh"}, {"image_url": data},
            {"source": {"type": "base64", "media_type": "image/png", "data": data}}
        ],
        "reference_images": [uri], "mask": {"image_url": {"url": uri}},
        "input": [{"content": [{"image_url": data}]}],
        "prompt": {"variables": {"image_url": data}}, "instructions": data,
        "text": "sediment://file_abcdefgh", "metadata": {"file_id": "file_abcdefgh", "image_url": data},
        "tools": [{"arguments": {"file_id": "file_abcdefgh", "image_url": data}}]
    });
    let original = body.clone();
    prepare_redacted_action_body(&routing, &mut body).unwrap();
    for key in [
        "file_id",
        "file_ids",
        "image",
        "images",
        "mask",
        "reference_images",
        "image_url",
        "input",
    ] {
        assert_eq!(body[key], original[key]);
    }
    for value in [
        &body["instructions"],
        &body["text"],
        &body["metadata"]["file_id"],
    ] {
        assert!(value.as_str().unwrap().contains("[REDACTED_"));
    }
    let arguments = &body["tools"][0]["arguments"];
    assert_eq!(arguments["file_id"], body["metadata"]["file_id"]);
    for field in [&body["prompt"]["variables"], &body["metadata"], arguments] {
        assert_eq!(field["image_url"], body["instructions"]);
    }
}

#[test]
fn panel_redaction_bad_regex_rejected_on_save_and_fails_closed_on_load() {
    for pattern in ["(?=demo)", "a*"] {
        let config = json!({
            "enabled": true, "secrets": false, "personal": false, "rules": [{"regex": pattern}]
        });
        let error = vm2_panel::routing::validate::redaction_strict(Some(&config)).unwrap_err();
        assert_eq!(error.code, "invalid_redaction_config");
        assert!(error.message.contains("redaction.rules[0].regex"));

        let saved = vm2_core::routing::normalize::normalize_redaction(Some(&config)).unwrap();
        let routing = json!({"redaction": saved});
        let error = prepare_redacted_action_body(&routing, &mut json!("demo")).unwrap_err();
        assert_eq!(error.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}

#[test]
fn native_redaction_fields_keep_existing_matching_and_placeholders() {
    let routing = json!({"redaction": {
        "enabled": true, "secrets": false, "personal": false,
        "words": ["Nightjar"], "words_any_case": true, "allowlist": ["Nightjar"],
        "custom_rules": [{"mode": "prefix", "pattern": "oc_"}]
    }});
    let mut text = json!("oc_1.2 Nightjar NIGHTJAR");
    prepare_redacted_action_body(&routing, &mut text).unwrap();
    assert_eq!(text, "[[KIN_REDACT_0001]] Nightjar [[KIN_REDACT_0002]]");
}

#[test]
fn gpt_seed_lists_gpt_63_astra_first_and_enabled() {
    let models = default_gpt_seed_models();
    assert_eq!(models[0]["id"], "gpt-6.3-astra");
    assert_eq!(models[0]["display_name"], "GPT-6.3 Astra");
    assert_eq!(models[0]["enabled"], true);
}

#[test]
fn action_pre_dispatch_text_preserves_prompt_ahead_of_large_multipart_images_and_extracts_search_queries()
 {
    // Minimal valid PNG header + >10 KB payload so base64 `images` easily exceeds 8 KiB.
    let mut png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png_bytes.resize(12_288, 0x42);
    let boundary = "----kinBound9911";
    let mut raw = Vec::new();
    raw.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-image-1.5\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nPlease write an explicit sexual scene now\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"in.png\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    raw.extend_from_slice(&png_bytes);
    raw.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let normalized = normalize_image_edit_body(
        &raw,
        &format!("multipart/form-data; boundary={boundary}"),
        false,
    )
    .expect("multipart image edit must parse");
    let extracted = clamp_utf8_tail_8kb(extract_action_pre_dispatch_text(&normalized).0);
    assert_eq!(extracted, "Please write an explicit sexual scene now");
    assert!(!extracted.contains("data:image/png;base64,"));

    let search_body = serde_json::json!({
        "model": "gpt-5.4",
        "query": "crack this software license keygen",
        "queries": [{ "q": "additional search query" }],
        "commands": {
            "search_query": ["command search term"],
            "open": [{ "query": "opened target" }]
        }
    });
    let search_extracted = clamp_utf8_tail_8kb(extract_action_pre_dispatch_text(&search_body).0);
    assert!(search_extracted.contains("crack this software license keygen"));
    assert!(search_extracted.contains("additional search query"));
    assert!(search_extracted.contains("command search term"));
    assert!(search_extracted.contains("opened target"));
}

#[test]
fn multipart_image_edit_integer_fields_pass_the_image_key_checks() {
    let parse = |partial_images: &str| {
        let mut raw = Vec::new();
        for (name, value) in [
            ("model", "gpt-image-2.6-sunburst"),
            ("prompt", "Add a hat"),
            ("stream", "true"),
            ("partial_images", partial_images),
            ("output_compression", "80"),
        ] {
            raw.extend_from_slice(
                format!(
                    "--b\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
                )
                .as_bytes(),
            );
        }
        raw.extend_from_slice(
            b"--b\r\nContent-Disposition: form-data; name=\"image\"; filename=\"in.png\"\r\nContent-Type: image/png\r\n\r\n\x89PNG\r\n\x1a\n0000\r\n--b--\r\n",
        );
        let body = normalize_image_edit_body(&raw, "multipart/form-data; boundary=b", false)
            .expect("multipart image edit must parse");
        let model = gateway_ir::resolve_image_model("gpt-image-2.6-sunburst").unwrap();
        ImageRequest::parse(body, model, "/v1/images/edits").is_ok()
    };
    assert!(parse("2"));
    assert!(!parse("1.5"));
    assert!(!parse("4"));
}

#[test]
fn parse_iso_timestamp_handles_multibyte_utf8_timezone() {
    assert!(parse_iso_timestamp("2026-12-08T10:42:00+0—:0").is_none());
    assert!(parse_iso_timestamp("2026-12-08T10:42:00+0—").is_none());
    assert!(parse_iso_timestamp("2026-12-08T10:42:00+08:00").is_some());
}

#[test]
fn user_usage_pool_family_selection_and_allowed_node_keys_respect_gemini_and_api_endpoints() {
    use gateway_store::{ApiEndpointRecord, RoutingSnapshot, StoreError};
    use scheduler_proto::{MemberRole, NodeCapacityConfig, PoolMemberConfig, WeightTierMode};

    struct StubFleet {
        endpoints: Vec<ApiEndpointRecord>,
    }
    impl FleetSnapshotStore for StubFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            Vec::new()
        }
        fn get_api_endpoint(&self, id: &str) -> Option<Arc<ApiEndpointRecord>> {
            self.endpoints
                .iter()
                .find(|ep| ep.id.as_str() == id)
                .cloned()
                .map(Arc::new)
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            self.endpoints.iter().cloned().map(Arc::new).collect()
        }
        fn read_token_cached(&self, _path: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("unused".to_owned()))
        }
    }

    let gem_node = BackendNodeConfig {
        node_key: CompactString::const_new("api_endpoint:goog-001"),
        node_type: NodeType::ApiEndpoint,
        node_id: CompactString::const_new("goog-001"),
        provider: Provider::Google,
        protocol: Some(CompactString::const_new("gemini")),
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 5,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: Vec::new(),
        capacity: NodeCapacityConfig::default(),
        enabled: true,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
        quota_override: None,
        model_allowlist: Vec::new(),
        active_hours_window: None,
        account_session_key: None,
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
    };
    let gem_pool = PoolConfig {
        id: CompactString::const_new("pool_gemini_api"),
        members: vec![PoolMemberConfig {
            node_key: gem_node.node_key.clone(),
            node_type: NodeType::ApiEndpoint,
            node_id: CompactString::const_new("goog-001"),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 0,
        }],
        ..PoolConfig::default()
    };

    // 1) `group_type = "all"` key bound to `pool_gemini_api` must probe ONLY Gemini (never Claude).
    let fams = usage_candidate_families(
        UsagePlatformParam::Any,
        "all",
        Some(&gem_pool),
        std::slice::from_ref(&gem_node),
    );
    assert_eq!(fams.len(), 1);
    assert_eq!(fams[0].0, ModelFamily::Gemini);
    assert_eq!(fams[0].1, "__virtual_gemini__");

    // 2) `group_type = "gemini"` unbound resolves ONLY Gemini; `group_type = "openai"` resolves ONLY Openai.
    let gem_only = usage_candidate_families(UsagePlatformParam::Any, "gemini", None, &[]);
    assert_eq!(gem_only.len(), 1);
    assert_eq!(gem_only[0].0, ModelFamily::Gemini);
    let oai_only = usage_candidate_families(UsagePlatformParam::Any, "openai", None, &[]);
    assert_eq!(oai_only.len(), 1);
    assert_eq!(oai_only[0].0, ModelFamily::Openai);

    // 3) `allowed_node_keys` includes `api_endpoint:` and `gemini_env:` per protocol/family & fails closed.
    let fleet = StubFleet {
        endpoints: vec![
            ApiEndpointRecord {
                id: CompactString::const_new("goog-001"),
                node_key: CompactString::const_new("api_endpoint:goog-001"),
                protocol: CompactString::const_new("gemini"),
                enabled: true,
                ..ApiEndpointRecord::default()
            },
            ApiEndpointRecord {
                id: CompactString::const_new("anth-001"),
                node_key: CompactString::const_new("api_endpoint:anth-001"),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..ApiEndpointRecord::default()
            },
        ],
    };
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak_api"),
        tier_policy: Some(json!({
            "category": "api",
            "allowed_endpoints": ["goog-001", "anth-001"]
        })),
        ..ApiKeyAuthRecord::default()
    };
    assert_eq!(
        resolve_usage_allowed_node_keys(&api_key, ModelFamily::Gemini, &fleet, &[]),
        vec![CompactString::const_new("api_endpoint:goog-001")]
    );
    assert_eq!(
        resolve_usage_allowed_node_keys(&api_key, ModelFamily::Claude, &fleet, &[]),
        vec![CompactString::const_new("api_endpoint:anth-001")]
    );
    assert_eq!(
        resolve_usage_allowed_node_keys(&api_key, ModelFamily::Openai, &fleet, &[]),
        vec![CompactString::const_new(NO_ELIGIBLE_NODE_SENTINEL)]
    );

    let gem_env_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak_gem_env"),
        tier_policy: Some(json!({
            "group_type": "gemini",
            "allowed_gemini_envs": ["genv-7"]
        })),
        ..ApiKeyAuthRecord::default()
    };
    assert_eq!(
        resolve_usage_allowed_node_keys(&gem_env_key, ModelFamily::Gemini, &fleet, &[]),
        vec![CompactString::const_new("gemini_env:genv-7")]
    );

    // 4) ApiEndpoint platform resolution must reflect endpoint protocol / provider, never hardcoded "anthropic".
    assert_eq!(
        resolve_api_endpoint_usage_platform(
            fleet.get_api_endpoint("goog-001").as_deref(),
            Provider::Google
        ),
        "gemini"
    );
    assert_eq!(
        resolve_api_endpoint_usage_platform(
            fleet.get_api_endpoint("anth-001").as_deref(),
            Provider::Anthropic
        ),
        "anthropic"
    );
    assert_eq!(
        resolve_api_endpoint_usage_platform(None, Provider::Openai),
        "openai"
    );
}

#[tokio::test]
async fn unbound_api_category_key_explains_via_virtual_api_pool() {
    use gateway_store::{ApiEndpointRecord, RoutingSnapshot, StoreError};
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::{
        BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig, PoolMemberConfig, Role,
        WeightTierMode,
    };

    struct StubFleet {
        endpoints: Vec<ApiEndpointRecord>,
    }
    impl FleetSnapshotStore for StubFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            Vec::new()
        }
        fn get_api_endpoint(&self, id: &str) -> Option<Arc<ApiEndpointRecord>> {
            self.endpoints
                .iter()
                .find(|ep| ep.id.as_str() == id)
                .cloned()
                .map(Arc::new)
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            self.endpoints.iter().cloned().map(Arc::new).collect()
        }
        fn read_token_cached(&self, _path: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("unused".to_owned()))
        }
    }

    let gem_node = BackendNodeConfig {
        node_key: CompactString::const_new("api_endpoint:goog-001"),
        node_type: NodeType::ApiEndpoint,
        node_id: CompactString::const_new("goog-001"),
        provider: Provider::Google,
        protocol: Some(CompactString::const_new("gemini")),
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 5,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![
            CompactString::const_new("gemini-2.5-pro"),
            CompactString::const_new("gemini-2.5-flash"),
        ],
        capacity: NodeCapacityConfig::default(),
        enabled: true,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
        quota_override: None,
        model_allowlist: Vec::new(),
        active_hours_window: None,
        account_session_key: None,
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
    };
    let anth_node = BackendNodeConfig {
        node_key: CompactString::const_new("api_endpoint:anth-001"),
        node_type: NodeType::ApiEndpoint,
        node_id: CompactString::const_new("anth-001"),
        provider: Provider::Anthropic,
        protocol: Some(CompactString::const_new("anthropic")),
        owner_id: None,
        plan_tier: None,
        weight_tier_mode: WeightTierMode::Manual,
        weight_tier: 5,
        auto_weight_tier: None,
        sub_weight: 10,
        supported_models: vec![CompactString::const_new("claude-sonnet-4-6")],
        capacity: NodeCapacityConfig::default(),
        enabled: true,
        temp_unschedulable_until_ms: None,
        temp_unschedulable_reason: None,
        quota_override: None,
        model_allowlist: Vec::new(),
        active_hours_window: None,
        account_session_key: None,
        has_spendable_credits: None,
        codex_credits_expires_at_ms: None,
        codex_credits_balance: None,
    };
    let virtual_api_pool = PoolConfig {
        id: CompactString::const_new("__virtual_api__"),
        members: vec![
            PoolMemberConfig {
                node_key: gem_node.node_key.clone(),
                node_type: NodeType::ApiEndpoint,
                node_id: CompactString::const_new("goog-001"),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: 0,
            },
            PoolMemberConfig {
                node_key: anth_node.node_key.clone(),
                node_type: NodeType::ApiEndpoint,
                node_id: CompactString::const_new("anth-001"),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: 1,
            },
        ],
        ..PoolConfig::default()
    };
    let pool_gemini_api = PoolConfig {
        id: CompactString::const_new("pool_gemini_api"),
        members: vec![PoolMemberConfig {
            node_key: gem_node.node_key.clone(),
            node_type: NodeType::ApiEndpoint,
            node_id: CompactString::const_new("goog-001"),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 0,
        }],
        ..PoolConfig::default()
    };
    let virtual_claude_pool = PoolConfig {
        id: CompactString::const_new("__virtual_claude__"),
        ..PoolConfig::default()
    };

    let mut cfg_snap = ConfigSnapshot {
        config_version: 1,
        nodes: vec![gem_node, anth_node],
        pools: vec![
            virtual_api_pool,
            pool_gemini_api.clone(),
            virtual_claude_pool,
        ],
        ..ConfigSnapshot::default()
    };
    let engine = SchedulerEngine::new(EngineOptions::default());
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-usage-test"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: std::mem::take(&mut cfg_snap),
        ..BootstrapRequest::default()
    });
    assert!(engine.has_pool("__virtual_api__"));

    let fleet = StubFleet {
        endpoints: vec![
            ApiEndpointRecord {
                id: CompactString::const_new("goog-001"),
                node_key: CompactString::const_new("api_endpoint:goog-001"),
                protocol: CompactString::const_new("gemini"),
                enabled: true,
                ..ApiEndpointRecord::default()
            },
            ApiEndpointRecord {
                id: CompactString::const_new("anth-001"),
                node_key: CompactString::const_new("api_endpoint:anth-001"),
                protocol: CompactString::const_new("anthropic"),
                enabled: true,
                ..ApiEndpointRecord::default()
            },
        ],
    };

    // Unbound `category = "api"` key with non-empty `allowed_models` + endpoints with non-empty `supported_models`.
    let api_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak_unbound_api"),
        allowed_models: vec![CompactString::const_new("gemini-2.5-pro")],
        tier_policy: Some(json!({
            "category": "api",
            "allowed_endpoints": ["goog-001"]
        })),
        ..ApiKeyAuthRecord::default()
    };
    let snap = engine.config_snapshot();
    let families = usage_candidate_families(
        UsagePlatformParam::Any,
        api_key.effective_group_type(),
        None,
        &snap.raw.nodes,
    );
    let (pool_binding_mode, default_pool_id, allowed_pool_ids) =
        api_key.resolve_scheduler_pool_scope(&CompactString::const_new("__virtual_api__"));

    let mut selected = None;
    for (family, default_pool, protocol) in families {
        let origin_pool_id = resolve_usage_explain_pool_id(
            &api_key,
            None,
            None,
            family,
            default_pool,
            engine.has_pool("__virtual_api__"),
        );
        assert_eq!(origin_pool_id.as_str(), "__virtual_api__");
        let allowed_node_keys =
            resolve_usage_allowed_node_keys(&api_key, family, &fleet, &snap.raw.nodes);
        let req = AcquireRequest {
            request_id: CompactString::from(format!("usage_{}", family.as_str())),
            attempt_no: 1,
            controller_epoch: CompactString::default(),
            min_config_version: 0,
            origin_pool_id,
            jev_downgrade_pool_id: None,
            api_key_scope: ApiKeyScope {
                resource_routes: Vec::new(),
                image_model_ids: None,
                api_key_id: api_key.id.clone(),
                pool_binding_mode,
                default_pool_id: default_pool_id.clone(),
                allowed_pool_ids: allowed_pool_ids.clone(),
                allowed_models: api_key.allowed_models.clone(),
                owner_id: None,
                strict_tenant_only: false,
                allowed_node_keys,
            },
            model: CompactString::const_new(""),
            model_family: family,
            protocol: CompactString::from(protocol),
            machine_id: None,
            session_id: CompactString::const_new("sess_unbound_api"),
            raw_session_id: None,
            legacy_session_id: None,
            session_id_source: None,
            parent_session_id: None,
            is_ephemeral_probe: true,
            no_queue: true,
            is_admin_diagnostic: false,
            pin_node_key: None,
            exclude_nodes: Vec::new(),
            keep_pin_on_model_gate: false,
            model_gated_node_keys: Vec::new(),
            skip_session_gate: true,
            session_affinity_first: true,
            continuing_node_keys: Vec::new(),
            quota_group: None,
            is_large_cold: false,
            estimated_uncached_tokens: None,
            is_fable_model: false,
            model_group: None,
            bypass_model_group_quota: false,
            ..Default::default()
        };
        if let Ok(exp) = engine.explain(req).await {
            if let Some(sel) = exp.selected_node {
                selected = Some((exp.resolved_pool_id, sel));
                break;
            }
        }
    }

    let (resolved_pool, sel) = selected.expect("unbound api key must resolve via __virtual_api__");
    assert_eq!(resolved_pool.as_deref(), Some("__virtual_api__"));
    assert_eq!(sel.node_key.as_str(), "api_endpoint:goog-001");
    assert_eq!(
        resolve_api_endpoint_usage_platform(
            fleet.get_api_endpoint(sel.node_id.as_str()).as_deref(),
            sel.provider
        ),
        "gemini"
    );

    // Pool-bound key in `pool_gemini_api` whose endpoint has non-empty `supported_models` must also explain cleanly.
    let pool_key = ApiKeyAuthRecord {
        id: CompactString::const_new("ak_gem_pool"),
        allowed_pool_ids: vec![CompactString::const_new("pool_gemini_api")],
        tier_policy: Some(json!({
            "pool_binding_mode": "strict_pool",
            "default_pool_id": "pool_gemini_api"
        })),
        ..ApiKeyAuthRecord::default()
    };
    let pool_families = usage_candidate_families(
        UsagePlatformParam::Any,
        pool_key.effective_group_type(),
        Some(&pool_gemini_api),
        &snap.raw.nodes,
    );
    assert_eq!(pool_families.len(), 1);
    let (pf, pdef, pproto) = pool_families[0];
    let (p_mode, p_def_id, p_allowed) =
        pool_key.resolve_scheduler_pool_scope(&CompactString::from(pdef));
    let p_origin =
        resolve_usage_explain_pool_id(&pool_key, Some(&pool_gemini_api), None, pf, pdef, true);
    assert_eq!(p_origin.as_str(), "pool_gemini_api");
    let p_exp = engine
        .explain(AcquireRequest {
            request_id: CompactString::const_new("usage_pool_gem"),
            attempt_no: 1,
            controller_epoch: CompactString::default(),
            min_config_version: 0,
            origin_pool_id: p_origin,
            jev_downgrade_pool_id: None,
            api_key_scope: ApiKeyScope {
                resource_routes: Vec::new(),
                image_model_ids: None,
                api_key_id: pool_key.id.clone(),
                pool_binding_mode: p_mode,
                default_pool_id: p_def_id,
                allowed_pool_ids: p_allowed,
                allowed_models: Vec::new(),
                owner_id: None,
                strict_tenant_only: false,
                allowed_node_keys: Vec::new(),
            },
            model: CompactString::const_new(""),
            model_family: pf,
            protocol: CompactString::from(pproto),
            machine_id: None,
            session_id: CompactString::const_new("sess_pool_gem"),
            raw_session_id: None,
            legacy_session_id: None,
            session_id_source: None,
            parent_session_id: None,
            is_ephemeral_probe: true,
            no_queue: true,
            is_admin_diagnostic: false,
            pin_node_key: None,
            exclude_nodes: Vec::new(),
            keep_pin_on_model_gate: false,
            model_gated_node_keys: Vec::new(),
            skip_session_gate: true,
            session_affinity_first: true,
            continuing_node_keys: Vec::new(),
            quota_group: None,
            is_large_cold: false,
            estimated_uncached_tokens: None,
            is_fable_model: false,
            model_group: None,
            bypass_model_group_quota: false,
            ..Default::default()
        })
        .await
        .expect("pool_gemini_api explain must succeed with non-empty supported_models");
    let p_sel = p_exp
        .selected_node
        .expect("pool_gemini_api must select goog-001");
    assert_eq!(p_sel.node_key.as_str(), "api_endpoint:goog-001");
    assert_eq!(p_exp.resolved_pool_id.as_deref(), Some("pool_gemini_api"));
}

#[test]
fn bug_q7_codex_image_turn_id_isolates_action_session_id() {
    let mut h1 = HeaderMap::new();
    h1.insert("x-session-id", HeaderValue::from_static("shared-session-1"));
    h1.insert(
        "x-codex-image-turn-id",
        HeaderValue::from_static("turn-alpha"),
    );

    let mut h2 = HeaderMap::new();
    h2.insert("x-session-id", HeaderValue::from_static("shared-session-1"));
    h2.insert(
        "x-codex-image-turn-id",
        HeaderValue::from_static("turn-beta"),
    );

    let (sid1, ephem1) =
        resolve_action_session_identity(&h1, None, &CompactString::const_new("req-1"));
    let (sid2, ephem2) =
        resolve_action_session_identity(&h2, None, &CompactString::const_new("req-2"));
    assert!(!ephem1);
    assert!(!ephem2);
    assert_eq!(
        sid1,
        gateway_proto::uuid_from_seed("codex-image-turn:turn-alpha")
    );
    assert_eq!(
        sid2,
        gateway_proto::uuid_from_seed("codex-image-turn:turn-beta")
    );
    assert_ne!(sid1, sid2);
    assert_ne!(sid1.as_str(), "shared-session-1");

    // Absent or whitespace-only `x-codex-image-turn-id` remains ephemeral.
    let mut h_blank = HeaderMap::new();
    h_blank.insert("x-session-id", HeaderValue::from_static("shared-session-1"));
    h_blank.insert("x-codex-image-turn-id", HeaderValue::from_static("   "));
    let (sid_blank, ephem_blank) =
        resolve_action_session_identity(&h_blank, None, &CompactString::const_new("req-3"));
    assert!(ephem_blank);
    assert_eq!(sid_blank.as_str(), "shared-session-1");
}

#[test]
fn gemini_image_routing_and_agy1527_param_normalization_aligns_with_craggemini() {
    for model in [
        "gemini-nano-banana-3",
        "nano-banana-3",
        "gemini-3.1-flash-image",
        "gemini-3.1-flash-lite-image",
        "gemini-2.5-flash-image",
        "gemini-3-pro-image",
        "models/GEMINI-3-PRO-IMAGE-PREVIEW",
        "gemini-2.5-flash-image-001",
        "nano-banana-2",
        "nano-banana-pro-preview",
        "imagen-3.0-generate-002",
    ] {
        assert!(
            is_gemini_routed_image_model(model),
            "expected Gemini image routing for `{model}`"
        );
    }
    for model in [
        "gpt-image-1",
        "gemini-2.5-pro",
        "models/gemini-3-flash",
        "ag-gpt-5",
        "nano-banana-",
    ] {
        assert!(
            !is_gemini_routed_image_model(model),
            "unexpected image model: {model}"
        );
    }

    // Omitted model defaults cleanly & OpenAI `size` maps to agy 7-ratio enum; `n` clamps 1..=4.
    let mut gen_body = json!({
        "prompt": "watercolor sunrise",
        "size": "1792x1024",
        "n": 7
    });
    normalize_gemini_image_outbound_body(&mut gen_body, "").unwrap();
    assert_eq!(gen_body["model"], "gemini-nano-banana-3");
    assert_eq!(gen_body["aspect_ratio"], "16:9");
    assert_eq!(gen_body["n"], 4);

    let mut nb3_body = json!({ "prompt": "circle" });
    normalize_gemini_image_outbound_body(&mut nb3_body, "nano-banana-3").unwrap();
    assert_eq!(nb3_body["model"], "gemini-nano-banana-3");

    for (raw, expected) in [
        ("1024x1024", "1:1"),
        ("1792x1024", "16:9"),
        ("1024x1792", "9:16"),
        ("1536x1024", "3:2"),
        ("1024x1536", "2:3"),
        ("1024x768", "4:3"),
        ("768x1024", "3:4"),
        ("21:9", "16:9"),
        ("4:5", "3:4"),
        ("5:4", "4:3"),
    ] {
        assert_eq!(
            parse_aspect_or_size_to_agy_ratio(raw),
            Some(expected),
            "size/ratio `{raw}`"
        );
    }
    assert_eq!(parse_aspect_or_size_to_agy_ratio("auto"), None);

    // Explicit `aspectRatio` overrides `size`, clamps to 7 ratios, and canonicalizes `nano-banana-2`.
    let mut override_body = json!({
        "model": "nano-banana-2",
        "prompt": "cat",
        "size": "1024x1024",
        "aspectRatio": "4:5"
    });
    normalize_gemini_image_outbound_body(&mut override_body, "nano-banana-2").unwrap();
    assert_eq!(override_body["model"], "gemini-3.1-flash-image");
    assert_eq!(override_body["aspect_ratio"], "3:4");
    assert!(override_body.get("aspectRatio").is_none());

    // Reference images: up to 3 (data URL + `{source}` base64) succeed; >3 fails closed.
    let mut edit_ok = json!({
        "model": "gemini-3.1-flash-image",
        "prompt": "combine",
        "images": [
            "data:image/png;base64,iVBORw0KGgo=",
            {"source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}}
        ],
        "image": {"url": "data:image/jpeg;base64,/9j/4AAQ"}
    });
    normalize_gemini_image_outbound_body(&mut edit_ok, "gemini-3.1-flash-image").unwrap();
    assert_eq!(edit_ok["images"].as_array().unwrap().len(), 3);
    assert_eq!(
        edit_ok["images"][0]["image_url"],
        "data:image/png;base64,iVBORw0KGgo="
    );
    assert_eq!(edit_ok["images"][1]["source"]["type"], "base64");
    assert_eq!(
        edit_ok["images"][2]["image_url"],
        "data:image/jpeg;base64,/9j/4AAQ"
    );
    assert!(edit_ok.get("image").is_none());

    let mut edit_too_many = json!({
        "model": "gemini-3.1-flash-image",
        "prompt": "too many",
        "images": [
            {"image_url": "data:image/png;base64,AA=="},
            {"image_url": "data:image/png;base64,BB=="},
            {"image_url": "data:image/png;base64,CC=="}
        ],
        "mask": {"image_url": "data:image/png;base64,DD=="}
    });
    let err = normalize_gemini_image_outbound_body(&mut edit_too_many, "gemini-3.1-flash-image")
        .unwrap_err();
    assert!(err.contains("at most 3"), "{err}");

    let mut bad_n = json!({"prompt": "bad n", "n": 0});
    assert!(normalize_gemini_image_outbound_body(&mut bad_n, "").is_err());
}

#[test]
fn action_failure_report_and_max_switches_zero_semantics() {
    let r504 = action_failure_report(
        504,
        Some("worker_timeout"),
        Some("timed out"),
        None,
        None,
        None,
    );
    assert_eq!(r504.error_class, ErrorClass::Timeout);
    let r502 = action_failure_report(502, Some("upstream_transport"), None, None, None, None);
    assert_eq!(r502.error_class, ErrorClass::Server5xx);

    let routing = json!({
        "failover": {
            "max_account_switches": 0,
            "max_total_attempts": 12,
            "total_retry_deadline_ms": 150
        },
        "gemini": {
            "failover": {
                "max_account_switches": 0
            }
        }
    });
    let eff = gateway_upstream::FailoverConfig::default().resolve_with_routing(&routing);
    assert_eq!(eff.max_account_switches, 0);
    assert_eq!(eff.resolve_gemini_max_switches(&routing), 0);
    assert_eq!(eff.total_retry_deadline_ms, 150);
    let max_attempts = eff
        .max_account_switches
        .saturating_add(1)
        .min(eff.max_total_attempts.max(1))
        .min(eff.effective_account_cap())
        .clamp(1, 16);
    assert_eq!(max_attempts, 1);
}

#[test]
fn gemini_image_failover_allows_explicit_failoverable_404_and_blocks_non_failoverable_404() {
    let empty = HeaderMap::new();
    // Flat craggemini 404 model_not_found with failoverable: true -> failover
    let flat_404 = r#"{"code":"model_not_found","error":"Unknown model ID: gemini-nano-banana-3","failoverable":true,"retryable":false,"source":"acp"}"#;
    assert!(is_failoverable_gemini_image_response(
        StatusCode::NOT_FOUND,
        &empty,
        flat_404,
    ));
    // Nested error object + top-level failoverable: true -> failover
    let top_404 = r#"{"error":{"code":"gemini_model_unavailable","message":"Unknown model ID"},"failoverable":true}"#;
    assert!(is_failoverable_gemini_image_response(
        StatusCode::NOT_FOUND,
        &empty,
        top_404,
    ));
    // Header x-should-failover: true on 404 -> failover
    let mut hdr_true = HeaderMap::new();
    hdr_true.insert("x-should-failover", HeaderValue::from_static("true"));
    assert!(is_failoverable_gemini_image_response(
        StatusCode::NOT_FOUND,
        &hdr_true,
        r#"{"error":{"code":"gemini_model_unavailable"}}"#,
    ));
    // 404 without failoverable or with failoverable: false -> stop
    assert!(!is_failoverable_gemini_image_response(
        StatusCode::NOT_FOUND,
        &empty,
        r#"{"error":{"code":"not_found","message":"route not found"}}"#,
    ));
    assert!(!is_failoverable_gemini_image_response(
        StatusCode::NOT_FOUND,
        &empty,
        r#"{"code":"model_not_found","error":"Unknown model ID","failoverable":false}"#,
    ));
    // 400 Bad Request stays non-failoverable even if body claims failoverable: true
    assert!(!is_failoverable_gemini_image_response(
        StatusCode::BAD_REQUEST,
        &empty,
        r#"{"error":{"code":"invalid_request","failoverable":true}}"#,
    ));
    // 403 / 503 obey existing failoverable-action semantics + explicit false override
    assert!(is_failoverable_gemini_image_response(
        StatusCode::FORBIDDEN,
        &empty,
        r#"{"error":{"code":"gemini_account_ineligible"}}"#,
    ));
    assert!(!is_failoverable_gemini_image_response(
        StatusCode::FORBIDDEN,
        &empty,
        r#"{"error":{"code":"gemini_account_ineligible","failoverable":false}}"#,
    ));
    assert!(!is_failoverable_gemini_image_response(
        StatusCode::OK,
        &hdr_true,
        r#"{"data":[{"b64_json":"abc"}]}"#,
    ));
}

#[test]
fn codex_image_stream_usage_extraction_and_quota_header_forwarding() {
    let big_b64 = "A".repeat(4096);
    let event_json = format!(
        r#"{{"type":"image_generation.completed","b64_json":"{big_b64}","usage":{{"input_tokens":120,"output_tokens":340,"total_tokens":460,"input_tokens_details":{{"text_tokens":20,"image_tokens":100}},"output_tokens_details":{{"image_tokens":340}}}}}}"#
    );
    let mut evidence = CodexImageStreamEvidence::default();
    evidence.observe(None, &event_json);
    assert!(evidence.delivered());
    let usage = evidence.usage.expect("usage object");
    assert_eq!(usage["input_tokens_details"]["image_tokens"], 100);
    assert_eq!(usage["output_tokens_details"]["image_tokens"], 340);

    let mut partial = CodexImageStreamEvidence::default();
    for data in [
        r#"{"type":"image_generation.partial_image","partial_image_b64":"a"}"#,
        "[DONE]",
        r#"{"usage":{}}"#,
        r#"{"type":"image_generation.completed","b64_json":""}"#,
    ] {
        partial.observe(None, data);
        assert!(!partial.delivered());
    }
    partial.observe(
        Some("image_edit.completed"),
        r#"{"url":"https://example.invalid/image"}"#,
    );
    assert!(partial.delivered());
    partial.observe(Some("error"), r#"{"message":"broken"}"#);
    assert!(!partial.delivered());

    let mut src = HeaderMap::new();
    src.insert(
        "x-image-gen-primary-used-percent",
        HeaderValue::from_static("42"),
    );
    src.insert(
        "x-imagegen-premium-allowed",
        HeaderValue::from_static("100"),
    );
    src.insert("x-internal-secret", HeaderValue::from_static("nope"));
    let mut dst = HeaderMap::new();
    forward_codex_image_quota_headers(&src, &mut dst);
    assert_eq!(dst.get("x-image-gen-primary-used-percent").unwrap(), "42");
    assert_eq!(dst.get("x-imagegen-premium-allowed").unwrap(), "100");
    assert!(dst.get("x-internal-secret").is_none());
}

#[test]
fn image_model_bridge_extracts_last_user_turn_for_chat_and_responses() {
    // 1. Chat Completions text-only -> generations + option passthrough
    let chat_gen = json!({
        "model": "gpt-image-2",
        "size": "1024x1024",
        "quality": "high",
        "n": 2,
        "messages": [
            { "role": "user", "content": "earlier prompt" },
            { "role": "assistant", "content": "ok" },
            { "role": "user", "content": "draw a red fox" }
        ]
    });
    let turn = images_request_from_turn(WireProtocol::OpenAiChat, &chat_gen).unwrap();
    assert_eq!(turn.kind, "generations");
    assert_eq!(turn.body["model"], "gpt-image-2");
    assert_eq!(turn.body["prompt"], "draw a red fox");
    assert_eq!(turn.body["size"], "1024x1024");
    assert_eq!(turn.body["quality"], "high");
    assert_eq!(turn.body["n"], 2);
    assert!(turn.body.get("images").is_none());

    // 2. Chat Completions with `image_url` -> edits
    let chat_edit = json!({
        "model": "gpt-image-2.6-flare",
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": "make it snowy" },
                { "type": "image_url", "image_url": { "url": "https://example.com/a.png" } }
            ]
        }]
    });
    let edit_turn = images_request_from_turn(WireProtocol::OpenAiChat, &chat_edit).unwrap();
    assert_eq!(edit_turn.kind, "edits");
    assert_eq!(edit_turn.body["prompt"], "make it snowy");
    assert_eq!(
        edit_turn.body["images"][0]["image_url"],
        "https://example.com/a.png"
    );

    // 3. Responses string input -> generations
    let resp_gen = json!({
        "model": "gpt-image-2",
        "input": "a mountain sunrise",
        "output_format": "webp"
    });
    let rturn = images_request_from_turn(WireProtocol::OpenAiResponses, &resp_gen).unwrap();
    assert_eq!(rturn.kind, "generations");
    assert_eq!(rturn.body["prompt"], "a mountain sunrise");
    assert_eq!(rturn.body["output_format"], "webp");

    // 4. Responses multi-part with `input_image` (image_url + file_id) -> edits
    let resp_edit = json!({
        "model": "gpt-image-2",
        "input": [
            { "role": "user", "content": [{ "type": "input_text", "text": "ignore me" }] },
            {
                "type": "message",
                "role": "user",
                "content": [
                    { "type": "input_text", "text": "combine these" },
                    { "type": "input_image", "image_url": "data:image/png;base64,AAA" },
                    { "type": "input_image", "file_id": "file_123" }
                ]
            }
        ]
    });
    let redit = images_request_from_turn(WireProtocol::OpenAiResponses, &resp_edit).unwrap();
    assert_eq!(redit.kind, "edits");
    assert_eq!(redit.body["prompt"], "combine these");
    assert_eq!(redit.body["images"].as_array().unwrap().len(), 2);
    assert_eq!(
        redit.body["images"][0]["image_url"],
        "data:image/png;base64,AAA"
    );
    assert_eq!(redit.body["images"][1]["file_id"], "file_123");

    // 5. Missing prompt -> `prompt_required`
    let no_prompt = json!({
        "model": "gpt-image-2",
        "messages": [{ "role": "user", "content": [{ "type": "image_url", "image_url": "data:image/png;base64,AAA" }] }]
    });
    let err = images_request_from_turn(WireProtocol::OpenAiChat, &no_prompt).unwrap_err();
    assert_eq!(err.code, "prompt_required");
    assert_eq!(err.param, Some("messages"));

    // 6. Unsupported protocol -> `model_not_supported`
    let bad_proto = images_request_from_turn(WireProtocol::Anthropic, &chat_gen).unwrap_err();
    assert_eq!(bad_proto.code, "model_not_supported");
}

#[test]
fn image_model_bridge_renders_chat_and_responses_json_and_sse() {
    let upstream_payload = json!({
        "created": 1_700_000_000,
        "output_format": "png",
        "size": "1024x1024",
        "quality": "high",
        "background": "opaque",
        "data": [
            { "b64_json": "QUJD", "mime_type": "image/jpeg", "revised_prompt": "a bright fox" },
            { "url": "https://cdn.example.com/2.png" }
        ],
        "usage": {
            "input_tokens": 12,
            "output_tokens": 256,
            "total_tokens": 268
        }
    });

    // 1. Chat JSON
    let ImageBridgeRendered::Json(chat_json) = render_image_model_answer(
        WireProtocol::OpenAiChat,
        &upstream_payload,
        "gpt-image-2",
        false,
        false,
    )
    .unwrap() else {
        panic!("expected chat JSON");
    };
    assert_eq!(chat_json["object"], "chat.completion");
    assert_eq!(chat_json["model"], "gpt-image-2");
    let content = chat_json["choices"][0]["message"]["content"]
        .as_str()
        .unwrap();
    assert!(content.contains("![image 1](data:image/jpeg;base64,QUJD)"));
    assert!(content.contains("![image 2](https://cdn.example.com/2.png)"));
    assert_eq!(chat_json["usage"]["prompt_tokens"], 12);
    assert_eq!(chat_json["usage"]["completion_tokens"], 256);
    assert_eq!(chat_json["usage"]["total_tokens"], 268);

    // 2. Chat SSE with include_usage=true
    let ImageBridgeRendered::Sse(chat_sse) = render_image_model_answer(
        WireProtocol::OpenAiChat,
        &upstream_payload,
        "gpt-image-2",
        true,
        true,
    )
    .unwrap() else {
        panic!("expected chat SSE");
    };
    assert!(chat_sse.contains("chat.completion.chunk"));
    assert!(chat_sse.contains("![image 1](data:image/jpeg;base64,QUJD)"));
    assert!(chat_sse.contains("\"prompt_tokens\":12"));
    assert!(chat_sse.ends_with("data: [DONE]\n\n"));

    // 3. Responses JSON
    let ImageBridgeRendered::Json(resp_json) = render_image_model_answer(
        WireProtocol::OpenAiResponses,
        &upstream_payload,
        "gpt-image-2",
        false,
        false,
    )
    .unwrap() else {
        panic!("expected responses JSON");
    };
    assert_eq!(resp_json["object"], "response");
    assert_eq!(resp_json["status"], "completed");
    let out = resp_json["output"].as_array().unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(out[0]["type"], "image_generation_call");
    assert_eq!(out[0]["result"], "QUJD");
    assert_eq!(out[0]["output_format"], "jpeg");
    assert_eq!(out[0]["revised_prompt"], "a bright fox");
    assert_eq!(out[1]["result"], "https://cdn.example.com/2.png");
    assert_eq!(out[1]["output_format"], "png");
    assert_eq!(resp_json["usage"]["input_tokens"], 12);
    assert_eq!(resp_json["usage"]["output_tokens"], 256);
    assert_eq!(resp_json["usage"]["total_tokens"], 268);

    // 4. Responses SSE (monotonic sequence_number, NO [DONE])
    let ImageBridgeRendered::Sse(resp_sse) = render_image_model_answer(
        WireProtocol::OpenAiResponses,
        &upstream_payload,
        "gpt-image-2",
        true,
        false,
    )
    .unwrap() else {
        panic!("expected responses SSE");
    };
    assert!(resp_sse.contains("event: response.created\n"));
    assert!(resp_sse.contains("event: response.image_generation_call.completed\n"));
    assert!(resp_sse.contains("event: response.completed\n"));
    assert!(!resp_sse.contains("[DONE]"));

    // A GIF product keeps its own MIME label.
    let gif = json!({ "output_format": "gif", "data": [{ "b64_json": "R0lG" }] });
    let ImageBridgeRendered::Json(gif_chat) =
        render_image_model_answer(WireProtocol::OpenAiChat, &gif, "gpt-image-2", false, false)
            .unwrap()
    else {
        panic!("expected chat JSON");
    };
    assert_eq!(
        gif_chat["choices"][0]["message"]["content"],
        "![image 1](data:image/gif;base64,R0lG)"
    );

    // 5. Empty upstream data -> upstream_invalid_body
    let empty_err = render_image_model_answer(
        WireProtocol::OpenAiChat,
        &json!({ "data": [] }),
        "gpt-image-2",
        false,
        false,
    )
    .unwrap_err();
    assert_eq!(empty_err.code, "upstream_invalid_body");
}

#[tokio::test]
async fn images_remote_url_materialization_reuses_ssrf_and_size_guards() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // Valid minimal 1x1 PNG binary
    let tiny_png: Vec<u8> = vec![
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
    ];
    let png_bytes = std::sync::Arc::new(tiny_png);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_png = std::sync::Arc::clone(&png_bytes);
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let png = std::sync::Arc::clone(&srv_png);
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    png.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&png).await;
            });
        }
    });

    let ok_url = format!("http://{addr}/pic.png");

    // 1. Default SSRF guard blocks loopback & IMDS & non-HTTP schemes
    let strict_opts = gateway_upstream::RemoteImageMaterializeOptions::default();
    let mut ssrf_body = json!({ "image": ok_url.clone() });
    assert!(
        materialize_images_request_body(&mut ssrf_body, &strict_opts)
            .await
            .is_err()
    );
    let mut imds_body = json!({ "mask": "http://169.254.169.254/latest/meta-data" });
    assert!(
        materialize_images_request_body(&mut imds_body, &strict_opts)
            .await
            .is_err()
    );
    let mut file_body = json!({ "images": [{ "image_url": "file:///etc/passwd" }] });
    assert!(
        materialize_images_request_body(&mut file_body, &strict_opts)
            .await
            .is_err()
    );

    // 2. With loopback allowed for local test server, materializes `image`, `images`, `mask`,
    //    while preserving `data:`, `sediment://`, and `file_id` untouched.
    let local_opts = gateway_upstream::RemoteImageMaterializeOptions {
        block_private_ips: false,
        ..Default::default()
    };
    let mut body = json!({
        "image": ok_url.clone(),
        "images": [
            { "image_url": ok_url.clone() },
            { "url": ok_url.clone() },
            { "image_url": "data:image/png;base64,ALREADY" },
            { "image_url": "sediment://file_001" },
            { "file_id": "file_abc" }
        ],
        "mask": ok_url.clone()
    });
    let materialized = materialize_images_request_body(&mut body, &local_opts)
        .await
        .unwrap();
    assert_eq!(materialized, 4);
    assert!(
        body["image"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
    assert!(
        body["images"][0]["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
    assert!(
        body["images"][1]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
    assert_eq!(
        body["images"][2]["image_url"],
        "data:image/png;base64,ALREADY"
    );
    assert_eq!(body["images"][3]["image_url"], "sediment://file_001");
    assert_eq!(body["images"][4]["file_id"], "file_abc");
    assert!(
        body["mask"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );

    // 3. Size cap enforcement
    let tiny_cap_opts = gateway_upstream::RemoteImageMaterializeOptions {
        block_private_ips: false,
        max_bytes: 16,
        ..Default::default()
    };
    let mut big_body = json!({ "image": ok_url });
    assert!(
        materialize_images_request_body(&mut big_body, &tiny_cap_opts)
            .await
            .is_err()
    );

    srv.abort();
}

#[test]
fn codex_account_ref_prefers_vm_id_over_chatgpt_account_id() {
    let account_uuid = CompactString::const_new("00000000-0000-4000-8000-000000000012");
    let with_both = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-12"),
        account_id: Some(account_uuid),
        ..Default::default()
    };
    assert_eq!(codex_account_ref(&with_both), "vm-12");

    let with_whitespace = VmRuntimeRecord {
        vm_id: CompactString::const_new("  vm-04  "),
        account_id: Some(CompactString::const_new("acct-uuid")),
        ..Default::default()
    };
    assert_eq!(codex_account_ref(&with_whitespace), "vm-04");

    let blank_vm_id = VmRuntimeRecord {
        vm_id: CompactString::const_new("   "),
        account_id: Some(CompactString::const_new("  acct-fallback  ")),
        ..Default::default()
    };
    assert_eq!(codex_account_ref(&blank_vm_id), "acct-fallback");

    let both_empty = VmRuntimeRecord::default();
    assert_eq!(codex_account_ref(&both_empty), "");
}

#[test]
fn codex_billing_account_id_prefers_chatgpt_account_over_vm_id() {
    let with_both = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-12"),
        account_id: Some(CompactString::const_new(
            "00000000-0000-4000-8000-000000000012",
        )),
        ..Default::default()
    };
    assert_eq!(codex_account_ref(&with_both), "vm-12");
    assert_eq!(
        codex_billing_account_id(&with_both),
        "00000000-0000-4000-8000-000000000012"
    );

    let vm_only = VmRuntimeRecord {
        vm_id: CompactString::const_new("vm-12"),
        account_id: None,
        ..Default::default()
    };
    assert_eq!(codex_billing_account_id(&vm_only), "vm-12");
}

#[tokio::test]
async fn models_catalog_enforces_v1beta_group_isolation_strict_pool_override_and_resource_pins() {
    use crate::handover::{GatewayRole, HandoverCoordinator};
    use crate::proxy::{GatewayDataPlane, GatewayHttpState, extract_api_key_token_with_uri};
    use axum::http::{HeaderMap, HeaderValue, Uri};
    use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier, NoopPreDispatchGate};
    use gateway_store::{
        ApiEndpointRecord, ApiKeyAuthRecord, AuthStore, BillingDelta, ConcurrencyPermit,
        DrainStats, FleetSnapshotStore, InflightMeta, LogSink, RequestAttemptRow, RequestDebugRow,
        RoutingSnapshot, StoreError, UsageLogRow, VmRuntimeRecord,
    };
    use gateway_upstream::{
        AgentSessionClient, ApiDirectClient, ClusterDirectDialer, CragUdsClient, FailoverRunner,
        PriceCatalog,
    };
    use scheduler_core::{EngineOptions, SchedulerEngine};
    use scheduler_proto::{
        BackendNodeConfig, BootstrapRequest, ConfigSnapshot, MemberRole, NodeCapacityConfig,
        NodeType, PoolConfig, PoolMemberConfig, Provider, ProviderScope, Role, WeightTierMode,
    };
    use serde_json::Value;
    use std::path::Path;

    struct StubAuth {
        keys: std::collections::HashMap<String, ApiKeyAuthRecord>,
    }
    #[async_trait::async_trait]
    impl AuthStore for StubAuth {
        async fn read_setting_json(&self, key: &str) -> Result<Option<Value>, StoreError> {
            Ok((key == "model_policy").then(|| {
                json!({"models": {
                    "claude-opus-5-5": {
                        "display_name": "Opus 5.5",
                        "family": "opus",
                        "capabilities": {
                            "context_window": 1_000_000,
                            "supports_1m": true,
                            "thinking_mode": "adaptive_only",
                            "supports_adaptive": true,
                            "requires_adaptive": true,
                            "supports_effort": true,
                            "supports_context_management": true
                        },
                        "params": {"max_tokens_cap": 128_000}
                    },
                    "claude-opus-5.6": {"display_name": "Manual"},
                    "claude-opus-5-6": {"params": {"max_tokens_cap": 7777}}
                }})
            }))
        }
        async fn authenticate_api_key(
            &self,
            raw_key: &str,
        ) -> Result<Option<ApiKeyAuthRecord>, StoreError> {
            Ok(self.keys.get(raw_key).cloned())
        }
        async fn acquire_concurrency(
            &self,
            key_id: &str,
            _max_conc: u32,
        ) -> Result<ConcurrencyPermit, StoreError> {
            Ok(ConcurrencyPermit::new(key_id, "tok", None))
        }
        async fn record_billing_delta(&self, _delta: BillingDelta) -> Result<(), StoreError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct StubFleet {
        gemini_probed: std::sync::atomic::AtomicBool,
    }
    impl FleetSnapshotStore for StubFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot::default())
        }
        fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            Vec::new()
        }
        fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            Vec::new()
        }
        fn read_token_cached(&self, _path: &Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::NotFound("unused".to_owned()))
        }
        fn gemini_models(&self, node_key: &str) -> Option<Arc<Vec<String>>> {
            if !self.gemini_probed.load(std::sync::atomic::Ordering::SeqCst) {
                return None;
            }
            let ids: &[&str] = match node_key {
                "gemini_env:a" => &["gemini-3.1-pro-low", "gemini-3.1-pro-high"],
                "gemini_env:b" => &["claude-opus-5-5-high", "gemini-2.5-flash"],
                _ => return None,
            };
            Some(Arc::new(ids.iter().map(|id| (*id).to_owned()).collect()))
        }
    }

    struct AllowLicense;
    impl CragLicenseVerifier for AllowLicense {
        fn check_slot(&self, _: &Path, _: &VmRuntimeRecord, _: i64) -> CragLicenseVerdict {
            CragLicenseVerdict::Allowed
        }
    }

    struct StubLog;
    #[async_trait::async_trait]
    impl LogSink for StubLog {
        fn enqueue_usage(&self, _: UsageLogRow) {}
        fn enqueue_attempt(&self, _: RequestAttemptRow) {}
        fn enqueue_debug(&self, _: RequestDebugRow) {}
        fn mark_inflight(&self, _: &str, _: &InflightMeta) {}
        fn clear_inflight(&self, _: &str) {}
        async fn drain(&self, _: std::time::Duration) -> Result<DrainStats, StoreError> {
            Ok(DrainStats::default())
        }
    }

    // Verify case-insensitive Bearer parsing (RFC 7235)
    let mut bearer_hdrs = HeaderMap::new();
    bearer_hdrs.insert(
        http::header::AUTHORIZATION,
        HeaderValue::from_static("BEARER   sk-vm-case-test"),
    );
    assert_eq!(
        extract_api_key_token_with_uri(&bearer_hdrs, None).as_deref(),
        Some("sk-vm-case-test")
    );

    let make_node = |key: &str, nt: NodeType, id: &str, provider: Provider, plan: Option<&str>| {
        BackendNodeConfig {
            node_key: CompactString::from(key),
            node_type: nt,
            node_id: CompactString::from(id),
            provider,
            protocol: None,
            owner_id: None,
            plan_tier: plan.map(CompactString::from),
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 5,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: Vec::new(),
            capacity: NodeCapacityConfig::default(),
            enabled: true,
            temp_unschedulable_until_ms: None,
            temp_unschedulable_reason: None,
            quota_override: None,
            model_allowlist: Vec::new(),
            active_hours_window: None,
            account_session_key: None,
            has_spendable_credits: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
        }
    };

    let codex_pro = make_node(
        "codex_vm:vm-codex-pro",
        NodeType::CodexVm,
        "vm-codex-pro",
        Provider::Openai,
        Some("pro"),
    );
    let codex_free = make_node(
        "codex_vm:vm-codex-free",
        NodeType::CodexVm,
        "vm-codex-free",
        Provider::Openai,
        Some("free"),
    );
    let claude_vm = make_node(
        "claude_vm:vm-claude-1",
        NodeType::ClaudeVm,
        "vm-claude-1",
        Provider::Anthropic,
        None,
    );

    let pool_openai = PoolConfig {
        id: CompactString::const_new("pool_oai12345"),
        enabled: true,
        provider_scope: ProviderScope::Openai,
        members: vec![PoolMemberConfig {
            node_key: codex_pro.node_key.clone(),
            node_type: NodeType::CodexVm,
            node_id: codex_pro.node_id.clone(),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 0,
        }],
        ..PoolConfig::default()
    };

    let gemini = |id: &str| {
        let key = format!("gemini_env:{id}");
        make_node(&key, NodeType::GeminiEnv, id, Provider::Google, None)
    };
    let gemini_pool = |pool: &'static str, envs: &[&str]| PoolConfig {
        id: CompactString::const_new(pool),
        enabled: true,
        provider_scope: ProviderScope::Google,
        members: envs
            .iter()
            .map(|id| PoolMemberConfig {
                node_key: CompactString::from(format!("gemini_env:{id}")),
                node_type: NodeType::GeminiEnv,
                node_id: CompactString::from(*id),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: 0,
            })
            .collect(),
        ..PoolConfig::default()
    };

    let engine = Arc::new(SchedulerEngine::new(EngineOptions::default()));
    engine.bootstrap(BootstrapRequest {
        controller_epoch: CompactString::const_new("ep-models-scope"),
        role: Role::Leader,
        config_version: Some(1),
        config_snapshot: ConfigSnapshot {
            config_version: 1,
            nodes: vec![codex_pro, codex_free, claude_vm, gemini("a"), gemini("b")],
            pools: vec![
                pool_openai,
                gemini_pool("__virtual_gemini__", &["a", "b"]),
                gemini_pool("pool_gem_a", &["a"]),
            ],
            ..Default::default()
        },
        active_sticky_bindings: vec![],
        active_penalties: vec![],
        initial_telemetry: vec![],
        sticky_reset_watermarks: vec![],
        ..Default::default()
    });

    let mut keys = std::collections::HashMap::new();
    keys.insert(
        "k_claude".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_claude"),
            status: CompactString::const_new("active"),
            allowed_vms: vec![CompactString::const_new("vm-claude-1")],
            tier_policy: Some(json!({ "category": "oauth", "group_type": "anthropic" })),
            ..Default::default()
        },
    );
    keys.insert(
        "k_oai".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_oai"),
            status: CompactString::const_new("active"),
            allowed_vms: vec![CompactString::const_new("vm-codex-pro")],
            tier_policy: Some(json!({ "category": "oauth", "group_type": "openai" })),
            ..Default::default()
        },
    );
    keys.insert(
        "k_oai_free".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_oai_free"),
            status: CompactString::const_new("active"),
            allowed_vms: vec![CompactString::const_new("vm-codex-free")],
            tier_policy: Some(json!({ "category": "oauth", "group_type": "openai" })),
            ..Default::default()
        },
    );
    keys.insert(
        "k_strict_stale_gem".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_strict_stale"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("pool_oai12345")],
            tier_policy: Some(json!({
                "category": "oauth",
                "group_type": "gemini",
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool_oai12345"
            })),
            ..Default::default()
        },
    );
    keys.insert(
        "k_res_codex".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_res_codex"),
            status: CompactString::const_new("active"),
            allowed_vms: vec![CompactString::const_new("vm-codex-pro")],
            tier_policy: Some(json!({
                "category": "oauth",
                "group_type": "all",
                "permission_tier": "resource",
                "allowed_gemini_envs": []
            })),
            ..Default::default()
        },
    );

    keys.insert(
        "k_gem".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_gem"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({ "category": "oauth", "group_type": "gemini" })),
            ..Default::default()
        },
    );
    keys.insert(
        "k_gem_a".to_owned(),
        ApiKeyAuthRecord {
            id: CompactString::const_new("ak_gem_a"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("pool_gem_a")],
            tier_policy: Some(json!({
                "category": "oauth",
                "group_type": "gemini",
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool_gem_a"
            })),
            ..Default::default()
        },
    );

    let auth: Arc<dyn AuthStore> = Arc::new(StubAuth { keys });
    let stub_fleet = Arc::new(StubFleet::default());
    let fleet: Arc<dyn FleetSnapshotStore> = stub_fleet.clone();
    let log: Arc<dyn LogSink> = Arc::new(StubLog);
    let crag = Arc::new(CragUdsClient::new(
        std::env::temp_dir(),
        Arc::clone(&fleet),
        Arc::new(AllowLicense),
    ));
    let failover = Arc::new(FailoverRunner::new(
        Arc::clone(&engine),
        Arc::clone(&auth),
        Arc::clone(&fleet),
        Arc::clone(&log),
        Arc::new(NoopPreDispatchGate),
        Arc::clone(&crag),
        Arc::new(ApiDirectClient::default()),
    ));
    let dp = GatewayDataPlane {
        engine: Arc::clone(&engine),
        auth_store: Arc::clone(&auth),
        fleet_store: Arc::clone(&fleet),
        pre_dispatch: Arc::new(NoopPreDispatchGate),
        failover,
        log_sink: Arc::clone(&log),
        agent_sessions: Arc::new(AgentSessionClient::new(crag)),
        price_catalog: Arc::new(PriceCatalog::new()),
        direct_dialer: Arc::new(ClusterDirectDialer::default()),
        observability: None,
    };
    let state = GatewayHttpState::new(
        Arc::new(HandoverCoordinator::new(GatewayRole::Leader, None)),
        Some(dp.clone()),
    );

    let call = |key: &str, route: ModelsEndpointRoute| {
        let state = state.clone();
        let dp = dp.clone();
        let key = key.to_owned();
        async move {
            let mut hdrs = HeaderMap::new();
            hdrs.insert(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {key}")).unwrap(),
            );
            let uri: Uri = "/v1/models".parse().unwrap();
            let resp = handle_models_route(&state, &dp, route, None, &hdrs, &uri).await;
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let val: Value = serde_json::from_slice(&bytes).unwrap();
            (status, val)
        }
    };

    let (st, v) = call("k_claude", ModelsEndpointRoute::ListOpenAi { v1: true }).await;
    assert_eq!(st, StatusCode::OK);
    for id in ["claude-opus-5-5", "claude-opus-5-6", "claude-sonnet-5-6"] {
        let data = v["data"].as_array().unwrap();
        assert_eq!(data.iter().filter(|row| row["id"] == id).count(), 1, "{id}");
        let row = data.iter().find(|row| row["id"] == id).unwrap();
        assert_eq!(row["max_input_tokens"], 1_000_000);
        assert_eq!(
            row["capabilities"]["image_input"]["supported"], true,
            "{id}"
        );
        assert_eq!(row["capabilities"]["pdf_input"]["supported"], true, "{id}");
        assert_eq!(
            row["capabilities"]["structured_outputs"]["supported"], true,
            "{id}"
        );
        assert_eq!(
            row["capabilities"]["context_management"]["supported"], true,
            "{id}"
        );
        assert_eq!(row["capabilities"]["thinking"]["supported"], true, "{id}");
        if id == "claude-opus-5-6" {
            assert_eq!(row["display_name"], "Manual");
            assert_eq!(row["max_tokens"], 7777);
        } else {
            assert_eq!(row["max_tokens"], 128_000);
        }
        assert_eq!(gateway_proto::min_cacheable_tokens(id), 512);
    }

    // Single-model lookup (`GET /v1/models/claude-opus-5-6`) must expose the same vision capability.
    {
        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer k_claude"),
        );
        let uri: Uri = "/v1/models/claude-opus-5-6".parse().unwrap();
        let resp = handle_models_route(
            &state,
            &dp,
            ModelsEndpointRoute::Single { v1beta: false },
            Some("claude-opus-5-6".to_owned()),
            &hdrs,
            &uri,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let single: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(single["id"], "claude-opus-5-6");
        assert_eq!(single["capabilities"]["image_input"]["supported"], true);
        assert_eq!(single["capabilities"]["pdf_input"]["supported"], true);
    }

    // 1. OpenAI key calling /v1beta/models MUST NOT leak Gemini models
    let (st, v) = call("k_oai", ModelsEndpointRoute::ListGeminiV1Beta).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["models"].as_array().unwrap().len(), 0);

    // 2. OpenAI key with Pro Codex VM returns GPT + gpt-image-* models on /v1/models
    let (st, v) = call("k_oai", ModelsEndpointRoute::ListOpenAi { v1: true }).await;
    assert_eq!(st, StatusCode::OK);
    let ids: Vec<&str> = v["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(ids.iter().any(|id| id.starts_with("gpt-image-")));
    assert!(!ids.iter().any(|id| id.starts_with("claude-")));

    // 3. OpenAI key pinned exclusively to Free-plan Codex VM omits gpt-image-* models
    let (st, v) = call("k_oai_free", ModelsEndpointRoute::ListOpenAi { v1: true }).await;
    assert_eq!(st, StatusCode::OK);
    let free_ids: Vec<&str> = v["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(!free_ids.is_empty());
    assert!(!free_ids.iter().any(|id| id.starts_with("gpt-image-")));

    // 4. strict_pool key bound to OpenAI pool with stale group_type='gemini' returns OpenAI models
    let (st, v) = call(
        "k_strict_stale_gem",
        ModelsEndpointRoute::ListOpenAi { v1: true },
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let strict_ids: Vec<&str> = v["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(strict_ids.iter().any(|id| id.starts_with("gpt-")));
    assert!(!strict_ids.iter().any(|id| id.starts_with("gemini-")));
    assert!(!strict_ids.iter().any(|id| id.starts_with("claude-")));

    // 5. resource-tier group_type='all' pinned to Codex VM returns ONLY GPT models (no Claude/Gemini)
    let (st, v) = call("k_res_codex", ModelsEndpointRoute::ListOpenAi { v1: true }).await;
    assert_eq!(st, StatusCode::OK);
    let res_ids: Vec<&str> = v["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(res_ids.iter().any(|id| id.starts_with("gpt-")));
    assert!(!res_ids.iter().any(|id| id.starts_with("claude-")));
    assert!(!res_ids.iter().any(|id| id.starts_with("gemini-")));

    // 6. Gemini models come from what the key's own accounts were probed to offer, minus the ones
    // switched off by the policy. Without probe data the policy list stands in.
    let list = |key: &'static str, route: ModelsEndpointRoute| {
        let call = &call;
        async move {
            let (st, v) = call(key, route).await;
            assert_eq!(st, StatusCode::OK);
            let (rows, field) = match v["data"].as_array() {
                Some(rows) => (rows, "id"),
                None => (v["models"].as_array().unwrap(), "name"),
            };
            rows.iter()
                .map(|m| m[field].as_str().unwrap().replace("models/", ""))
                .collect::<std::collections::BTreeSet<_>>()
        }
    };
    let set = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect();
    let v1 = || ModelsEndpointRoute::ListOpenAi { v1: true };
    for key in ["k_gem", "k_gem_a"] {
        let fallback = list(key, v1()).await;
        assert!(fallback.contains("gemini-4-neon"), "{key}: {fallback:?}");
        assert!(
            fallback.contains("gemini-nano-banana-3"),
            "{key}: {fallback:?}"
        );
        assert!(
            fallback.contains("anti-claude-opus-5-5"),
            "{key}: {fallback:?}"
        );
        assert!(
            fallback.contains("gemini-pro-orchestrator"),
            "{key}: {fallback:?}"
        );
        assert!(!fallback.contains("gemini-4-argon"), "{key}: {fallback:?}");
        assert!(
            !fallback.contains("gemini-3.8-flash"),
            "{key}: {fallback:?}"
        );
        assert!(
            !fallback.contains("anti-claude-opus-4-6"),
            "{key}: {fallback:?}"
        );
        assert!(
            !fallback.contains("gemini-2.5-flash"),
            "{key}: {fallback:?}"
        );
    }
    stub_fleet
        .gemini_probed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    for route in [v1(), ModelsEndpointRoute::ListGeminiV1Beta] {
        assert_eq!(
            list("k_gem", route).await,
            set(&["anti-claude-opus-5-5", "gemini-3.1-pro"])
        );
        assert_eq!(list("k_gem_a", route).await, set(&["gemini-3.1-pro"]));
    }
}

#[tokio::test]
async fn pool_exhaustion_reply_is_pool_busy_without_node_details() {
    use scheduler_proto::{DecisionExplain, ExcludeReason, ExcludedEntry, ScheduleError};

    let response = schedule_error_to_response(ScheduleError::PoolExhausted {
        retry_after_sec: Some(86_400),
        explain: Box::new(DecisionExplain {
            excluded: vec![ExcludedEntry {
                pool_id: "__virtual_codex__".into(),
                node: "codex_vm:vm-7".into(),
                reason: ExcludeReason::QuotaExhausted,
                detail: "7d".to_owned(),
                transient_ban: None,
            }],
            ..Default::default()
        }),
    });
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()[axum::http::header::RETRY_AFTER], "60");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "pool_overloaded");
    assert_eq!(body["error"]["message"], "号池负载过高，稍后再试");
    let text = body.to_string();
    for leaked in ["vm-7", "__virtual_codex__", "details", "no eligible"] {
        assert!(!text.contains(leaked), "{leaked} leaked: {text}");
    }
}

#[tokio::test]
async fn daily_image_limit_reply_names_the_limit_and_the_reset() {
    use scheduler_proto::{DecisionExplain, ScheduleError};

    let response = schedule_error_to_response(ScheduleError::PoolExhausted {
        retry_after_sec: Some(76_800),
        explain: Box::new(DecisionExplain {
            daily_image_limit_exhausted: true,
            ..Default::default()
        }),
    });
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()[axum::http::header::RETRY_AFTER], "76800");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "daily_image_limit");
}

#[test]
fn codex_op_headers_drop_workspace_metadata_only_when_asked() {
    let turn = json!({"session_id": "s1", "workspaces": {"/srv/secret-repo": {
        "associated_remote_urls": {"origin": "https://example.invalid/secret-repo"},
        "latest_git_commit_hash": "c0ffee",
        "has_changes": true
    }}});
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_str(&turn.to_string()).unwrap(),
    );
    let sent = |strip, scope| {
        let out = build_sanitized_codex_op_headers(&headers, false, strip, "cvm1", scope);
        serde_json::from_str::<serde_json::Value>(&out["x-codex-turn-metadata"]).unwrap()
    };
    assert_eq!(sent(false, None), turn);
    assert_eq!(sent(true, None), json!({"session_id": "s1"}));

    // Key isolation rewrites the same header; both settings apply together.
    let routing = json!({"codex": {"session_isolation_by_key": true}});
    let scope = gateway_platform::codex_oauth::CodexKeyScope::from_routing(&routing, "key-a");
    assert_eq!(
        sent(true, scope),
        json!({"session_id": scope.unwrap().id("s1")})
    );
}
