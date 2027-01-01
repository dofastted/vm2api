use super::slot_runtime::CODEX_OAUTH_SESSION_TTL_MS;
use super::*;

mod policy;

pub(crate) use fixtures::*;

#[test]
fn egress_view_for_vm_normalizes_socks5_and_respects_local_and_unbound() {
    assert_eq!(
        egress_view_for_vm(&json!({ "proxy": { "url": "socks5://1.2.3.4:1080" } })),
        EgressView::Bound("socks5h://1.2.3.4:1080".to_owned())
    );
    assert_eq!(
        egress_view_for_vm(&json!({ "proxy": { "id": "px-local", "host": "local", "port": 0 } })),
        EgressView::Local(Ok(String::new()))
    );
    assert_eq!(egress_view_for_vm(&json!({})), EgressView::Unbound);
}

#[tokio::test]
async fn codex_import_pure_rt_exchanges_token_and_fails_without_polluting_existing_credentials() {
    let (dir, rt, _wake) = build_test_runtime(json!({
        "codex": { "quota": { "max_concurrency": 4, "max_rpm": 60, "max_sessions": 8 } }
    }))
    .await;
    let vm_id = "vm-rt-import";

    let unbound_vm = json!({
        "id": vm_id,
        "platform": "openai",
        "family": "codex",
        "codex_kernel": true,
        "status": "running",
    });
    seed_codex_vm(&rt, vm_id, unbound_vm.clone());
    let err_no_proxy = rt
        .codex_import_credential(
            &unbound_vm,
            &json!({ "mode": "refresh_token", "raw": "rt-only-unbound" }),
            "",
            "admin",
        )
        .await
        .unwrap_err();
    assert_eq!(err_no_proxy.status, 400);
    assert_eq!(err_no_proxy.code, "proxy_required");
    assert!(read_codex_accounts(&dir, vm_id).is_empty());

    let new_id_jwt = make_jwt(&json!({
        "email": "exchanged@example.com",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "acct-exchanged-1",
            "chatgpt_plan_type": "plus",
            "chatgpt_subscription_active_until": "2027-01-01T00:00:00Z"
        }
    }));
    let new_at_jwt = make_jwt(&json!({
        "exp": 1_900_000_000i64,
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "acct-exchanged-1"
        }
    }));
    let (token_url, server) = spawn_mock_oauth_server(vec![
        (
            200,
            json!({
                "access_token": new_at_jwt,
                "refresh_token": "rt-rotated-1",
                "id_token": new_id_jwt,
                "expires_in": 3600
            }),
        ),
        (
            401,
            json!({ "error": "invalid_grant", "error_description": "bad rt" }),
        ),
    ])
    .await;
    rt.set_token_url_override(token_url);

    let local_vm = json!({
        "id": vm_id,
        "platform": "openai",
        "family": "codex",
        "codex_kernel": true,
        "status": "running",
        "proxy": { "id": "px-local", "host": "local", "port": 0 },
    });
    seed_codex_vm(&rt, vm_id, local_vm.clone());

    let ok_res = rt
        .codex_import_credential(
            &local_vm,
            &json!({ "mode": "refresh_token", "raw": "rt-initial-1" }),
            "",
            "admin",
        )
        .await
        .expect("pure RT exchange succeeds");
    assert_eq!(ok_res["ok"], json!(true));
    let accounts = read_codex_accounts(&dir, vm_id);
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0]["access_token"], json!(new_at_jwt));
    assert_eq!(accounts[0]["refresh_token"], json!("rt-rotated-1"));
    assert_eq!(accounts[0]["id_token"], json!(new_id_jwt));
    assert_eq!(accounts[0]["email"], json!("exchanged@example.com"));
    assert_eq!(accounts[0]["chatgpt_account_id"], json!("acct-exchanged-1"));
    assert!(accounts[0]["expires_at"].as_i64().unwrap_or(0) > 0);

    let fail_res = rt
        .codex_import_credential(
            &local_vm,
            &json!({ "mode": "refresh_token", "text": "rt-broken-2" }),
            "",
            "admin",
        )
        .await
        .unwrap_err();
    assert_eq!(fail_res.status, 502);
    let accounts_after = read_codex_accounts(&dir, vm_id);
    assert_eq!(accounts_after[0]["access_token"], json!(new_at_jwt));
    assert_eq!(accounts_after[0]["refresh_token"], json!("rt-rotated-1"));
    assert_eq!(accounts_after[0]["email"], json!("exchanged@example.com"));

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn codex_import_expired_access_refreshes_without_reauthorization() {
    let (dir, mut rt, _) = build_test_runtime(json!({})).await;
    Arc::get_mut(&mut Arc::get_mut(&mut rt).unwrap().codex_supervisor)
        .unwrap()
        .use_per_slot_fixture();
    let id = "vm-auto-refresh-import";
    let vm = json!({
        "id": id, "platform": "openai", "status": "running",
        "proxy": { "id": "px-local" }
    });
    seed_codex_vm(&rt, id, vm.clone());
    let fresh = make_jwt(&json!({"exp": 4_102_444_800i64}));
    let (url, server) = spawn_mock_oauth_server(vec![(
        200,
        json!({
            "access_token": fresh, "refresh_token": "rt-rotated", "expires_in": 3600
        }),
    )])
    .await;
    rt.set_token_url_override(url);
    let result = rt
        .codex_import_credential(
            &vm,
            &json!({
                "mode": "json", "auth_json": {"tokens": {
                    "access_token": make_jwt(&json!({"exp": 1_000})),
                    "refresh_token": "rt-still-valid"
                }}
            }),
            "",
            "admin",
        )
        .await
        .unwrap();
    let accounts = read_codex_accounts(&dir, id);
    assert_eq!(
        accounts[0]["access_token"], fresh,
        "an expired imported access token must be refreshed using its valid RT"
    );
    assert_eq!(accounts[0]["refresh_token"], "rt-rotated");
    assert_eq!(result["refreshed"], true);
    let saved = to_serde(&JsValue::Object(rt.vm_store.read(id).unwrap().unwrap()));
    assert_eq!(saved["status"], "running");
    assert_eq!(saved["schedulable"], true);
    assert_eq!(saved["codex"]["_token_version"], 1);
    assert!(saved.get("refresh_error").is_none());
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

fn batch_slot(rt: &GatewaySlotCredRuntime, id: &str) -> Value {
    let vm = json!({
        "id": id,
        "name": id.to_uppercase(),
        "platform": "openai",
        "family": "codex",
        "codex_kernel": true,
        "status": "stopped",
        "proxy": { "id": "px-local", "host": "local", "port": 0 },
    });
    seed_codex_vm(rt, id, vm.clone());
    vm
}

fn batch_account(email: &str, account_id: &str, exp: i64, refresh: &str) -> Value {
    json!({ "tokens": {
        "access_token": make_jwt(&json!({
            "exp": exp,
            "email": email,
            "https://api.openai.com/auth": { "chatgpt_account_id": account_id }
        })),
        "refresh_token": refresh,
    }})
}

#[tokio::test]
async fn codex_batch_preview_lists_every_account_and_flags_bad_and_repeated_ones() {
    let (dir, rt, _wake) = build_test_runtime(json!({})).await;
    let held = batch_slot(&rt, "vm-held");
    let far = 1_900_000_000i64;
    rt.codex_import_credential(
        &held,
        &json!({ "mode": "json", "auth_json": batch_account("held@x.io", "acct-held", far, "rt-held") }),
        "",
        "admin",
    )
    .await
    .unwrap();

    let bundle = json!({ "accounts": [
        batch_account("a@x.io", "acct-a", far, "rt-a"),
        batch_account("HELD@x.io", "acct-held", far, "rt-other"),
        batch_account("teammate@x.io", "acct-held", far, "rt-mate"),
        { "platform": "gemini", "credentials": { "access_token": "ya29.x" } },
        { "tokens": { "refresh_token": "rt-held" } },
    ]});
    let documents = json!({ "documents": [
        { "provider": "claude", "document": { "access_token": "at-claude" } },
        { "provider": "codex", "document": batch_account("a@x.io", "acct-a", far, "rt-a2") },
        { "provider": "openai", "document": batch_account("old@x.io", "acct-old", 1_000, "") },
    ]});
    let out = rt
        .codex_batch_preview(&json!({ "files": [
            { "name": "bundle.json", "text": bundle.to_string() },
            { "name": "bad.json", "text": "{ rt-secret-in-a-bad-file" },
            { "name": "docs.json", "text": documents.to_string() },
        ]}))
        .await
        .unwrap();
    let rows: Vec<(u64, &str, &str)> = out["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["source"].as_u64().unwrap(),
                i["pointer"].as_str().unwrap(),
                i["code"].as_str().or(i["status"].as_str()).unwrap(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            (0, "/accounts/0", "ready"),
            (0, "/accounts/1", "exists"),
            (0, "/accounts/2", "ready"),
            (0, "/accounts/3", "not_codex_account"),
            (0, "/accounts/4", "exists"),
            (1, "", "invalid_json"),
            (2, "/documents/1/document", "duplicate"),
            (2, "/documents/2/document", "token_expired"),
        ]
    );
    assert_eq!(out["items"][1]["existing"]["id"], json!("vm-held"));
    let text = out.to_string();
    for secret in ["rt-", "eyJ", "ya29", "at-claude"] {
        assert!(!text.contains(secret), "preview leaks {secret}: {text}");
    }

    let many = json!(vec![batch_account("a@x.io", "acct-a", far, "rt-a"); 201]);
    let err = rt
        .codex_batch_preview(&json!({ "files": [{ "name": "m", "text": many.to_string() }] }))
        .await
        .unwrap_err();
    assert_eq!(err.code, "too_many_accounts");

    let mut chatgpt_acct = batch_account("cgpt@x.io", "acct-cgpt", far, "rt-cgpt");
    chatgpt_acct["provider"] = json!("chatgpt");
    let ndjson = format!(
        "{}\n{}",
        batch_account("nd1@x.io", "acct-nd1", far, "rt-nd1"),
        chatgpt_acct
    );
    let nd_out = rt
        .codex_batch_preview(&json!({ "files": [{ "name": "粘贴内容", "text": ndjson }] }))
        .await
        .unwrap();
    let nd_rows: Vec<(&str, &str, Option<&str>)> = nd_out["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["pointer"].as_str().unwrap(),
                i["status"].as_str().unwrap(),
                i["email"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        nd_rows,
        vec![
            ("/__ndjson/0", "ready", Some("nd1@x.io")),
            ("/__ndjson/1", "ready", Some("cgpt@x.io")),
        ]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn skip_existing_refuses_an_account_another_slot_holds_before_spending_its_token() {
    let (dir, rt, _wake) = build_test_runtime(json!({})).await;
    let far = 1_900_000_000i64;
    let first = batch_slot(&rt, "vm-first");
    let second = batch_slot(&rt, "vm-second");
    let doc = batch_account("same@x.io", "acct-same", far, "rt-same");
    let body = |auth: &Value| json!({ "mode": "json", "auth_json": auth, "skip_existing": true });
    rt.codex_import_credential(&first, &body(&doc), "", "admin")
        .await
        .unwrap();
    rt.codex_import_credential(&first, &body(&doc), "", "admin")
        .await
        .unwrap();

    let (url, server) = spawn_mock_oauth_server(vec![(
        200,
        json!({ "access_token": "at-spent", "refresh_token": "rt-spent" }),
    )])
    .await;
    rt.set_token_url_override(url);
    for auth in [doc.clone(), json!({ "refresh_token": "rt-same" })] {
        let err = rt
            .codex_import_credential(&second, &body(&auth), "", "admin")
            .await
            .unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (409, "account_exists"));
        assert_eq!(
            err.data,
            Some(json!({ "existing": { "id": "vm-first", "name": "VM-FIRST" } }))
        );
        assert!(!err.message.contains("rt-same"));
    }
    assert!(read_codex_accounts(&dir, "vm-second").is_empty());

    rt.codex_import_credential(
        &second,
        &json!({ "mode": "json", "auth_json": doc }),
        "",
        "admin",
    )
    .await
    .unwrap();
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn codex_login_proxy_change_invalidates_slot_and_draft_before_exchange() {
    let (dir, rt, _) = build_test_runtime(json!({})).await;
    let id = "vm-proxy";
    let mut vm = batch_slot(&rt, id);
    let link = rt
        .codex_generate_auth_url(id, "", &json!({}))
        .await
        .unwrap();
    let sid = link["session_id"].as_str().unwrap();
    let (url, server) = spawn_mock_oauth_server(vec![(502, json!({}))]).await;
    rt.set_token_url_override(url);
    vm["proxy"]["id"] = json!("px-other");
    rt.vm_store
        .write_exit(id, from_serde(&vm).as_object().unwrap())
        .unwrap();
    let err = rt
        .codex_exchange_auth_code(&vm, sid, "code", "", &json!({}), "admin")
        .await
        .unwrap_err();
    assert_eq!(
        (err.status, err.code.as_str()),
        (409, "session_proxy_mismatch")
    );
    assert!(!rt.pkce_sessions.lock().contains_key(sid));
    let draft = rt
        .codex_generate_auth_url("draft-test", "http://localhost:1234", &json!({}))
        .await
        .unwrap();
    let sid = draft["session_id"].as_str().unwrap();
    let err = rt
        .draft_exchange_codex("draft-test", sid, "code", "")
        .await
        .unwrap_err();
    assert_eq!(
        (err.status, err.code.as_str()),
        (409, "session_proxy_mismatch")
    );
    assert!(!rt.pkce_sessions.lock().contains_key(sid));
    server.abort();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn codex_batch_oauth_callbacks_match_their_own_slot_by_state() {
    let (dir, rt, _wake) = build_test_runtime(json!({})).await;
    let mut links = Vec::new();
    for id in ["vm-a", "vm-b", "vm-c", "vm-d"] {
        let vm = batch_slot(&rt, id);
        let before = CpRoutesState::now_ms();
        let link = rt
            .codex_generate_auth_url(id, "", &json!({ "batch": true }))
            .await
            .unwrap();
        assert!(link["expires_at"].as_i64().unwrap() - before > CODEX_OAUTH_SESSION_TTL_MS);
        let state = link["state"].as_str().unwrap().to_owned();
        assert!(link["auth_url"].as_str().unwrap().contains(&state));
        links.push((
            vm,
            link["session_id"].as_str().unwrap().to_owned(),
            format!("http://localhost:1455/auth/callback?code=code-{id}&state={state}"),
        ));
    }
    let grant = |who: &str| {
        let mut tokens = batch_account(
            &format!("{who}@x.io"),
            &format!("acct-{who}"),
            1_900_000_000,
            &format!("rt-{who}"),
        )["tokens"]
            .take();
        tokens["expires_in"] = json!(3600);
        (200, tokens)
    };
    let (url, server) =
        spawn_mock_oauth_server(vec![grant("c"), grant("a"), grant("b"), grant("a")]).await;
    rt.set_token_url_override(url);

    let crossed = rt
        .codex_exchange_auth_code(
            &links[0].0,
            &links[0].1,
            &links[1].2,
            "",
            &json!({}),
            "admin",
        )
        .await
        .unwrap_err();
    assert_eq!(crossed.code, "state_mismatch");

    for i in [2, 0, 1] {
        let (vm, session, callback) = &links[i];
        rt.codex_exchange_auth_code(
            vm,
            session,
            callback,
            "",
            &json!({ "skip_existing": true }),
            "admin",
        )
        .await
        .unwrap();
    }
    for who in ["a", "b", "c"] {
        let stored = read_codex_accounts(&dir, &format!("vm-{who}"));
        assert_eq!(stored[0]["email"], json!(format!("{who}@x.io")));
    }

    let (vm, session, callback) = &links[3];
    let repeated = rt
        .codex_exchange_auth_code(
            vm,
            session,
            callback,
            "",
            &json!({ "skip_existing": true }),
            "admin",
        )
        .await
        .unwrap_err();
    assert_eq!(repeated.code, "account_exists");
    assert_eq!(repeated.data.unwrap()["existing"]["id"], json!("vm-a"));
    assert!(read_codex_accounts(&dir, "vm-d").is_empty());
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn commit_codex_tokens_account_switch_clears_stale_identity_and_derives_policy() {
    let (dir, rt, _wake) = build_test_runtime(json!({
        "codex": { "quota": { "max_concurrency": 5, "max_rpm": 120, "max_sessions": 12 } }
    }))
    .await;
    let vm_id = "vm-switch-clean";

    write_codex_accounts(
        &dir,
        vm_id,
        &[json!({
            "id": "old@example.com",
            "email": "old@example.com",
            "chatgpt_account_id": "acct-old",
            "account_id": "acct-old",
            "id_token": "old-id-token",
            "access_token": "old-at",
            "refresh_token": "old-rt",
            "expires_at": 1_700_000_000_000i64,
            "chatgpt_plan_type": "pro",
            "plan_type": "pro",
            "chatgpt_subscription_active_until": "2026-12-31T00:00:00Z",
            "workspace_id": "ws-old",
            "organization_id": "org-old"
        })],
    )
    .unwrap();
    let old_vm = json!({
        "id": vm_id,
        "platform": "openai",
        "family": "codex",
        "codex_kernel": true,
        "status": "paused",
        "schedulable": false,
        "email": "old@example.com",
        "refresh_error": "oauth_revoked",
        "workspace_id": "ws-old",
        "organization_id": "org-old",
        "unschedulable": { "reason": "oauth_revoked", "at": "2026-01-01T00:00:00Z" },
        "codex": {
            "has_access": true,
            "has_refresh": true,
            "email": "old@example.com",
            "chatgpt_account_id": "acct-old",
            "account_id": "acct-old",
            "id_token": "old-id-token",
            "expires_at": 1_700_000_000_000i64,
            "chatgpt_plan_type": "pro",
            "plan_type": "pro",
            "chatgpt_subscription_active_until": "2026-12-31T00:00:00Z",
            "workspace_id": "ws-old",
            "organization_id": "org-old",
            "refresh_error": "oauth_revoked",
            "refresh_error_at": "2026-01-01T00:00:00Z",
            "extra": { "used": 99 },
            "usage": { "quota": { "utilization_5h": 0.99 } }
        },
        "policy": {
            "maxConcurrency": 9,
            "concurrencyOverride": true,
            "maxRpm": 10,
            "rpmOverride": false
        }
    });
    seed_codex_vm(&rt, vm_id, old_vm.clone());

    let new_at = make_jwt(&json!({
        "https://api.openai.com/auth": { "chatgpt_account_id": "acct-new" }
    }));
    rt.codex_import_credential(
        &old_vm,
        &json!({ "mode": "access_token", "raw": new_at }),
        "",
        "admin",
    )
    .await
    .expect("switch account import");

    let accounts = read_codex_accounts(&dir, vm_id);
    assert_eq!(accounts.len(), 1);
    let acct = accounts[0].as_object().unwrap();
    assert_eq!(acct.get("access_token"), Some(&json!(new_at)));
    assert_eq!(acct.get("chatgpt_account_id"), Some(&json!("acct-new")));
    assert_eq!(acct.get("id"), Some(&json!("acct-new")));
    for forbidden in [
        "email",
        "account_id",
        "id_token",
        "refresh_token",
        "expires_at",
        "chatgpt_plan_type",
        "plan_type",
        "chatgpt_subscription_active_until",
        "workspace_id",
        "organization_id",
    ] {
        assert!(
            !acct.contains_key(forbidden),
            "stale field `{forbidden}` leaked into codex-credentials.json: {acct:?}"
        );
    }

    let saved_obj = rt.vm_store.read(vm_id).unwrap().unwrap();
    let saved = to_serde(&JsValue::Object(saved_obj));
    assert_eq!(saved["schedulable"], json!(true));
    assert_eq!(saved["status"], json!("running"));
    assert!(saved.get("email").is_none());
    assert!(saved.get("refresh_error").is_none());
    assert!(saved.get("unschedulable").is_none());
    assert!(saved.get("workspace_id").is_none());
    assert!(saved.get("organization_id").is_none());
    let codex = saved["codex"].as_object().unwrap();
    assert_eq!(codex.get("email"), Some(&Value::Null));
    assert_eq!(codex.get("chatgpt_account_id"), Some(&json!("acct-new")));
    assert_eq!(codex.get("expires_at"), Some(&Value::Null));
    assert_eq!(codex.get("has_access"), Some(&json!(true)));
    assert_eq!(codex.get("has_refresh"), Some(&json!(false)));
    for stale in [
        "account_id",
        "id_token",
        "chatgpt_plan_type",
        "plan_type",
        "chatgpt_subscription_active_until",
        "workspace_id",
        "organization_id",
        "refresh_error",
        "refresh_error_at",
        "extra",
        "usage",
    ] {
        assert!(
            !codex.contains_key(stale),
            "stale field `codex.{stale}` leaked into vm.json: {codex:?}"
        );
    }
    assert_eq!(saved["policy"]["maxConcurrency"], json!(9));
    assert_eq!(saved["policy"]["concurrencyOverride"], json!(true));
    assert_eq!(saved["policy"]["maxRpm"], json!(120));
    assert_eq!(saved["policy"]["rpmOverride"], json!(false));
    assert_eq!(saved["policy"]["maxSessions"], json!(12));
    assert_eq!(saved["policy"]["sessionsOverride"], json!(false));

    let _ = std::fs::remove_dir_all(&dir);
}

mod fixtures {
    use super::*;

    struct NoopRoutingHooks;

    impl vm2_panel::routing::RoutingHooks for NoopRoutingHooks {}

    pub(in super::super) fn make_jwt(claims: &Value) -> String {
        let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
        format!("{hdr}.{body}.sig")
    }

    pub(in super::super) async fn build_test_runtime(
        routing_doc: Value,
    ) -> (PathBuf, Arc<GatewaySlotCredRuntime>, Arc<Notify>) {
        let (dir, mut rt, wake) = build_runtime_with_database(
            routing_doc,
            "postgres://127.0.0.1:1/nonexistent".to_owned(),
        )
        .await;
        Arc::get_mut(&mut rt).unwrap().grant_store = None;
        (dir, rt, wake)
    }

    async fn build_runtime_with_database(
        routing_doc: Value,
        url: String,
    ) -> (PathBuf, Arc<GatewaySlotCredRuntime>, Arc<Notify>) {
        let dir = std::env::temp_dir().join(format!("vm2api-codex-cred-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("vms")).unwrap();
        let vm_store = Arc::new(VmStore::new(
            dir.to_string_lossy().to_string(),
            Arc::new(vm2_slot::util::SystemClock),
        ));
        let routing = Arc::new(RoutingRuntime::new(
            dir.join("routing.json"),
            routing_doc,
            Arc::new(NoopRoutingHooks),
        ));
        let engine = Arc::new(SchedulerEngine::new(
            scheduler_core::EngineOptions::default(),
        ));
        let codex_supervisor = Arc::new(CodexKernelSupervisor::new(dir.clone()));
        let store_cfg = gateway_store::StoreConfig {
            project_root: dir.clone(),
            data_dir: dir.clone(),
            db_driver: gateway_store::DbBackend::Postgres,
            database_url: Some(url),
            redis_url: None,
            pg_pool_max: 1,
            routing_file: dir.join("routing.json"),
            ..gateway_store::StoreConfig::default()
        };
        let gateway_store = Arc::new(
            gateway_store::GatewayStore::open(&store_cfg)
                .await
                .expect("lazy gateway store"),
        );
        let resync_wake = Arc::new(Notify::new());
        let supplier_tags = Arc::new(SupplierTagStore::new(
            None,
            None,
            Arc::new(CpRoutesState::now_ms),
        ));
        let rt = Arc::new(GatewaySlotCredRuntime::new(
            dir.clone(),
            vm_store,
            routing,
            engine,
            codex_supervisor,
            gateway_store,
            Some(Arc::clone(&resync_wake)),
            supplier_tags,
        ));
        (dir, rt, resync_wake)
    }

    pub(crate) fn seed_codex_vm(rt: &GatewaySlotCredRuntime, vm_id: &str, vm_json: Value) {
        let JsValue::Object(obj) = from_serde(&vm_json) else {
            panic!("vm_json must be object");
        };
        rt.vm_store.write(vm_id, &obj).expect("write vm.json");
    }

    pub(in super::super) async fn spawn_mock_oauth_server(
        responses: Vec<(u16, Value)>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use axum::Router;
        use axum::routing::post;
        use std::collections::VecDeque;

        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        let q = Arc::clone(&queue);
        let app = Router::new().route(
            "/oauth/token",
            post(move || {
                let q = Arc::clone(&q);
                async move {
                    let (status, body) = q
                        .lock()
                        .pop_front()
                        .unwrap_or((500, json!({ "error": "queue_exhausted" })));
                    (
                        axum::http::StatusCode::from_u16(status)
                            .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR),
                        axum::Json(body),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock oauth");
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/oauth/token"), handle)
    }

    #[tokio::test]
    async fn extra4680_grant_switch() {
        let (dir, rt) = grant_fixture().await;
        grant_switch_schedule(&rt, 1, "extra4680").await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    pub(crate) async fn late_grant(id: &str, owner: Option<&str>, success: bool) -> Value {
        let (dir, runtime) = late_grant_fixture().await;
        let vm = late_grant_on(&dir, &runtime, id, owner, success).await;
        std::fs::remove_dir_all(dir).unwrap();
        vm
    }

    pub(crate) async fn late_grant_fixture() -> (PathBuf, Arc<GatewaySlotCredRuntime>) {
        let (dir, mut runtime) = grant_fixture().await;
        let rt = Arc::get_mut(&mut runtime).unwrap();
        Arc::get_mut(&mut rt.codex_supervisor)
            .unwrap()
            .use_per_slot_fixture();
        (dir, runtime)
    }

    pub(crate) async fn replace_identity(
        rt: &GatewaySlotCredRuntime,
        id: &str,
        account: Option<&str>,
    ) -> Result<(), u16> {
        let tokens = ParsedCodexTokens {
            account_id: account.map(str::to_owned),
            ..Default::default()
        };
        rt.commit_codex_tokens(id, &tokens, "fake-recreate", TokenCommit::Replace)
            .await
            .map(|_| ())
            .map_err(|e| e.status)
    }

    #[tokio::test]
    #[ignore = "isolated PG18"]
    async fn review4729_rejected_replacement_is_conflict() {
        let store = crate::wiring::quota_pg_tests::isolated_store().await;
        let (root, rt) = late_grant_fixture().await;
        let id = "fake-rejected-replacement";
        let grant = |v| {
            refresh_grant(
                &json!({"id":id,"codex":{"_token_version":v,"chatgpt_account_id":"fake-a"}}),
            )
        };
        let accepted = store
            .codex_slot_runtime()
            .replace_grant(id, &grant(2))
            .await
            .unwrap();
        assert!(*accepted.value());
        let err = rt
            .sync_codex_slot_runtime_after_commit(id, true, "2027-01-15T08:00:00Z", &grant(1))
            .await
            .unwrap_err();
        assert_eq!(err.status, 409);
        std::fs::remove_dir_all(root).unwrap();
    }

    pub(crate) async fn refresh_identity(
        rt: &GatewaySlotCredRuntime,
        id: &str,
        vm: &Value,
        account: &str,
    ) -> Result<Value, u16> {
        seed_codex_vm(rt, id, vm.clone());
        let tokens = ParsedCodexTokens {
            account_id: Some(account.to_owned()),
            ..Default::default()
        };
        rt.commit_codex_tokens(
            id,
            &tokens,
            "fake-refresh",
            TokenCommit::Refresh(&refresh_grant(vm)),
        )
        .await
        .map_err(|e| e.status)?;
        Ok(to_serde(&JsValue::Object(
            rt.vm_store.read(id).unwrap().unwrap(),
        )))
    }

    pub(crate) async fn late_grant_on(
        dir: &std::path::Path,
        rt: &GatewaySlotCredRuntime,
        id: &str,
        owner: Option<&str>,
        success: bool,
    ) -> Value {
        let initial = if success { Some("fake-a") } else { owner };
        let vm = json!({"id":id,"platform":"openai","status":"running","schedulable":true,
            "codex":{"_token_version":1,"chatgpt_account_id":initial}});
        seed_codex_vm(rt, id, vm.clone());
        let request = refresh_grant(&vm);
        let tokens = |account: Option<&str>| ParsedCodexTokens {
            account_id: account.map(str::to_owned),
            ..Default::default()
        };
        if !success {
            rt.commit_codex_tokens(
                id,
                &tokens(Some("fake-a")),
                "codex-import",
                TokenCommit::Replace,
            )
            .await
            .unwrap();
        }
        rt.commit_codex_tokens(id, &tokens(owner), "codex-edit", TokenCommit::Replace)
            .await
            .unwrap();
        let store = Vm2Store::from_gateway(&rt.gateway_store);
        let pg = std::env::var_os("QUOTA_TEST_DATABASE_URL").is_some();
        let before = read_codex_accounts(dir, id);
        if success {
            if pg {
                let _ = store
                    .codex_slot_runtime()
                    .set_refresh_error(
                        id,
                        "oauth_revoked",
                        "2026-01-01T00:00:00.000Z",
                        &refresh_grant(
                            &json!({"codex":{"_token_version":2,"chatgpt_account_id":owner}}),
                        ),
                    )
                    .await
                    .unwrap()
                    .into_parts();
            }
            let _ = rt
                .commit_codex_tokens(
                    id,
                    &tokens(initial),
                    "codex-refresh",
                    TokenCommit::Refresh(&request),
                )
                .await;
            let opaque = ParsedCodexTokens {
                access_token: "fake-late-opaque-token".into(),
                ..Default::default()
            };
            let stale = rt
                .commit_codex_tokens(id, &opaque, "codex-refresh", TokenCommit::Refresh(&request))
                .await;
            assert!(matches!(stale,Err(e) if e.status==409));
        } else {
            rt.handle_shared_refresh_error(id, request, "reauth_required", 401, "fake revoked")
                .await;
        }
        let mut after = to_serde(&JsValue::Object(rt.vm_store.read(id).unwrap().unwrap()));
        let unchanged = before == read_codex_accounts(dir, id);
        let error = if pg {
            store
                .codex_slot_runtime()
                .get(id)
                .await
                .unwrap()
                .and_then(|row| row.refresh_error)
        } else {
            None
        };
        assert_eq!(after["codex"]["chatgpt_account_id"], json!(owner));
        assert_eq!(
            after["codex"]["_token_version"].as_f64(),
            Some(if success { 2.0 } else { 3.0 })
        );
        assert_eq!(after["status"], "running");
        assert_eq!(after["schedulable"], true);
        assert!(unchanged);
        if pg {
            assert_eq!(error.as_deref(), success.then_some("oauth_revoked"));
        }
        after["id"] = json!("vm-test");
        after
    }

    pub(crate) async fn grant_fixture() -> (PathBuf, Arc<GatewaySlotCredRuntime>) {
        let pg = std::env::var("QUOTA_TEST_DATABASE_URL").ok();
        let (dir, rt, _) = match pg {
            Some(url) => build_runtime_with_database(json!({}), url).await,
            None => build_test_runtime(json!({})).await,
        };
        (dir, rt)
    }

    pub(crate) async fn grant_switch_schedule(
        rt: &GatewaySlotCredRuntime,
        seed: u64,
        context: &str,
    ) {
        let id = &format!("fake-grant-switch-{seed}");
        let vm = |account| {
            json!({"id":id,"platform":"openai","status":"running",
            "schedulable":true,"codex":{"chatgpt_account_id":account}})
        };
        let (a, b) = if seed % 2 == 1 {
            ("fake-a", "fake-b")
        } else {
            ("fake-b", "fake-a")
        };
        seed_codex_vm(rt, id, vm(a));
        let request = rt.vm_store.read(id).unwrap().unwrap();
        let account = record_grant(&request);
        assert!(!account.account_key.is_empty());
        seed_codex_vm(rt, id, vm(b));
        let err = rt
            .handle_shared_refresh_error(id, account, "reauth_required", 401, "fake grant revoked")
            .await;
        assert_eq!(err.code, "oauth_revoked");
        let after = to_serde(&JsValue::Object(rt.vm_store.read(id).unwrap().unwrap()));
        assert_eq!(after["status"], "running", "{context} grant switch");
        assert_eq!(after["schedulable"], true);
        assert!(after.get("refresh_error").is_none());
        assert!(after.get("unschedulable").is_none());
        if std::env::var_os("QUOTA_TEST_DATABASE_URL").is_some() {
            let store = Vm2Store::from_gateway(&rt.gateway_store);
            assert!(store.codex_slot_runtime().get(id).await.unwrap().is_none());
        }
    }

    pub(in super::super) struct EmptyFleet;
    impl gateway_store::FleetSnapshotStore for EmptyFleet {
        fn routing(&self) -> Arc<gateway_store::RoutingSnapshot> {
            Arc::new(gateway_store::RoutingSnapshot::default())
        }
        fn get_vm(&self, _vm_id: &str) -> Option<Arc<gateway_store::VmRuntimeRecord>> {
            None
        }
        fn list_vms(&self) -> Vec<Arc<gateway_store::VmRuntimeRecord>> {
            Vec::new()
        }
        fn get_api_endpoint(&self, _id: &str) -> Option<Arc<gateway_store::ApiEndpointRecord>> {
            None
        }
        fn list_api_endpoints(&self) -> Vec<Arc<gateway_store::ApiEndpointRecord>> {
            Vec::new()
        }
        fn read_token_cached(
            &self,
            _path: &std::path::Path,
        ) -> Result<Arc<str>, gateway_store::StoreError> {
            Err(gateway_store::StoreError::NotFound("none".into()))
        }
    }

    pub(crate) async fn siwc_runtime(
        jwks: String,
        token: String,
    ) -> (PathBuf, GatewaySlotCredRuntime) {
        let (dir, base, _wake) = build_test_runtime(json!({})).await;
        let mut rt = GatewaySlotCredRuntime::new(
            base.project_root.clone(),
            Arc::clone(&base.vm_store),
            Arc::clone(&base.routing),
            Arc::clone(&base.engine),
            Arc::clone(&base.codex_supervisor),
            Arc::clone(&base.gateway_store),
            base.resync_wake.clone(),
            Arc::clone(&base.supplier_tags),
        )
        .with_codex_per_slot_refresher(Arc::new(
            crate::wiring::CodexPerSlotRefresher::new(dir.clone(), Arc::new(EmptyFleet), None),
        ));
        rt.siwc_endpoints = codex_siwc::Endpoints { jwks, token };
        (dir, rt)
    }
}
