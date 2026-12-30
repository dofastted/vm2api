//! Functional parity tests for the migrated `claudeify` pure-Rust control plane (Groups A–E):
//! - Group A: `pool_viewer` / `gemini_viewer` ACLs, `kin-panel-ro-` domain-separated session hash,
//!   `kin-panel-pv.` stateless token, `/pool-share` `ps1.` HMAC parity with `settings['pool_share.secret']`.
//! - Group B: `slot_archive` redaction, `slot_judge` classification + breaker, `slot_reconciler`
//!   `A2_full: false` safety gate, `retired_for` proxy reservation & `lifecycle_locked`.
//! - Group D: `reset_priority` defaults to `true` when omitted; only an explicit `false` turns it off.
//! - Group E: `afo_key_meta` CRUD + archive + buyer fail-closed + `aggregate_catalog_with_endpoints`.

use serde_json::{Value, json};
use std::sync::Arc;
use vm2_afo::panel::{authorize, filter_event, filter_event_with_platforms, live_scope, revoked};
use vm2_afo::state::PanelState;
use vm2_panel::acl::{AclDecision, PanelRole};
fn normalize_panel_role(role: Option<&str>) -> PanelRole {
    match role {
        Some("pool_viewer") => vm2_afo::POOL,
        Some("gemini_viewer") => vm2_afo::GEMINI,
        _ => vm2_panel::acl::normalize_panel_role(role),
    }
}
fn authorize_panel_route(method: &str, path: &str, role: Option<&str>) -> AclDecision {
    authorize(method, path, normalize_panel_role(role))
        .unwrap_or_else(|| vm2_panel::acl::authorize_panel_route(method, path, role))
}
use vm2_afo::afo_key_meta::{
    AfoKeyMetaStore, afo_buyer_owner_id, attach_afo_key_meta, parse_afo_key_meta_input,
    reconcile_afo_format_category,
};
use vm2_afo::pool_share::{ShareVerifyResult, sign_share_token, verify_share_token};
use vm2_afo::pool_viewer::{
    derive_pool_viewer_key, sign_pool_viewer_token, verify_pool_viewer_token,
};
use vm2_afo::security::{
    READ_ONLY_PANEL_TOKEN_PREFIX, STATELESS_PANEL_TOKEN_PREFIX, hash_key, is_read_only_panel_role,
    panel_session_key,
};
use vm2_afo::slot_archive::{is_quarantined, is_retiring, lifecycle_view};
use vm2_afo::slot_judge::classify_slot;
use vm2_afo::slot_reconciler::class_limits;
use vm2_panel::handlers::slots::ops::aggregate_catalog_with_endpoints;
use vm2_panel::store::MemorySettings;

#[test]
fn group_a_roles_and_acl_matrix() {
    assert_eq!(normalize_panel_role(Some("super")), PanelRole::Super);
    assert_eq!(normalize_panel_role(Some("admin")), PanelRole::Admin);
    assert_eq!(normalize_panel_role(Some("pool_viewer")), vm2_afo::POOL);
    assert_eq!(normalize_panel_role(Some("gemini_viewer")), vm2_afo::GEMINI);
    assert_eq!(normalize_panel_role(Some("user")), PanelRole::User);

    assert!(is_read_only_panel_role("pool_viewer"));
    assert!(is_read_only_panel_role("gemini_viewer"));
    assert!(!is_read_only_panel_role("admin"));

    // Read-only viewer ACLs: allow designated GET routes, deny mutations.
    assert!(authorize_panel_route("GET", "/api/panel/vms", Some("pool_viewer")).ok);
    assert!(!authorize_panel_route("POST", "/api/panel/vms/create", Some("pool_viewer")).ok);
    assert!(!authorize_panel_route("DELETE", "/api/panel/vms/vm-1", Some("pool_viewer")).ok);

    assert!(authorize_panel_route("GET", "/api/panel/gv/accounts", Some("gemini_viewer")).ok);
    assert!(authorize_panel_route("GET", "/api/panel/gv/logs", Some("gemini_viewer")).ok);
    assert!(!authorize_panel_route("PUT", "/api/panel/gv/bindings", Some("gemini_viewer")).ok);
    assert!(authorize_panel_route("PUT", "/api/panel/gv/bindings", Some("admin")).ok);
}

#[test]
fn group_a_read_only_session_hash_domain_separation_and_stateless_pv_token() {
    let normal_tok = "kin-panel-abc123";
    let ro_tok = format!("{READ_ONLY_PANEL_TOKEN_PREFIX}abc123");
    assert_eq!(panel_session_key(normal_tok), hash_key(normal_tok));
    // Domain separation guarantees a read-only viewer token hash never collides with raw SHA-256.
    assert_ne!(panel_session_key(&ro_tok), hash_key(&ro_tok));

    let secret = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let key = derive_pool_viewer_key(secret);
    let wrong_key = derive_pool_viewer_key("wrong-secret");
    let now_ms = 1_750_000_000_000i64;
    let claims = json!({
        "v": 1,
        "u": "pool-viewer",
        "r": "pool_viewer",
        "uid": "u-pv-1",
        "iat": now_ms / 1000,
        "exp": (now_ms / 1000) + 3_600,
    });
    let pv_tok = sign_pool_viewer_token(&claims, &key);
    assert!(pv_tok.starts_with(STATELESS_PANEL_TOKEN_PREFIX));
    let verified = verify_pool_viewer_token(&pv_tok, &key, now_ms, 0).expect("valid pv token");
    assert_eq!(verified.user, "pool-viewer");
    // Revocation via not_before rejects tokens issued before not_before.
    assert!(verify_pool_viewer_token(&pv_tok, &key, now_ms, now_ms + 1_000).is_none());
    // Wrong key fails verification.
    assert!(verify_pool_viewer_token(&pv_tok, &wrong_key, now_ms, 0).is_none());
}

#[test]
fn group_a_pool_share_ps1_hmac_and_not_before() {
    let secret = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    let now_ms = 1_750_000_000_000i64;
    let tok = sign_share_token(
        &json!({ "v": 1, "m": "view", "iat": now_ms / 1000, "exp": (now_ms / 1000) + 3_600 }),
        secret,
    );
    assert!(tok.starts_with("ps1."));
    let ShareVerifyResult::Ok(payload) = verify_share_token(&tok, secret, now_ms, 0) else {
        panic!("expected valid ps1 token");
    };
    assert_eq!(payload["m"], json!("view"));
    // Revoked by not_before
    assert!(matches!(
        verify_share_token(&tok, secret, now_ms, now_ms + 5_000),
        ShareVerifyResult::Err(_)
    ));
    // Expired
    assert!(matches!(
        verify_share_token(&tok, secret, now_ms + 4_000_000, 0),
        ShareVerifyResult::Err(_)
    ));
}

#[test]
fn group_b_lifecycle_classification_reconcile_limits_and_retired_for() {
    let retiring_vm = json!({
        "id": "vm-ret-1",
        "status": "running",
        "lifecycle": { "state": "retiring", "since": "2026-01-01T00:00:00Z", "reason": "retire:delete" }
    });
    assert!(is_retiring(&retiring_vm));
    assert!(!is_quarantined(&retiring_vm));
    assert_eq!(
        lifecycle_view(&retiring_vm).unwrap()["state"],
        json!("retiring")
    );
    assert_eq!(classify_slot(&retiring_vm, None).class, "control_lock");

    // Reconcile drain tiers
    assert_eq!(class_limits("A2_full"), (100, 1000));
    assert_eq!(class_limits("A1"), (10, 60));

    // retired_for proxy reservation prevents auto-allocation
    let mut rows = vec![
        match vm2_slot::jscompat_local::json::parse(
            r#"{"id":"px-ret","host":"1.2.3.4","port":1080,"enabled":true,"status":"ok","bound_vm_id":null,"retired_for":[{"provider":"anthropic","email":"dead@x.com"}]}"#,
        )
        .unwrap()
        {
            vm2_slot::jscompat_local::json::JsValue::Object(o) => o,
            _ => unreachable!(),
        },
        match vm2_slot::jscompat_local::json::parse(
            r#"{"id":"px-free","host":"5.6.7.8","port":1080,"enabled":true,"status":"ok","bound_vm_id":null}"#,
        )
        .unwrap()
        {
            vm2_slot::jscompat_local::json::JsValue::Object(o) => o,
            _ => unreachable!(),
        },
    ];
    let mut pool = vm2_slot::exit::ProxyPool::new(
        std::mem::take(&mut rows),
        vm2_slot::exit::PoolConfig::default(),
    );
    pool.eligibility = Some(Arc::new(vm2_afo::proxy::Reservations));
    let allocated = pool.allocate_for_vm("vm-new", None, false).unwrap();
    assert_eq!(
        allocated.get("id").and_then(|v| v.as_str()),
        Some("px-free"),
        "retired_for proxy must never be auto-allocated"
    );
}

#[test]
fn group_d_reset_priority_defaults_true_when_omitted() {
    let norm = vm2_core::routing::normalize::normalize_pool_routing(Some(&json!({})));
    assert_eq!(norm["reset_priority"], json!(true));

    let norm_off = vm2_core::routing::normalize::normalize_pool_routing(Some(
        &json!({ "reset_priority": false }),
    ));
    assert_eq!(norm_off["reset_priority"], json!(false));
}

#[tokio::test]
async fn group_e_afo_key_meta_store_archive_and_suppliers_catalog() {
    let settings = Arc::new(MemorySettings::default());
    let store = AfoKeyMetaStore::new(settings, None);

    let parsed = parse_afo_key_meta_input(
        &json!({ "afo_key_role": "buyer", "afo_user_id": "buyer-42", "format": "api" }),
        None,
        None,
    )
    .unwrap();
    assert!(parsed.present);
    let meta = parsed.meta.unwrap();
    let saved = store.set("key-1", &meta).await.unwrap().unwrap();
    assert_eq!(saved["role"], json!("buyer"));
    assert_eq!(saved["afo_user_id"], json!("buyer-42"));
    assert_eq!(
        afo_buyer_owner_id("buyer-42").as_deref(),
        Some("afo-buyer:buyer-42")
    );

    let (cat, auto) =
        reconcile_afo_format_category(Some(&json!("api")), None, true, None, false, None).unwrap();
    assert_eq!(cat.as_deref(), Some("api"));
    assert!(auto);

    let attached = attach_afo_key_meta(json!({ "id": "key-1" }), Some(&saved));
    assert_eq!(attached["afo_key_role"], json!("buyer"));
    assert_eq!(attached["exclude_from_consumption"], json!(false));

    // Archive removes from active map while preserving historical attribution in archive map.
    store.archive("key-1").await.unwrap();
    assert!(store.get("key-1").await.unwrap().is_none());
    let with_arch = store.get_all_map(true).await.unwrap();
    assert_eq!(with_arch["key-1"]["archived"], json!(true));
    assert_eq!(with_arch["key-1"]["role"], json!("buyer"));

    // Suppliers catalog includes API endpoints in endpoint_count & total_count.
    let suppliers = aggregate_catalog_with_endpoints(
        &[json!({ "id": "vm-1" })],
        &[(
            "vm-1".into(),
            json!({ "supplier_id": "sup-1", "supplier_name": "Alpha", "external_source": "afo" }),
        )],
        &[json!({ "id": "gem-1" })],
        &[(
            "gem-1".into(),
            json!({ "supplier_id": "sup-1", "external_source": "afo" }),
        )],
        &[json!({ "id": "ep-1" }), json!({ "id": "ep-2" })],
        &[
            (
                "ep-1".into(),
                json!({ "supplier_id": "sup-1", "external_source": "afo" }),
            ),
            (
                "ep-2".into(),
                json!({ "supplier_id": "sup-1", "external_source": "afo" }),
            ),
        ],
    );
    assert_eq!(suppliers.len(), 1);
    assert_eq!(suppliers[0]["vm_count"], json!(1));
    assert_eq!(suppliers[0]["gemini_count"], json!(1));
    assert_eq!(suppliers[0]["endpoint_count"], json!(2));
    assert_eq!(suppliers[0]["total_count"], json!(4));
}

#[test]
fn group_e_usage_logs_view_keys_scope_predicate() {
    let scope = vm2_store::usage_logs_view::owner_key_scope("keys:k1,k2,k3").unwrap();
    assert_eq!(scope, vec!["k1", "k2", "k3"]);
    assert!(vm2_store::usage_logs_view::owner_key_scope("user-1").is_none());
    let empty_scope = vm2_store::usage_logs_view::owner_key_scope("keys:").unwrap();
    assert!(empty_scope.is_empty());
}

// ============================================================================
// Round 1 Review Regression Tests (P0, P1-1..P1-7, P2-2)
// ============================================================================

#[test]
fn p1_2_reconciler_exact_node_classes_and_unsafe_guards() {
    use std::collections::HashSet;
    use vm2_afo::slot_reconciler::{
        AUTOFIX_CLASSES, SlotReconciler, fixable_item, scan_unsafe_reason,
    };

    // E1 is NEVER in AUTOFIX_CLASSES and NEVER fixable.
    assert!(!AUTOFIX_CLASSES.contains(&"E1"));
    let mut db_row_ids = HashSet::new();
    db_row_ids.insert("vm-pg-only".to_owned());

    let e1 = json!({
        "check": "E1",
        "kind": "db_row_without_file",
        "id": "vm-pg-only",
    });
    assert!(!fixable_item(&e1, &db_row_ids));

    // D1 MUST NOT fix rows whose slot id is in E1 db_row_ids.
    let d1_for_e1 = json!({
        "check": "D1",
        "id": "vm-pg-only",
        "table": "vm_pool_members",
    });
    assert!(!fixable_item(&d1_for_e1, &db_row_ids));

    // D1 for a non-E1 non-Gemini slot in the 6 Node D1 tables IS fixable; Gemini slot is NOT.
    let d1_ok = json!({
        "check": "D1",
        "id": "vm-gone-1",
        "table": "vm_pool_members",
    });
    assert!(fixable_item(&d1_ok, &db_row_ids));
    let d1_gem = json!({
        "check": "D1",
        "id": "gemini-env-1",
        "table": "vm_pool_members",
    });
    assert!(!fixable_item(&d1_gem, &db_row_ids));

    // A1 is keyed per (proxy_id, vm_id) and fixable.
    let a1 = json!({ "check": "A1", "id": "px-1", "vm_id": "vm-missing" });
    assert!(fixable_item(&a1, &db_row_ids));
    assert_eq!(SlotReconciler::item_key(&a1), "A1|px-1|vm-missing");

    // H1 is archive pruning, A2 requires host == "local".
    assert!(fixable_item(
        &json!({ "check": "H1", "id": "archive" }),
        &db_row_ids
    ));
    assert!(fixable_item(
        &json!({ "check": "A2", "id": "px-1", "host": "local" }),
        &db_row_ids
    ));
    assert!(!fixable_item(
        &json!({ "check": "A2", "id": "px-1", "host": "remote-node" }),
        &db_row_ids
    ));

    // Zero-inventory and sudden >20% drop both trigger scan_unsafe (no item-count threshold bypass).
    assert_eq!(scan_unsafe_reason(0, None), Some("no_slots_read"));
    assert_eq!(scan_unsafe_reason(0, Some(10)), Some("no_slots_read"));
    assert_eq!(scan_unsafe_reason(7, Some(10)), Some("slot_count_dropped"));
    assert_eq!(scan_unsafe_reason(8, Some(10)), None);
    assert_eq!(scan_unsafe_reason(10, None), None);
}

#[test]
fn p1_3_archive_slot_from_package_requires_expected_credential() {
    use vm2_afo::slot_archive::{archive_slot_from_package, slot_expects_credential};

    let tmp = std::env::temp_dir().join(format!("vm2-p1-3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let vm_with_cred = json!({
        "id": "vm-cred-1",
        "claude": { "email": "alice@example.com", "authenticated": true }
    });
    assert!(slot_expects_credential(&vm_with_cred));

    // Missing credential in exported package MUST fail instead of advancing with missing:["credential"].
    let empty_pkg = json!({ "type": "vm2api-vm-package", "version": 2, "credential": null });
    let err = archive_slot_from_package(
        &tmp,
        &vm_with_cred,
        &empty_pkg,
        None,
        &json!({ "actor": "op" }),
        true,
        1_770_000_000_000,
    )
    .unwrap_err();
    assert!(err.contains("archive_missing_credential"), "err={err}");

    // Valid exported package with credential succeeds and writes SHA-256 verified package + credential + record.
    let good_pkg = json!({
        "type": "vm2api-vm-package",
        "version": 2,
        "credential": { "access_token": "tok-test", "refresh_token": "ref-test" },
        "environment": { "fingerprint": { "os": "linux" } }
    });
    let res = archive_slot_from_package(
        &tmp,
        &vm_with_cred,
        &good_pkg,
        None,
        &json!({ "actor": "op" }),
        true,
        1_770_000_000_000,
    )
    .unwrap();
    assert!(res.missing.is_empty());
    assert!(res.credential_sha256.is_some());
    assert!(res.dir.join("credential.pkg.json").is_file());
    assert!(res.dir.join("record.json").is_file());

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn p1_5_viewer_sse_scopes_seats_and_quotas_and_hides_proxies() {
    use std::collections::HashSet;
    for allowed in [HashSet::from(["vm-allowed".to_owned()]), HashSet::new()] {
        let mut proxy = json!({"proxies":{"vm-allowed":{"host":"10.0.0.1"}}});
        assert!(filter_event("proxy", &mut proxy, &allowed));
        assert_eq!(proxy, json!({"proxies":{}}));
        let mut quota =
            json!({"vm-allowed":{"utilization_5h":0.42},"vm-secret":{"utilization_5h":0.99}});
        let mut seats = json!({"seats":quota,"codex_seats":quota,"gemini_seats":{"vm-secret":{}},"main_pools":{}});
        assert!(filter_event("seats", &mut seats, &allowed));
        assert_eq!(
            filter_event("quota", &mut quota, &allowed),
            !allowed.is_empty()
        );
        assert!(quota.get("vm-secret").is_none());
        assert_eq!(quota.get("vm-allowed").is_some(), !allowed.is_empty());
        assert_eq!(seats, json!({"seats":quota,"codex_seats":quota}));
    }
}

#[tokio::test]
async fn p1_6_and_p2_2_pool_share_revoke_error_propagation_and_head_parity() {
    use async_trait::async_trait;
    use axum::body::Body;
    use http::{Method, Request, StatusCode};
    use http_body_util::BodyExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tower::ServiceExt;
    use vm2_panel::app::panel_app;
    use vm2_panel::config::PanelConfig;
    use vm2_panel::state::PanelStateBuilder;
    use vm2_panel::store::{MemorySessions, MemoryUsers, SettingsStore, StoreError};

    struct FailWriteSettings {
        inner: MemorySettings,
        fail_writes: AtomicBool,
    }
    #[async_trait]
    impl SettingsStore for FailWriteSettings {
        async fn get(&self, key: &str) -> Result<Option<serde_json::Value>, StoreError> {
            self.inner.get(key).await
        }
        async fn set(
            &self,
            key: &str,
            value: &serde_json::Value,
            updated_at: &str,
        ) -> Result<(), StoreError> {
            if self.fail_writes.load(Ordering::Acquire) {
                return Err(StoreError::Query("simulated pg write error".into()));
            }
            self.inner.set(key, value, updated_at).await
        }
        async fn remove(&self, key: &str) -> Result<(), StoreError> {
            if self.fail_writes.load(Ordering::Acquire) {
                return Err(StoreError::Query("simulated pg write error".into()));
            }
            self.inner.remove(key).await
        }
    }

    let settings = Arc::new(FailWriteSettings {
        inner: MemorySettings::default(),
        fail_writes: AtomicBool::new(false),
    });
    let cfg = PanelConfig {
        api_key: Some("mk-test-admin".into()),
        ..PanelConfig::default()
    };
    let state = PanelStateBuilder::new(
        cfg,
        settings.clone(),
        Arc::new(MemoryUsers::default()),
        Arc::new(MemorySessions::default()),
    )
    .extension(Arc::new(Share(settings.clone())))
    .build();
    struct Share(Arc<dyn SettingsStore>);
    #[async_trait]
    impl vm2_panel::ext::PanelExtension for Share {
        fn owns_path(&self, path: &str) -> bool {
            vm2_afo::pool_share::is_pool_share_path(path)
        }
        async fn pre_admit(
            &self,
            core: &vm2_panel::PanelState,
            meta: &vm2_panel::handlers::RequestMeta,
            req: &mut axum::extract::Request,
        ) -> Option<axum::response::Response> {
            let state = PanelState::new(core.clone(), self.0.clone(), None);
            Some(
                vm2_afo::pool_share::handle_pool_share(
                    &state,
                    meta,
                    false,
                    std::mem::take(req.body_mut()),
                )
                .await,
            )
        }
    }
    let app = panel_app(state);

    // P2-2: HEAD /cc/pool-share and /cc/pool-enter match GET headers with empty body.
    for path in ["/cc/pool-share", "/cc/pool-enter"] {
        let get_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let head_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::HEAD)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_res.status(), StatusCode::OK);
        assert_eq!(head_res.status(), StatusCode::OK);
        for hdr in [
            "content-type",
            "content-length",
            "cache-control",
            "content-security-policy",
            "x-frame-options",
            "x-content-type-options",
            "referrer-policy",
        ] {
            assert_eq!(
                head_res.headers().get(hdr),
                get_res.headers().get(hdr),
                "header mismatch for {hdr} on {path}"
            );
        }
        let get_body = get_res.into_body().collect().await.unwrap().to_bytes();
        let head_body = head_res.into_body().collect().await.unwrap().to_bytes();
        assert!(!get_body.is_empty());
        assert!(head_body.is_empty(), "HEAD {path} must return empty body");
    }

    // P1-6: revoke-all MUST return 500 and NOT advance not_before when settings write fails.
    settings.fail_writes.store(true, Ordering::Release);
    let rev_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/pool-share/revoke-all")
                .header("authorization", "Bearer mk-test-admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rev_res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let nb = settings.get("pool_share.not_before").await.unwrap();
    assert!(nb.is_none(), "not_before must not advance on write failure");
}

#[tokio::test]
async fn p1_7_afo_key_meta_concurrent_no_lost_update_and_error_propagation() {
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicBool, Ordering};
    use vm2_panel::store::{SettingsStore, StoreError};

    struct ControllableSettings {
        inner: MemorySettings,
        fail_reads: AtomicBool,
        fail_writes: AtomicBool,
    }
    #[async_trait]
    impl SettingsStore for ControllableSettings {
        async fn get(&self, key: &str) -> Result<Option<serde_json::Value>, StoreError> {
            if self.fail_reads.load(Ordering::Acquire) {
                return Err(StoreError::Query("simulated read failure".into()));
            }
            tokio::task::yield_now().await;
            self.inner.get(key).await
        }
        async fn set(
            &self,
            key: &str,
            value: &serde_json::Value,
            updated_at: &str,
        ) -> Result<(), StoreError> {
            if self.fail_writes.load(Ordering::Acquire) {
                return Err(StoreError::Query("simulated write failure".into()));
            }
            tokio::task::yield_now().await;
            self.inner.set(key, value, updated_at).await
        }
        async fn remove(&self, key: &str) -> Result<(), StoreError> {
            if self.fail_writes.load(Ordering::Acquire) {
                return Err(StoreError::Query("simulated write failure".into()));
            }
            self.inner.remove(key).await
        }
    }

    let settings = Arc::new(ControllableSettings {
        inner: MemorySettings::default(),
        fail_reads: AtomicBool::new(false),
        fail_writes: AtomicBool::new(false),
    });
    let store = Arc::new(AfoKeyMetaStore::new(settings.clone(), None));

    // 1. Concurrent writes to two distinct key IDs MUST NOT lost-update each other.
    let m1 = json!({ "role": "buyer", "afo_user_id": "u-1", "format": "api" });
    let m2 = json!({ "role": "buyer", "afo_user_id": "u-2", "format": "api" });
    let (r1, r2) = tokio::join!(store.set("key-a", &m1), store.set("key-b", &m2));
    assert!(r1.is_ok() && r2.is_ok());
    assert!(store.get("key-a").await.unwrap().is_some());
    assert!(store.get("key-b").await.unwrap().is_some());

    // 2. Read failure MUST return Err (never collapse to empty map and overwrite!).
    settings.fail_reads.store(true, Ordering::Release);
    assert!(store.set("key-c", &m1).await.is_err());
    settings.fail_reads.store(false, Ordering::Release);
    assert!(store.get("key-a").await.unwrap().is_some());
    assert!(store.get("key-b").await.unwrap().is_some());

    // 3. Archive write failure MUST propagate Err without removing active metadata.
    settings.fail_writes.store(true, Ordering::Release);
    assert!(store.archive("key-a").await.is_err());
    settings.fail_writes.store(false, Ordering::Release);
    assert!(
        store.get("key-a").await.unwrap().is_some(),
        "active key meta must remain intact when archive write fails"
    );

    // 4. P1-G: Refresh barrier failure MUST propagate instead of being silently swallowed.
    let failing_hook: vm2_afo::afo_key_meta::AfoMetaChangeHook =
        Arc::new(|| Box::pin(async { Err("simulated_refresh_barrier_failure".to_owned()) }));
    let store_with_barrier = AfoKeyMetaStore::new(settings.clone(), Some(failing_hook));
    let barrier_err = store_with_barrier
        .set("key-barrier", &m1)
        .await
        .unwrap_err();
    assert!(
        barrier_err.contains("simulated_refresh_barrier_failure"),
        "expected refresh barrier error to propagate, got: {barrier_err}"
    );
}

#[tokio::test]
async fn p1_c_partial_unreadable_vm_json_detected_and_unsupported_classes_classified() {
    let tmp = std::env::temp_dir().join(format!("vm2-p1c-partial-{}", std::process::id()));
    let vms = tmp.join("vms");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&vms).unwrap();

    // 9 readable valid VM JSON files + 1 malformed JSON file.
    for i in 1..=9 {
        std::fs::write(
            vms.join(format!("vm-ok-{i}.json")),
            serde_json::to_string(&json!({ "id": format!("vm-ok-{i}") })).unwrap(),
        )
        .unwrap();
    }
    std::fs::write(vms.join("vm-corrupt-10.json"), b"{not-valid-json").unwrap();

    let (records, skipped) = vm2_slot::vm_file::scan_vm_records(&vms.to_string_lossy());
    assert_eq!(records.len(), 9);
    assert_eq!(
        skipped.len(),
        1,
        "malformed JSON file must be reported in skipped so reconciler aborts scan safely"
    );
    assert!(
        format!("{:?}", skipped[0]).contains("vm-corrupt-10"),
        "got {:?}",
        skipped[0]
    );

    // P1-3: Full Node 8-class parity (`A1`, `A2`, `A2_full`, `B4`, `C2`, `D1`, `D3`, `H1`),
    // while `E1` remains strictly report-only and `D1` uses exact 6 Node child tables (never
    // touching `accounts`, `slot_identities`, or any slot in `E1`).
    for cls in ["A1", "A2", "A2_full", "B4", "C2", "D1", "D3", "H1"] {
        assert!(
            vm2_afo::slot_reconciler::SUPPORTED_REPAIR_CLASSES.contains(&cls),
            "expected Node reconciler class {cls} in SUPPORTED_REPAIR_CLASSES"
        );
    }
    assert!(!vm2_afo::slot_reconciler::SUPPORTED_REPAIR_CLASSES.contains(&"E1"));

    let empty_e1 = std::collections::HashSet::new();
    let with_e1: std::collections::HashSet<String> = ["vm-e1-row".to_owned()].into_iter().collect();
    assert!(vm2_afo::slot_reconciler::fixable_item(
        &json!({ "check": "A2_full", "id": "kin-eg-old", "kind": "network" }),
        &empty_e1
    ));
    assert!(vm2_afo::slot_reconciler::fixable_item(
        &json!({ "check": "B4", "id": "vm-rem-1", "node_id": "node-1" }),
        &empty_e1
    ));
    assert!(vm2_afo::slot_reconciler::fixable_item(
        &json!({ "check": "C2", "id": "vm-gone-1" }),
        &empty_e1
    ));
    assert!(vm2_afo::slot_reconciler::fixable_item(
        &json!({ "check": "D1", "id": "vm-gone-1", "table": "vm_pool_members" }),
        &empty_e1
    ));
    assert!(
        !vm2_afo::slot_reconciler::fixable_item(
            &json!({ "check": "D1", "id": "vm-e1-row", "table": "vm_pool_members" }),
            &with_e1
        ),
        "D1 must never touch a slot that has an E1 row in vms"
    );
    assert!(
        !vm2_afo::slot_reconciler::fixable_item(
            &json!({ "check": "D1", "id": "vm-gone-1", "table": "slot_identities" }),
            &empty_e1
        ),
        "D1 must never touch slot_identities"
    );
    assert!(
        !vm2_afo::slot_reconciler::fixable_item(
            &json!({ "check": "D1", "id": "gemini-1", "table": "vm_pool_members" }),
            &empty_e1
        ),
        "D1 must never touch Gemini IDs"
    );
    // P1-4 (Round 6): Verify `fixable_item` & `item_key` align with emitted D3 kinds & `setting_key`.
    let d3_file =
        json!({ "check": "D3", "id": "vm-orphan-1", "source": "file", "kind": "active_vm_file" });
    let d3_s1 = json!({ "check": "D3", "id": "vm-orphan-1", "source": "pg_setting", "kind": "active_vm_setting", "setting_key": "active_vm:default" });
    let d3_s2 = json!({ "check": "D3", "id": "vm-orphan-1", "source": "pg_setting", "kind": "active_vm_setting", "setting_key": "active_vm:u2" });
    assert!(vm2_afo::slot_reconciler::fixable_item(&d3_file, &empty_e1));
    assert!(vm2_afo::slot_reconciler::fixable_item(&d3_s1, &empty_e1));
    assert_ne!(
        vm2_afo::slot_reconciler::SlotReconciler::item_key(&d3_s1),
        vm2_afo::slot_reconciler::SlotReconciler::item_key(&d3_s2),
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn p1_f_viewer_sse_narrows_live_and_disconnects_on_revoke_all() {
    use std::collections::HashSet;
    use vm2_panel::store::{MemorySessions, MemoryUsers};
    let settings = Arc::new(MemorySettings::default());
    let now = 1_750_000_000_000_i64;
    let core = vm2_panel::PanelStateBuilder::new(
        Default::default(),
        settings.clone(),
        Arc::new(MemoryUsers::default()),
        Arc::new(MemorySessions::default()),
    )
    .clock(Arc::new(move || now))
    .build();
    let state = PanelState::new(core, settings, None);
    let claims = Some((now, now + 60000));
    let share = &state.plugin.pool_share;
    let seed = |ids: Vec<String>| {
        assert!(share.try_commit_scope(
            share.bump_scope_epoch(),
            now,
            vm2_afo::pool_share::PoolViewerScope {
                keys: vec![],
                vm_ids: ids.into_iter().collect(),
                vm_platforms: Default::default(),
            }
        ));
    };
    seed(vec!["vm-1".into(), "vm-2".into()]);
    let mut buffered = json!({"vm-1":{},"vm-2":{}});
    assert_eq!(live_scope(&state, claims).unwrap().len(), 2);
    seed(vec!["vm-1".into()]);
    assert!(filter_event(
        "quota",
        &mut buffered,
        &live_scope(&state, claims).unwrap()
    ));
    assert_eq!(buffered, json!({"vm-1":{}}));
    share.advance_not_before_ms(now);
    assert!(revoked(&state, claims));
    assert!(live_scope(&state, claims).is_none());
    let token_iat_ms = now;
    // 5. P1-6: Verify `PoolShareState` epoch versioning rejects a slow stale scope load that
    // started before config narrowing!
    let ps = vm2_afo::pool_share::PoolShareState::new();
    let slow_start_epoch = ps.current_scope_epoch();
    let narrowed_epoch = ps.bump_scope_epoch();
    assert!(narrowed_epoch > slow_start_epoch);
    assert!(ps.try_commit_scope(
        narrowed_epoch,
        1_750_000_010_000,
        vm2_afo::pool_share::PoolViewerScope {
            keys: vec!["k-narrow".into()],
            vm_ids: HashSet::from(["vm-narrow".to_owned()]),
            vm_platforms: Default::default(),
        },
    ));
    // Slow query from before narrowing finishes last -> MUST be rejected!
    assert!(
        !ps.try_commit_scope(
            slow_start_epoch,
            1_750_000_020_000,
            vm2_afo::pool_share::PoolViewerScope {
                keys: vec!["k-wide".into()],
                vm_ids: HashSet::from(["vm-narrow".to_owned(), "vm-leaked".to_owned()]),
                vm_platforms: Default::default(),
            },
        ),
        "stale scope load from older epoch must NOT overwrite narrowed scope"
    );
    let cur_ids = ps.current_live_viewer_vm_ids();
    assert!(cur_ids.contains("vm-narrow"));
    assert!(!cur_ids.contains("vm-leaked"));
    assert!(ps.is_scope_expired(1_750_000_010_000 + 60_001));
    assert!(!ps.is_scope_expired(1_750_000_010_000 + 30_000));

    // 6. P1-6: Confirm stateless `verify_pool_viewer_token` also rejects `iat == cutoff`.
    let key = vm2_afo::pool_viewer::derive_pool_viewer_key("0123456789abcdef0123456789abcdef");
    let iat_s = token_iat_ms / 1000;
    let tok = vm2_afo::pool_viewer::sign_pool_viewer_token(
        &json!({
            "u": "pool-viewer",
            "uid": "pv-1",
            "iat": iat_s,
            "exp": iat_s + 3600,
        }),
        &key,
    );
    assert!(
        vm2_afo::pool_viewer::verify_pool_viewer_token(
            &tok,
            &key,
            token_iat_ms + 1_000,
            token_iat_ms,
        )
        .is_none(),
        "stateless verification must reject token when iat == not_before"
    );
}

#[tokio::test]
async fn p1_j_peer_invalidation_suspends_sse_and_cutoff_read_failure_fails_closed_with_retry() {
    use async_trait::async_trait;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use vm2_afo::pool_share::{
        POOL_SHARE_KEYS_KEY, POOL_SHARE_NOT_BEFORE_KEY, PoolViewerScope, get_not_before_ms_checked,
        handle_pool_share_invalidation,
    };
    use vm2_panel::config::PanelConfig;
    use vm2_panel::state::PanelStateBuilder;
    use vm2_panel::store::{
        MemorySessions, MemorySettings, MemoryUsers, SettingsStore, StoreError,
    };

    struct FlakySettings {
        inner: MemorySettings,
        fail_get: AtomicBool,
    }

    #[async_trait]
    impl SettingsStore for FlakySettings {
        async fn get(&self, key: &str) -> Result<Option<Value>, StoreError> {
            if self.fail_get.load(Ordering::Acquire) {
                return Err(StoreError::Unavailable("simulated_pg_outage".into()));
            }
            self.inner.get(key).await
        }
        async fn set(&self, key: &str, value: &Value, at_iso: &str) -> Result<(), StoreError> {
            self.inner.set(key, value, at_iso).await
        }
        async fn remove(&self, key: &str) -> Result<(), StoreError> {
            self.inner.remove(key).await
        }
    }

    let flaky = Arc::new(FlakySettings {
        inner: MemorySettings::new(),
        fail_get: AtomicBool::new(false),
    });
    let now_ms = 1_750_000_000_000_i64;
    let state = PanelStateBuilder::new(
        PanelConfig::default(),
        flaky.clone(),
        Arc::new(MemoryUsers::default()),
        Arc::new(MemorySessions::default()),
    )
    .clock(Arc::new(move || now_ms))
    .build();

    let state = PanelState::new(state, flaky.clone(), None);
    // Seed an initial live viewer scope with `vm-old`.
    let ep0 = state.plugin.pool_share.current_scope_epoch();
    assert!(state.plugin.pool_share.try_commit_scope(
        ep0,
        now_ms,
        PoolViewerScope {
            keys: vec!["k-1".into()],
            vm_ids: HashSet::from(["vm-old".to_owned()]),
            vm_platforms: Default::default(),
        },
    ));
    assert!(!state.plugin.pool_share.is_scope_dirty());

    let token_iat_ms = now_ms - 5_000;
    let claims = Some((token_iat_ms, now_ms + 60_000));
    assert!(live_scope(&state, claims).unwrap().contains("vm-old"));
    flaky.fail_get.store(true, Ordering::Release);
    handle_pool_share_invalidation(&state, &[format!("entity:setting:{POOL_SHARE_KEYS_KEY}")]);
    // IMMEDIATELY (synchronously before async reload): scope is dirty, old live IDs cleared,
    // buffered frame flushed, and further pushes emit ZERO frames!
    assert!(state.plugin.pool_share.is_scope_dirty());
    assert!(
        state
            .plugin
            .pool_share
            .current_live_viewer_vm_ids()
            .is_empty()
    );
    assert!(live_scope(&state, claims).is_none());
    // 2. Now simulate a peer `pool_share.not_before` invalidation while DB read fails!
    // Pre-write the new cutoff into inner store so when outage clears, retry will observe it.
    flaky
        .inner
        .set(
            POOL_SHARE_NOT_BEFORE_KEY,
            &json!(now_ms),
            "2026-01-01T00:00:00Z",
        )
        .await
        .unwrap();
    let err = get_not_before_ms_checked(&state).await;
    assert!(
        err.is_err(),
        "failed cutoff read must propagate error and NOT silently retain stale watermark"
    );
    assert!(state.plugin.pool_share.is_cutoff_dirty());

    // Restore scope cleanly to verify cutoff_dirty ALONE suspends SSE delivery!
    let ep1 = state.plugin.pool_share.current_scope_epoch();
    assert!(state.plugin.pool_share.try_commit_scope(
        ep1,
        now_ms,
        PoolViewerScope {
            keys: vec!["k-1".into()],
            vm_ids: HashSet::from(["vm-old".to_owned()]),
            vm_platforms: Default::default(),
        },
    ));
    assert!(live_scope(&state, claims).is_none());
    // 3. Clear DB outage -> bounded retry recovers cutoff, clears `cutoff_dirty`, advances
    // `not_before_ms`, and immediately disconnects the revoked viewer stream!
    flaky.fail_get.store(false, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(3), async {
        while !revoked(&state, claims) || state.plugin.pool_share.is_cutoff_dirty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cutoff retry must recover and revoke the stream");
    assert!(!state.plugin.pool_share.is_cutoff_dirty());
    assert_eq!(state.plugin.pool_share.current_not_before_ms(), now_ms);
}

#[tokio::test]
async fn p1_5_and_p1_7_versioned_cutoff_interleaving_and_real_sse_scope_backoff() {
    use async_trait::async_trait;
    use parking_lot::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use vm2_panel::config::PanelConfig;

    use vm2_afo::pool_share::{
        POOL_SHARE_KEYS_KEY, POOL_SHARE_NOT_BEFORE_KEY, get_not_before_ms_checked,
        handle_pool_share_invalidation,
    };
    use vm2_panel::state::PanelStateBuilder;
    use vm2_panel::store::{
        MemorySessions, MemorySettings, MemoryUsers, SettingsStore, StoreError,
    };

    struct InterleaveSettings {
        inner: MemorySettings,
        fail_not_before: AtomicBool,
        fail_keys: AtomicBool,
        keys_reads: AtomicUsize,
        gate_first_nb_entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        gate_first_nb_release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    #[async_trait]
    impl SettingsStore for InterleaveSettings {
        async fn get(&self, key: &str) -> Result<Option<Value>, StoreError> {
            if key == POOL_SHARE_KEYS_KEY {
                self.keys_reads.fetch_add(1, Ordering::AcqRel);
                if self.fail_keys.load(Ordering::Acquire) {
                    return Err(StoreError::Unavailable("keys_db_down".into()));
                }
                return self.inner.get(key).await;
            }
            if key == POOL_SHARE_NOT_BEFORE_KEY {
                let first_tx = self.gate_first_nb_entered.lock().take();
                if let Some(tx) = first_tx {
                    let _ = tx.send(());
                    // Snapshot OLD value BEFORE releasing gate!
                    let old_val = self.inner.get(key).await;
                    let rx_opt = self.gate_first_nb_release.lock().await.take();
                    if let Some(rx) = rx_opt {
                        let _ = rx.await;
                    }
                    return old_val;
                }
                if self.fail_not_before.load(Ordering::Acquire) {
                    return Err(StoreError::Unavailable("nb_db_down".into()));
                }
            }
            self.inner.get(key).await
        }
        async fn set(&self, key: &str, value: &Value, at_iso: &str) -> Result<(), StoreError> {
            self.inner.set(key, value, at_iso).await
        }
        async fn remove(&self, key: &str) -> Result<(), StoreError> {
            self.inner.remove(key).await
        }
    }

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let settings = Arc::new(InterleaveSettings {
        inner: MemorySettings::new(),
        fail_not_before: AtomicBool::new(false),
        fail_keys: AtomicBool::new(false),
        keys_reads: AtomicUsize::new(0),
        gate_first_nb_entered: Mutex::new(Some(entered_tx)),
        gate_first_nb_release: tokio::sync::Mutex::new(Some(release_rx)),
    });
    let now_ms = 1_750_000_000_000_i64;
    let state = PanelStateBuilder::new(
        PanelConfig::default(),
        settings.clone(),
        Arc::new(MemoryUsers::default()),
        Arc::new(MemorySessions::default()),
    )
    .clock(Arc::new(move || now_ms))
    .build();

    let state = PanelState::new(state, settings.clone(), None);
    // Seed old cutoff = 0.
    settings
        .inner
        .set(POOL_SHARE_NOT_BEFORE_KEY, &json!(0), "2026-01-01T00:00:00Z")
        .await
        .unwrap();

    // 1. P1-5 (P1-J): Start Read A BEFORE peer revoke invalidation arrives.
    let st_a = state.clone();
    let read_a = tokio::spawn(async move { get_not_before_ms_checked(&st_a).await });
    entered_rx.await.unwrap();

    // Peer revoke arrives while Read A is in flight; DB outage causes reload B to fail!
    settings.fail_not_before.store(true, Ordering::Release);
    handle_pool_share_invalidation(
        &state,
        &[format!("entity:setting:{POOL_SHARE_NOT_BEFORE_KEY}")],
    );
    assert!(state.plugin.pool_share.is_cutoff_dirty());
    tokio::time::sleep(Duration::from_millis(25)).await;

    // Now Read A completes with the OLD cutoff (0) -> MUST NOT clear dirty suspension!
    let _ = release_tx.send(());
    let res_a = read_a.await.unwrap();
    assert!(
        res_a.is_err(),
        "P1-5: stale pre-revoke read A must report superseded error: {res_a:?}"
    );
    assert!(
        state.plugin.pool_share.is_cutoff_dirty(),
        "P1-5: stale pre-revoke read A MUST NOT clear peer-revoke suspension!"
    );

    // Clear DB outage with the new post-revoke cutoff -> bounded retry recovers & clears dirty!
    settings
        .inner
        .set(
            POOL_SHARE_NOT_BEFORE_KEY,
            &json!(now_ms),
            "2026-01-01T00:00:01Z",
        )
        .await
        .unwrap();
    settings.fail_not_before.store(false, Ordering::Release);
    let mut recovered = false;
    for _ in 0..40 {
        if !state.plugin.pool_share.is_cutoff_dirty()
            && state.plugin.pool_share.current_not_before_ms() == now_ms
        {
            recovered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        recovered,
        "P1-5: bounded retry must recover post-revoke cutoff once DB outage clears"
    );

    // 2. P1-7 (N3): Exercise the ACTUAL production `build_pool_viewer_sse_policy` +
    // `schedule_viewer_scope_refresh` under consecutive DB failures with a connected viewer ->
    // bounded backoff MUST prevent zero-delay spin loops!
    settings.fail_keys.store(true, Ordering::Release);
    settings.keys_reads.store(0, Ordering::Release);
    state.plugin.pool_share.bump_scope_epoch();
    // Repeatedly trigger policy enforcement while DB fails; single-flight ordering + exponential
    // backoff MUST prevent spinning!
    for _ in 0..10 {
        assert!(live_scope(&state, None).is_none());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    let reads = settings.keys_reads.load(Ordering::Acquire);
    assert!(
        reads <= 2,
        "P1-7/N3: consecutive failures with connected viewer must obey bounded backoff (no tight spin), got {reads} reads"
    );
    assert!(
        state.plugin.pool_share.scope_next_retry_at_ms() > now_ms,
        "P1-7/N3: backoff deadline must advance past now_ms"
    );
}

#[test]
fn pool_stream_filter_enforces_pl_restrictions_on_seats_and_quota() {
    use std::collections::{HashMap, HashSet};

    let allowed = HashSet::from([
        "vm-claude-1".to_owned(),
        "vm-openai-1".to_owned(),
        "vm-unknown-1".to_owned(),
    ]);
    let vm_platforms = HashMap::from([
        ("vm-claude-1".to_owned(), "claude".to_owned()),
        ("vm-openai-1".to_owned(), "openai".to_owned()),
    ]);

    // 1. Restricted to claude only: strips codex_seats and non-claude/unknown quota entries.
    let claude_only = HashSet::from(["claude".to_owned()]);
    let mut seats = json!({
        "seats": { "vm-claude-1": { "seats_used": 1 } },
        "codex_seats": { "vm-openai-1": { "seats_used": 2 } },
        "ts": 100
    });
    assert!(filter_event_with_platforms(
        "seats",
        &mut seats,
        &allowed,
        Some(&claude_only),
        Some(&vm_platforms),
    ));
    assert!(seats["seats"].get("vm-claude-1").is_some());
    assert_eq!(seats["codex_seats"], json!({}));

    let mut quota = json!({
        "vm-claude-1": { "utilization_5h": 0.2 },
        "vm-openai-1": { "utilization_5h": 0.8 },
        "vm-unknown-1": { "utilization_5h": 0.5 },
    });
    assert!(filter_event_with_platforms(
        "quota",
        &mut quota,
        &allowed,
        Some(&claude_only),
        Some(&vm_platforms),
    ));
    assert!(quota.get("vm-claude-1").is_some());
    assert!(quota.get("vm-openai-1").is_none());
    assert!(
        quota.get("vm-unknown-1").is_none(),
        "unknown-platform VM must fail closed when pl is active"
    );

    // 2. Restricted to openai only: strips claude seats and claude quota.
    let openai_only = HashSet::from(["openai".to_owned()]);
    let mut seats_oai = json!({
        "seats": { "vm-claude-1": { "seats_used": 1 } },
        "codex_seats": { "vm-openai-1": { "seats_used": 2 } },
    });
    assert!(filter_event_with_platforms(
        "seats",
        &mut seats_oai,
        &allowed,
        Some(&openai_only),
        Some(&vm_platforms),
    ));
    assert_eq!(seats_oai["seats"], json!({}));
    assert!(seats_oai["codex_seats"].get("vm-openai-1").is_some());

    // 3. Restricted to gemini only: strips both seats and codex_seats.
    let gemini_only = HashSet::from(["gemini".to_owned()]);
    let mut seats_gem = json!({
        "seats": { "vm-claude-1": { "seats_used": 1 } },
        "codex_seats": { "vm-openai-1": { "seats_used": 2 } },
    });
    assert!(filter_event_with_platforms(
        "seats",
        &mut seats_gem,
        &allowed,
        Some(&gemini_only),
        Some(&vm_platforms),
    ));
    assert_eq!(seats_gem["seats"], json!({}));
    assert_eq!(seats_gem["codex_seats"], json!({}));
}

#[tokio::test]
async fn pool_share_session_normalizes_pl_aliases_and_data_request_enforce_pl_nl() {
    use async_trait::async_trait;
    use axum::body::Body;
    use http::{Method, Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    use vm2_afo::pool_share::{POOL_SHARE_SECRET_KEY, handle_pool_share, is_pool_share_path};
    use vm2_afo::pool_viewer::{
        POOL_VIEWER_DEFAULT_USER, POOL_VIEWER_ROLE, parse_pool_viewer_restrictions,
    };
    use vm2_panel::app::panel_app;
    use vm2_panel::config::PanelConfig;
    use vm2_panel::state::PanelStateBuilder;
    use vm2_panel::store::{
        MemorySessions, MemorySettings, MemoryUsers, PanelUserRecord, SettingsStore,
    };

    let secret = "pool-share-test-secret-at-least-32-bytes-long";
    let settings = Arc::new(MemorySettings::default());
    settings
        .set(
            POOL_SHARE_SECRET_KEY,
            &json!(secret),
            "2026-01-01T00:00:00Z",
        )
        .await
        .unwrap();

    let users = Arc::new(MemoryUsers::default());
    users.upsert(PanelUserRecord {
        id: "usr_pv_1".into(),
        username: POOL_VIEWER_DEFAULT_USER.into(),
        password_hash: "unused".into(),
        role: POOL_VIEWER_ROLE.into(),
        enabled: true,
        vm_create_quota: 0.0,
    });

    let cfg = PanelConfig {
        api_key: Some("master-key-test".into()),
        ..PanelConfig::default()
    };
    struct ShareOnly(Arc<MemorySettings>);
    #[async_trait]
    impl vm2_panel::ext::PanelExtension for ShareOnly {
        fn owns_path(&self, path: &str) -> bool {
            is_pool_share_path(path)
        }
        async fn pre_admit(
            &self,
            core: &vm2_panel::PanelState,
            meta: &vm2_panel::handlers::RequestMeta,
            req: &mut axum::extract::Request,
        ) -> Option<axum::response::Response> {
            let state = PanelState::new(core.clone(), self.0.clone(), None);
            Some(handle_pool_share(&state, meta, false, std::mem::take(req.body_mut())).await)
        }
    }
    let state = PanelStateBuilder::new(
        cfg,
        settings.clone(),
        users,
        Arc::new(MemorySessions::default()),
    )
    .extension(Arc::new(ShareOnly(settings.clone())))
    .build();
    let app = panel_app(state);

    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    // Share token minted with alias `pl: ["codex"]` and `nl: true`.
    let share_tok = sign_share_token(
        &json!({
            "v": 1,
            "iat": now_s - 5,
            "exp": now_s + 600,
            "by": "admin",
            "n": "nonce-alias-1",
            "m": "panel",
            "pl": ["codex"],
            "nl": true,
        }),
        secret,
    );

    // 1. /api/panel/pool-share/session normalizes `pl: ["codex"]` -> `["openai"]` in signed claims.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/panel/pool-share/session")
                .header("x-pool-share", &share_tok)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let pv_tok = body["data"]["token"].as_str().expect("pool_viewer token");
    let restrictions = parse_pool_viewer_restrictions(pv_tok).unwrap();
    assert!(restrictions.hide_logs);
    let plats = restrictions.platforms.expect("normalized platform set");
    assert!(plats.contains("openai"));
    assert!(!plats.contains("codex"));
    assert!(!plats.contains("claude"));

    // 2. /api/panel/pool-share/data enforces `pl: ["codex"]` and zeroes restricted summaries.
    let data_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/panel/pool-share/data")
                .header("x-pool-share", &share_tok)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(data_res.status(), StatusCode::OK);
    let data_json: Value =
        serde_json::from_slice(&data_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(data_json["data"]["claude"], json!([]));
    assert_eq!(data_json["data"]["gemini"], json!([]));
    assert_eq!(data_json["data"]["summary"]["claude"]["total"], json!(0));
    assert_eq!(data_json["data"]["summary"]["gemini"]["total"], json!(0));

    // 3. /api/panel/pool-share/request rejects nl=true with 403 Forbidden.
    let req_res = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/panel/pool-share/request?id=req_demo_123456")
                .header("x-pool-share", &share_tok)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(req_res.status(), StatusCode::FORBIDDEN);
}
