//! Functional parity tests for the migrated `claudeify` pure-Rust control plane (Groups A–E):
//! - Group A: `pool_viewer` / `gemini_viewer` ACLs, `kin-panel-ro-` domain-separated session hash,
//!   `kin-panel-pv.` stateless token, `/pool-share` `ps1.` HMAC parity with `settings['pool_share.secret']`.
//! - Group B: `slot_archive` redaction, `slot_judge` classification + breaker, `slot_reconciler`
//!   `A2_full: false` safety gate, `retired_for` proxy reservation & `lifecycle_locked`.
//! - Group D: `reset_priority` defaults to `false` when omitted.
//! - Group E: `afo_key_meta` CRUD + archive + buyer fail-closed + `aggregate_catalog_with_endpoints`.

use serde_json::json;
use std::sync::Arc;
use vm2_panel::acl::{PanelRole, authorize_panel_route, normalize_panel_role};
use vm2_panel::afo_key_meta::{
    AfoKeyMetaStore, afo_buyer_owner_id, attach_afo_key_meta, parse_afo_key_meta_input,
    reconcile_afo_format_category,
};
use vm2_panel::handlers::slots::ops::aggregate_catalog_with_endpoints;
use vm2_panel::pool_share::{ShareVerifyResult, sign_share_token, verify_share_token};
use vm2_panel::pool_viewer::{
    derive_pool_viewer_key, sign_pool_viewer_token, verify_pool_viewer_token,
};
use vm2_panel::security::{
    READ_ONLY_PANEL_TOKEN_PREFIX, STATELESS_PANEL_TOKEN_PREFIX, hash_key, is_read_only_panel_role,
    panel_session_key,
};
use vm2_panel::slot_archive::{is_quarantined, is_retiring, lifecycle_view};
use vm2_panel::slot_judge::classify_slot;
use vm2_panel::slot_reconciler::class_limits;
use vm2_panel::store::MemorySettings;

#[test]
fn group_a_roles_and_acl_matrix() {
    assert_eq!(normalize_panel_role(Some("super")), PanelRole::Super);
    assert_eq!(normalize_panel_role(Some("admin")), PanelRole::Admin);
    assert_eq!(
        normalize_panel_role(Some("pool_viewer")),
        PanelRole::PoolViewer
    );
    assert_eq!(
        normalize_panel_role(Some("gemini_viewer")),
        PanelRole::GeminiViewer
    );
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
    let allocated = pool.allocate_for_vm("vm-new", None, false).unwrap();
    assert_eq!(
        allocated.get("id").and_then(|v| v.as_str()),
        Some("px-free"),
        "retired_for proxy must never be auto-allocated"
    );
}

#[test]
fn group_d_reset_priority_defaults_false_when_omitted() {
    let norm = vm2_core::routing::normalize::normalize_pool_routing(Some(&json!({})));
    assert_eq!(norm["reset_priority"], json!(false));

    let norm_on = vm2_core::routing::normalize::normalize_pool_routing(Some(
        &json!({ "reset_priority": true }),
    ));
    assert_eq!(norm_on["reset_priority"], json!(true));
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
    let saved = store.set("key-1", &meta).await.unwrap();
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
    store.archive("key-1").await;
    assert!(store.get("key-1").await.is_none());
    let with_arch = store.get_all_map(true).await;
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
