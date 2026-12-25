use super::*;
use crate::cache::{GatewayCache, GatewayCacheConfig};
use crate::db::build_pg_pool;
use crate::db::test_pg::IsolatedPgSchema;

#[tokio::test]
async fn master_key_and_panel_session_auth_parity() {
    let dir = std::env::temp_dir().join(format!(
        "gw-auth-master-panel-{}-{}",
        std::process::id(),
        current_time_ms()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let sessions_path = dir.join("panel-sessions.json");

    let admin_tok = "kin-panel-admin-secret-token";
    let user_tok = "kin-panel-user-secret-token";
    let expired_tok = "kin-panel-expired-token";
    let now_ms = current_time_ms();
    let sessions_json = serde_json::json!({
        sha256_hex(admin_tok.as_bytes()): { "user": "alice", "role": "admin", "exp": now_ms + 3_600_000 },
        sha256_hex(user_tok.as_bytes()): { "user": "bob", "role": "user", "exp": now_ms + 3_600_000 },
        sha256_hex(expired_tok.as_bytes()): { "user": "charlie", "role": "admin", "exp": now_ms.saturating_sub(1_000) }
    });
    std::fs::write(
        &sessions_path,
        serde_json::to_string(&sessions_json).unwrap(),
    )
    .unwrap();

    let pg = IsolatedPgSchema::open("auth_mp", 4).await;
    let db = if let Some(ref schema) = pg {
        let client = schema.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE users (id TEXT PRIMARY KEY, username TEXT NOT NULL, role TEXT, status TEXT, concurrency INTEGER DEFAULT 0, deleted_at TEXT);
                 INSERT INTO users (id, username, role, status) VALUES ('u_alice', 'alice', 'admin', 'active');
                 INSERT INTO users (id, username, role, status) VALUES ('u_bob', 'bob', 'user', 'active');
                 CREATE TABLE groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                 CREATE TABLE api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency BIGINT, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm BIGINT, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, last_used_at TEXT);
                 CREATE TABLE api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);",
            )
            .await
            .unwrap();
        schema.db()
    } else {
        StoreDatabase::Postgres(
            build_pg_pool("postgresql://vm2api:test@127.0.0.1:1/vm2api", 2).unwrap(),
        )
    };
    let cache = Arc::new(GatewayCache::connect(GatewayCacheConfig::default()).await);
    let auth = GatewayAuthStore::new(
        db,
        cache,
        AuthStoreConfig {
            master_api_key: Some("sk-master-super-secret".to_owned()),
            panel_sessions_file: Some(sessions_path.clone()),
            panel_admin: Some(PanelAdminConfig {
                username: "envadmin".to_owned(),
                password_configured: false,
            }),
            ..AuthStoreConfig::default()
        },
    );

    // 1) Master key constant-time verification (synthetic, zero DB hit)
    let master = auth
        .authenticate_api_key("sk-master-super-secret")
        .await
        .unwrap()
        .expect("master key must authenticate");
    assert_eq!(master.id.as_str(), MASTER_API_KEY_ID);
    assert_eq!(master.role.as_str(), "master");
    assert_eq!(master.status.as_str(), "active");

    // 2) Pure offline checks: legacy file dual-read + F01 resolve_active_panel_session_subject
    let alice_entry = auth
        .lookup_legacy_panel_session_file(&sha256_hex(admin_tok.as_bytes()), now_ms)
        .expect("legacy file lookup must load active hashed entry");
    assert_eq!(alice_entry.user, "alice");
    assert!(
        auth.lookup_legacy_panel_session_file(&sha256_hex(expired_tok.as_bytes()), now_ms)
            .is_none()
    );
    let no_env_admin = PanelAdminConfig {
        username: "admin".to_owned(),
        password_configured: false,
    };
    let live_env_admin = PanelAdminConfig {
        username: "admin".to_owned(),
        password_configured: true,
    };
    // Deleted user (rec=None) fails closed unless matching live env-admin without bound id.
    assert!(resolve_active_panel_session_subject(&alice_entry, None, &live_env_admin).is_none());
    let env_entry = PanelSessionEntry {
        user: "admin".to_owned(),
        role: Some("admin".to_owned()),
        user_id: None,
        buyer: None,
        exp: (now_ms + 60_000) as f64,
    };
    assert!(resolve_active_panel_session_subject(&env_entry, None, &no_env_admin).is_none());
    assert_eq!(
        resolve_active_panel_session_subject(&env_entry, None, &live_env_admin),
        Some(ResolvedPanelSubject {
            user: "admin".to_owned(),
            role: "admin".to_owned(),
        })
    );
    // Bound user_id blocks env-admin fallback AND blocks recreated user with different id.
    let bound_env = PanelSessionEntry {
        user_id: Some(serde_json::json!("u_old")),
        ..env_entry.clone()
    };
    assert!(resolve_active_panel_session_subject(&bound_env, None, &live_env_admin).is_none());
    let recreated = PanelUserRow {
        id: "u_new".to_owned(),
        role: Some("admin".to_owned()),
        status: Some("active".to_owned()),
    };
    assert!(
        resolve_active_panel_session_subject(&bound_env, Some(&recreated), &live_env_admin)
            .is_none()
    );
    // Disabled DB user is rejected even when username matches configured env-admin.
    let disabled_admin = PanelUserRow {
        id: "u_admin".to_owned(),
        role: Some("admin".to_owned()),
        status: Some("disabled".to_owned()),
    };
    assert!(
        resolve_active_panel_session_subject(&env_entry, Some(&disabled_admin), &live_env_admin)
            .is_none()
    );
    // Authoritative DB role overrides stale session role (demoted admin -> user).
    let demoted = PanelUserRow {
        id: "u_alice".to_owned(),
        role: Some("user".to_owned()),
        status: Some("active".to_owned()),
    };
    assert_eq!(
        resolve_active_panel_session_subject(&alice_entry, Some(&demoted), &no_env_admin),
        Some(ResolvedPanelSubject {
            user: "alice".to_owned(),
            role: "user".to_owned(),
        })
    );
    // buyer.id acts as bound_id when user_id is absent.
    let buyer_entry = PanelSessionEntry {
        user: "bob".to_owned(),
        role: Some("user".to_owned()),
        user_id: None,
        buyer: Some(serde_json::json!({ "id": "u_bob_old" })),
        exp: (now_ms + 60_000) as f64,
    };
    let bob_recreated = PanelUserRow {
        id: "u_bob_new".to_owned(),
        role: Some("user".to_owned()),
        status: Some("active".to_owned()),
    };
    assert!(
        resolve_active_panel_session_subject(&buyer_entry, Some(&bob_recreated), &no_env_admin)
            .is_none()
    );

    // 3) Full async authenticate_api_key against live PG (when VM2API_TEST_PG_URL is set)
    if pg.is_some() {
        let panel_admin = auth
            .authenticate_api_key(admin_tok)
            .await
            .unwrap()
            .expect("admin panel token must authenticate");
        assert_eq!(panel_admin.id.as_str(), "__panel:alice__");
        assert_eq!(panel_admin.role.as_str(), "master");
        assert_eq!(panel_admin.owner_id.as_deref(), Some("alice"));

        let panel_user = auth
            .authenticate_api_key(user_tok)
            .await
            .unwrap()
            .expect("user panel token must authenticate");
        assert_eq!(panel_user.id.as_str(), "__panel:bob__");
        assert_eq!(panel_user.role.as_str(), "panel_user");

        assert!(
            auth.verify_panel_session(expired_tok, now_ms)
                .await
                .is_none()
        );
        assert!(
            auth.authenticate_api_key("sk-wrong-key")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            auth.authenticate_api_key(expired_tok)
                .await
                .unwrap()
                .is_none()
        );

        auth.record_billing_delta(BillingDelta {
            api_key_id: panel_admin.id.clone(),
            requests: 1,
            cost_usd: 1.0,
            ..BillingDelta::default()
        })
        .await
        .unwrap();
    }

    // 4) Synthetic keys must never enqueue billing deltas into api_keys table
    auth.record_billing_delta(BillingDelta {
        api_key_id: master.id.clone(),
        requests: 1,
        cost_usd: 1.0,
        ..BillingDelta::default()
    })
    .await
    .unwrap();
    assert_eq!(auth.pending_billing_count(), 0);

    if let Some(schema) = pg {
        schema.cleanup().await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}
