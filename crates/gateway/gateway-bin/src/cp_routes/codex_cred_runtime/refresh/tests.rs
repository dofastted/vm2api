use super::super::tests::{
    EmptyFleet, build_test_runtime, make_jwt, seed_codex_vm, spawn_mock_oauth_server,
};
use super::*;

#[tokio::test]
async fn codex_refresh_shared_reauth_required_marks_dead_and_transient_does_not() {
    let (dir, rt, wake) = build_test_runtime(json!({})).await;
    let vm_id = "vm-shared-revoked";
    let vm = json!({
        "id": vm_id,
        "platform": "openai",
        "family": "codex",
        "codex_kernel": true,
        "status": "running",
        "schedulable": true,
        "codex": { "has_access": true, "has_refresh": true }
    });
    seed_codex_vm(&rt, vm_id, vm.clone());

    let transient_err = rt
        .handle_shared_refresh_error(
            vm_id,
            refresh_grant(&vm),
            "codex_kernel_unavailable",
            503,
            "shared kernel restarting",
        )
        .await;
    assert_eq!(transient_err.status, 503);
    assert_eq!(transient_err.code, "codex_kernel_unavailable");
    let after_transient = to_serde(&JsValue::Object(rt.vm_store.read(vm_id).unwrap().unwrap()));
    assert_eq!(after_transient["schedulable"], json!(true));
    assert_eq!(after_transient["status"], json!("running"));
    assert!(after_transient.get("unschedulable").is_none());
    assert!(after_transient.get("refresh_error").is_none());

    // 2. Shared kernel `reauth_required` maps to `oauth_revoked` and marks slot dead/paused.
    let notified = wake.notified();
    let revoked_err = rt
        .handle_shared_refresh_error(
            vm_id,
            refresh_grant(&vm),
            "reauth_required",
            401,
            "refresh token revoked by upstream",
        )
        .await;
    assert_eq!(revoked_err.status, 502);
    assert_eq!(revoked_err.code, "oauth_revoked");
    tokio::time::timeout(Duration::from_secs(1), notified)
        .await
        .expect("resync_wake should fire on revocation");

    let after_revoked = to_serde(&JsValue::Object(rt.vm_store.read(vm_id).unwrap().unwrap()));
    assert_eq!(after_revoked["refresh_error"], json!("oauth_revoked"));
    assert_eq!(
        after_revoked["codex"]["refresh_error"],
        json!("oauth_revoked")
    );
    assert!(after_revoked["codex"]["refresh_error_at"].is_string());
    assert_eq!(after_revoked["schedulable"], json!(false));
    assert_eq!(after_revoked["status"], json!("paused"));
    assert_eq!(
        after_revoked["unschedulable"]["reason"],
        json!("oauth_revoked")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn node_local_refresh_uses_the_slots_ssh_channel() {
    use vm2_cluster::error::SshError;
    use vm2_cluster::manager::{ClusterManager, ManagerConfig, NoHooks};
    use vm2_cluster::ssh::session::{BoxFut, BoxIo, ExecChannel, SshSession};
    use vm2_cluster::ssh::sftp::Sftp;

    struct Node(std::net::SocketAddr);
    impl SshSession for Node {
        fn conn_id(&self) -> u64 {
            1
        }
        fn exec(&self, _: &str) -> BoxFut<'_, Result<ExecChannel, SshError>> {
            unreachable!()
        }
        fn streamlocal(&self, _: &str) -> BoxFut<'_, Result<BoxIo, SshError>> {
            unreachable!()
        }
        fn sftp(&self) -> BoxFut<'_, Result<Arc<dyn Sftp>, SshError>> {
            unreachable!()
        }
        fn is_closed(&self) -> bool {
            false
        }
        fn closed(&self) -> BoxFut<'_, ()> {
            Box::pin(std::future::pending())
        }
        fn close(&self) {}
        fn direct_tcpip(&self, host: &str, port: u16) -> BoxFut<'_, Result<BoxIo, SshError>> {
            if host == "127.0.0.1" {
                return Box::pin(async { Err(SshError::new("channel refused")) });
            }
            assert_eq!((host, port), ("oauth.invalid", 80));
            Box::pin(async move {
                Ok(Box::new(tokio::net::TcpStream::connect(self.0).await.unwrap()) as BoxIo)
            })
        }
    }

    let (dir, rt, _) = build_test_runtime(json!({})).await;
    let (url, server) = spawn_mock_oauth_server(vec![(
        200,
        json!({
            "access_token": make_jwt(&json!({"exp": 4_102_444_800i64})), "expires_in": 3600
        }),
    )])
    .await;
    let addr = url::Url::parse(&url)
        .unwrap()
        .socket_addrs(|| None)
        .unwrap()[0];
    let cluster = ClusterManager::new(
        vm2_cluster::repo::MemoryRepo::new(),
        ManagerConfig {
            socket_dir: dir.clone(),
            public_ip: String::new(),
        },
        Arc::new(NoHooks),
    );
    cluster.install_test_link("east", Arc::new(Node(addr)), Arc::default());
    let _egress = crate::cp_wire::refresh_record::NodeEgress::start(&cluster, None)
        .await
        .unwrap();
    let id = "vm-node-ssh";
    let vm = json!({
        "id": id, "node_id": "east", "proxy": {"id": "px-local-east"},
        "codex": {"refresh_token": Uuid::new_v4().to_string()}
    });
    seed_codex_vm(&rt, id, vm.clone());
    let slot = crate::cp_wire::refresh_record::refresh_slot_ref(&dir, id, &vm, || false);
    let egress = vm2_oauth::worker::resolve_panel_oauth_egress(&slot.egress).unwrap();
    assert_eq!(egress.egress_mode, "socks");
    assert!(egress.proxy_required);
    assert!(rt.require_slot_proxy(&vm, &json!({})).unwrap() == egress.proxy_url);
    assert!(rt.egress_view(&vm) == slot.egress);
    let spec = rt
        .codex_supervisor
        .build_shared_account_spec(&vm, &json!({}))
        .unwrap();
    assert_eq!(spec["proxy_required"], true);
    assert!(spec["proxy_url"] == egress.proxy_url);

    rt.set_token_url_override(url);
    let error = rt.refresh_per_slot(id, &vm).await.unwrap_err();
    assert_eq!(error.code, "node_egress_unavailable");
    rt.set_token_url_override("http://oauth.invalid/oauth/token");
    let result = rt.refresh_per_slot(id, &vm).await.unwrap();
    assert_eq!(result["refreshed"], true);
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn node_local_refresh_never_falls_back_to_the_controller() {
    let (dir, rt, _) = build_test_runtime(json!({})).await;
    let (token_url, server) = spawn_mock_oauth_server(vec![(401, json!({}))]).await;
    rt.set_token_url_override(token_url);
    let id = "vm-node-refresh";
    let mut vm = json!({
        "id": id, "node_id": "offline", "proxy": {"id": "px-local-offline"},
        "codex": {"refresh_token": Uuid::new_v4().to_string()}
    });
    seed_codex_vm(&rt, id, vm.clone());
    let error = rt.refresh_per_slot(id, &vm).await.unwrap_err();
    assert_eq!(error.code, "node_egress_unavailable");
    let slot = crate::cp_wire::refresh_record::refresh_slot_ref(&dir, id, &vm, || false);
    assert!(vm2_oauth::worker::resolve_panel_oauth_egress(&slot.egress).is_err());
    assert!(matches!(rt.egress_view(&vm), EgressView::Local(Err(_))));
    let error = rt
        .codex_supervisor
        .refresh_shared_account(&vm, &json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.status, 503);
    assert_eq!(error.code, "node_egress_unavailable");

    let token = make_jwt(&json!({"exp": 4_102_444_800i64}));
    let error = rt
        .codex_import_credential(
            &vm,
            &json!({"mode":"json", "auth_json":{"tokens":{"access_token":token}}}),
            "",
            "admin",
        )
        .await
        .unwrap_err();
    assert_eq!(error.status, 503);
    assert_eq!(error.code, "node_egress_unavailable");
    assert!(!rt.codex_supervisor.per_slot_paths(id).cred_path.exists());

    vm["node_id"] = Value::Null;
    vm["proxy"]["id"] = json!("px-local");
    seed_codex_vm(&rt, id, vm.clone());
    assert_eq!(
        rt.refresh_per_slot(id, &vm).await.unwrap_err().code,
        "refresh_rejected"
    );
    assert_eq!(rt.egress_view(&vm), EgressView::Local(Ok(String::new())));
    vm["node_id"] = json!("offline");
    vm["proxy"] = json!({"url":"socks5://127.0.0.1:1080"});
    assert_eq!(
        rt.egress_view(&vm),
        EgressView::Bound("socks5h://127.0.0.1:1080".into())
    );
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn codex_refresh_per_slot_revocation_marks_dead_and_transient_keeps_alive() {
    let (dir, rt, wake) = build_test_runtime(json!({})).await;
    let (token_url, server) = spawn_mock_oauth_server(vec![
        (500, json!({ "error": "server_error" })),
        (401, json!({ "error": "unauthorized", "error_description": "temporary" })),
        (401, json!({ "error": "token_revoked", "error_description": "Token has been revoked" })),
        (401, json!({ "error": "invalid_grant", "error_description": "grant invalid" })),
        (403, json!({ "error": { "code": "refresh_token_reused", "message": "Refresh token already used" } })),
    ])
    .await;
    rt.set_token_url_override(token_url);

    let make_slot = |vm_id: &str| {
        write_codex_accounts(
            &dir,
            vm_id,
            &[json!({
                "access_token": "at-live",
                "refresh_token": "rt-live",
                "email": "live@example.com"
            })],
        )
        .unwrap();
        let vm = json!({
            "id": vm_id,
            "platform": "openai",
            "family": "codex",
            "codex_kernel": true,
            "status": "running",
            "schedulable": true,
            "proxy": { "id": "px-local", "host": "local", "port": 0 },
            "codex": { "has_access": true, "has_refresh": true, "email": "live@example.com" }
        });
        seed_codex_vm(&rt, vm_id, vm.clone());
        vm
    };

    let vm_500 = make_slot("vm-ps-500");
    let e500 = rt.refresh_per_slot("vm-ps-500", &vm_500).await.unwrap_err();
    assert_eq!(e500.code, "refresh_failed");
    let rec_500 = to_serde(&JsValue::Object(
        rt.vm_store.read("vm-ps-500").unwrap().unwrap(),
    ));
    assert_eq!(rec_500["schedulable"], json!(true));
    assert_eq!(rec_500["status"], json!("running"));
    assert!(rec_500.get("unschedulable").is_none());
    assert!(rec_500.get("refresh_error").is_none());

    // 2. Ambiguous 401 without revocation wording -> refresh_rejected, does NOT mark dead.
    let vm_401 = make_slot("vm-ps-ambiguous");
    let e401 = rt
        .refresh_per_slot("vm-ps-ambiguous", &vm_401)
        .await
        .unwrap_err();
    assert_eq!(e401.code, "refresh_rejected");
    let rec_401 = to_serde(&JsValue::Object(
        rt.vm_store.read("vm-ps-ambiguous").unwrap().unwrap(),
    ));
    assert_eq!(rec_401["schedulable"], json!(true));
    assert_eq!(rec_401["status"], json!("running"));
    assert!(rec_401.get("unschedulable").is_none());

    for vm_id in ["vm-ps-revoked", "vm-ps-invalid-grant", "vm-ps-reused"] {
        let vm = make_slot(vm_id);
        let notified = wake.notified();
        let err = rt.refresh_per_slot(vm_id, &vm).await.unwrap_err();
        assert_eq!(err.status, 502, "{vm_id}");
        assert_eq!(err.code, "oauth_revoked", "{vm_id}");
        tokio::time::timeout(Duration::from_secs(1), notified)
            .await
            .expect("resync_wake should fire");
        let rec = to_serde(&JsValue::Object(rt.vm_store.read(vm_id).unwrap().unwrap()));
        assert_eq!(rec["refresh_error"], json!("oauth_revoked"), "{vm_id}");
        assert_eq!(
            rec["codex"]["refresh_error"],
            json!("oauth_revoked"),
            "{vm_id}"
        );
        assert_eq!(rec["schedulable"], json!(false), "{vm_id}");
        assert_eq!(rec["status"], json!("paused"), "{vm_id}");
        assert_eq!(
            rec["unschedulable"]["reason"],
            json!("oauth_revoked"),
            "{vm_id}"
        );
    }

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn manual_per_slot_refresh_serializes_with_dataplane_refresher_on_shared_lock() {
    use axum::{Router, routing::post};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (dir, base_rt, _wake) = build_test_runtime(json!({})).await;

    let spent = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));
    let seq = Arc::new(AtomicUsize::new(1));
    let spent_srv = Arc::clone(&spent);
    let seq_srv = Arc::clone(&seq);
    let app = Router::new().route(
        "/oauth/token",
        post(move |body: String| {
            let spent = Arc::clone(&spent_srv);
            let seq = Arc::clone(&seq_srv);
            async move {
                let rt = body
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("refresh_token="))
                    .unwrap_or("")
                    .to_owned();
                let already_spent = !spent.lock().insert(rt);
                tokio::time::sleep(Duration::from_millis(50)).await;
                if already_spent {
                    return (
                        axum::http::StatusCode::UNAUTHORIZED,
                        axum::Json(json!({
                            "error": "invalid_grant",
                            "error_description": "refresh_token_reused",
                        })),
                    );
                }
                let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
                let access = make_jwt(&json!({
                    "https://api.openai.com/auth": {
                        "chatgpt_account_id": "acct-manual-race",
                        "chatgpt_plan_type": "pro"
                    },
                    "https://api.openai.com/profile": {
                        "email": "race@example.invalid"
                    },
                    "exp": 4_102_444_800i64,
                }));
                (
                    axum::http::StatusCode::OK,
                    axum::Json(json!({
                        "access_token": format!("{access}.{n}"),
                        "refresh_token": format!("rt-v{n}"),
                        "expires_in": 3600,
                    })),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let token_url = format!("http://{addr}/oauth/token");
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let refresher = Arc::new(
        crate::wiring::CodexPerSlotRefresher::new(dir.clone(), Arc::new(EmptyFleet), None)
            .with_token_url(token_url.clone()),
    );
    let rt = Arc::new(
        GatewaySlotCredRuntime::new(
            base_rt.project_root.clone(),
            Arc::clone(&base_rt.vm_store),
            Arc::clone(&base_rt.routing),
            Arc::clone(&base_rt.engine),
            Arc::clone(&base_rt.codex_supervisor),
            Arc::clone(&base_rt.gateway_store),
            base_rt.resync_wake.clone(),
            Arc::clone(&base_rt.supplier_tags),
        )
        .with_codex_per_slot_refresher(Arc::clone(&refresher)),
    );
    rt.set_token_url_override(token_url);

    let vm = json!({
        "id": "vm-manual-race",
        "platform": "openai",
        "status": "running",
        "schedulable": true,
        "proxy": { "id": "local" },
        "codex": { "chatgpt_account_id": "acct-manual-race" },
    });
    seed_codex_vm(&rt, "vm-manual-race", vm.clone());
    write_codex_accounts(
        &dir,
        "vm-manual-race",
        &[json!({
            "access_token": "at-v1",
            "refresh_token": "rt-v1",
            "chatgpt_account_id": "acct-manual-race",
        })],
    )
    .unwrap();

    let (dp_res, manual_res) = tokio::join!(
        refresher.refresh_per_slot("vm-manual-race"),
        rt.refresh_per_slot("vm-manual-race", &vm),
    );
    assert_eq!(
        dp_res,
        gateway_upstream::CodexAccessRefreshOutcome::Rotated,
        "data-plane refresh must not observe refresh_token_reused"
    );
    let manual_out = manual_res.expect("manual per-slot refresh must succeed");
    assert_eq!(manual_out["refreshed"], json!(true));

    let persisted = read_codex_accounts(&dir, "vm-manual-race");
    assert_ne!(
        persisted[0]["refresh_token"],
        json!("rt-v1"),
        "refresh token must have rotated cleanly"
    );

    srv.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

mod backoff {
    use super::*;

    #[test]
    fn codex_refresh_backoff_scales_respects_retry_after_and_isolates_slots() {
        let backoff = CodexRefreshBackoff::default();
        let t0 = 1_766_577_600_000_i64; // 2025-12-24T12:00:00Z

        assert_eq!(backoff.record_transient_failure("vm-a", 400, None, t0), 0);
        assert_eq!(backoff.record_transient_failure("vm-a", 401, None, t0), 0);
        assert!(backoff.remaining_ms("vm-a", t0).is_none());

        assert_eq!(
            backoff.record_transient_failure("vm-waf", 403, None, t0),
            CODEX_REFRESH_BACKOFF_BASE_403_408_MS
        );
        assert_eq!(backoff.remaining_ms("vm-waf", t0 + 1_000), Some(4_000));
        assert_eq!(
            backoff.record_transient_failure("vm-waf", 403, None, t0 + 5_000),
            CODEX_REFRESH_BACKOFF_BASE_403_408_MS * 2
        );
        assert_eq!(
            backoff.record_transient_failure("vm-timeout", 408, None, t0),
            CODEX_REFRESH_BACKOFF_BASE_403_408_MS
        );

        assert_eq!(
            backoff.record_transient_failure("vm-a", 429, None, t0),
            CODEX_REFRESH_BACKOFF_BASE_429_MS
        );
        assert_eq!(backoff.remaining_ms("vm-a", t0 + 1_000), Some(4_000));
        assert!(backoff.remaining_ms("vm-b", t0 + 1_000).is_none());

        let retry_after = parse_retry_after_ms(Some("15"), t0 + 5_000);
        assert_eq!(retry_after, Some(15_000));
        assert_eq!(
            backoff.record_transient_failure("vm-a", 429, retry_after, t0 + 5_000),
            15_000
        );
        assert_eq!(backoff.remaining_ms("vm-a", t0 + 10_000), Some(10_000));

        assert_eq!(
            parse_retry_after_ms(Some("3600"), t0),
            Some(CODEX_REFRESH_BACKOFF_MAX_MS)
        );
        let base_2026 = parse_http_date_ms("Thu, 24 Dec 2026 12:00:00 GMT").unwrap();
        assert_eq!(
            parse_retry_after_ms(Some("Thu, 24 Dec 2026 12:00:12 GMT"), base_2026),
            Some(12_000)
        );

        assert_eq!(
            backoff.record_transient_failure("vm-b", 503, None, t0),
            CODEX_REFRESH_BACKOFF_BASE_5XX_MS
        );
        backoff.clear("vm-b");
        assert!(backoff.remaining_ms("vm-b", t0 + 100).is_none());
    }

    #[tokio::test]
    async fn codex_refresh_429_arms_per_slot_backoff_and_blocks_immediate_storm() {
        use gateway_store::{FleetSnapshotStore, StoreError};

        struct EmptyFleet;
        impl FleetSnapshotStore for EmptyFleet {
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
            fn read_token_cached(&self, _path: &std::path::Path) -> Result<Arc<str>, StoreError> {
                Err(StoreError::NotFound("none".into()))
            }
        }

        let (dir, base_rt, _wake) = build_test_runtime(json!({})).await;

        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/oauth/token",
            axum::routing::post(move || {
                let hits_srv = Arc::clone(&hits_srv);
                async move {
                    hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "10")],
                        axum::Json(json!({ "error": "rate_limit_exceeded", "error_description": "slow down" })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token_url = format!("http://{addr}/oauth/token");
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let refresher = Arc::new(
            crate::wiring::CodexPerSlotRefresher::new(dir.clone(), Arc::new(EmptyFleet), None)
                .with_token_url(token_url.clone()),
        );
        let rt = Arc::new(
            GatewaySlotCredRuntime::new(
                base_rt.project_root.clone(),
                Arc::clone(&base_rt.vm_store),
                Arc::clone(&base_rt.routing),
                Arc::clone(&base_rt.engine),
                Arc::clone(&base_rt.codex_supervisor),
                Arc::clone(&base_rt.gateway_store),
                base_rt.resync_wake.clone(),
                Arc::clone(&base_rt.supplier_tags),
            )
            .with_codex_per_slot_refresher(Arc::clone(&refresher)),
        );
        rt.set_token_url_override(token_url);

        let vm = json!({
            "id": "vm-backoff-429",
            "platform": "openai",
            "status": "running",
            "schedulable": true,
            "proxy": { "id": "local" },
            "codex": { "chatgpt_account_id": "acct-backoff-429" },
        });
        seed_codex_vm(&rt, "vm-backoff-429", vm.clone());
        write_codex_accounts(
            &dir,
            "vm-backoff-429",
            &[json!({
                "access_token": "at-v1",
                "refresh_token": "rt-v1",
                "chatgpt_account_id": "acct-backoff-429",
            })],
        )
        .unwrap();

        let first = rt.refresh_per_slot("vm-backoff-429", &vm).await;
        assert!(first.is_err(), "429 must fail first refresh");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let second = rt
            .refresh_per_slot("vm-backoff-429", &vm)
            .await
            .expect_err("second refresh within backoff must be blocked");
        assert_eq!(second.status, 429);
        assert_eq!(second.code, "refresh_backoff");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let dp = refresher.refresh_per_slot("vm-backoff-429").await;
        assert_eq!(
            dp,
            gateway_upstream::CodexAccessRefreshOutcome::Skipped {
                reason: compact_str::CompactString::const_new("refresh_backoff"),
            }
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
