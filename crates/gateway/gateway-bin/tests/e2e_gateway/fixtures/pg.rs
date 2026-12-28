use gateway_store::{PgPool, build_pg_pool, hmac_sha256_hex, resolve_api_key_hash_secret};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

// Startup loads sticky routes and credential health together. The minimal PG
// fixtures need the same penalty columns as the deployed scheduler schema.
pub(crate) const SCHEDULER_HEALTH_SCHEMA: &str = concat!(
    include_str!("../../../../../../migrations/034_credential_health_states.sql"),
    include_str!("../../../../../../migrations/043_codex_slot_revision.sql"),
    include_str!("../../../../../../migrations/046_codex_grant.sql"),
    include_str!("../../../../../../migrations/047_codex_penalty_grant.sql"),
    include_str!("../../../../../../migrations/048_codex_health_grant.sql"),
    include_str!("../../../../../../migrations/055_codex_drain_order.sql"),
);

use gateway_store::test_pg_url;

pub(crate) struct TestPg {
    base_url: String,
    pub(crate) schema: String,
    pub(crate) url: String,
    pub(crate) pool: PgPool,
    /// Set when the database is this test's own: the address to drop it from.
    server_url: Option<String>,
}

impl TestPg {
    pub(crate) async fn open(tag: &str) -> Option<Self> {
        Some(Self::open_at(test_pg_url()?, tag).await)
    }

    /// A database of its own. NOTIFY reaches every listener in a database, whatever its schema, so
    /// a gateway in the shared one also reloads for the writes of all tests running beside it.
    pub(crate) async fn open_own_database(tag: &str) -> Option<Self> {
        let server_url = test_pg_url()?;
        let name = Self::unique_name(tag);
        let admin = build_pg_pool(&server_url, 2).expect("build admin pg pool");
        let client = admin.get().await.expect("connect admin pg");
        client
            .batch_execute(&format!("CREATE DATABASE \"{name}\""))
            .await
            .expect("create isolated e2e database");
        drop(client);
        admin.close();
        let mut own = url::Url::parse(&server_url).expect("VM2API_TEST_PG_URL is a URL");
        own.set_path(&name);
        let mut pg = Self::open_at(own.into(), tag).await;
        pg.server_url = Some(server_url);
        Some(pg)
    }

    fn unique_name(tag: &str) -> String {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let clean: String = tag
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(14)
            .collect();
        format!(
            "e2e_{clean}_{}_{}_{n}",
            std::process::id(),
            nanos % 1_000_000
        )
    }

    async fn open_at(base_url: String, tag: &str) -> Self {
        let schema = Self::unique_name(tag);
        let admin = build_pg_pool(&base_url, 2).expect("build admin pg pool");
        let client = admin.get().await.expect("connect admin pg");
        client
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create isolated e2e schema");
        drop(client);
        admin.close();

        let sep = if base_url.contains('?') { '&' } else { '?' };
        let url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        let pool = build_pg_pool(&url, 2).expect("build e2e test pg pool");
        Self {
            base_url,
            schema,
            url,
            pool,
            server_url: None,
        }
    }

    pub(crate) async fn cleanup(self) {
        self.pool.close();
        let (admin_url, sql) = match &self.server_url {
            Some(server_url) => {
                let own = url::Url::parse(&self.base_url).expect("own database URL");
                let name = own.path().trim_start_matches('/');
                (
                    server_url,
                    format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"),
                )
            }
            None => (
                &self.base_url,
                format!("DROP SCHEMA IF EXISTS \"{}\" CASCADE", self.schema),
            ),
        };
        if let Ok(admin) = build_pg_pool(admin_url, 2) {
            if let Ok(client) = admin.get().await {
                let _ = client.batch_execute(&sql).await;
            }
            admin.close();
        }
    }
}

pub(crate) async fn seed_e2e_pg(pool: &PgPool, raw_api_key: &str, upstream_base_url: &str) {
    let secret = resolve_api_key_hash_secret(None);
    let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_api_key.as_bytes());
    let client = pool.get().await.expect("get pg client for e2e seed");
    client
        .batch_execute(
            r#"
            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at TEXT
            );
            CREATE TABLE IF NOT EXISTS users (
                id TEXT PRIMARY KEY,
                email TEXT NOT NULL,
                username TEXT NOT NULL,
                password_hash TEXT NOT NULL DEFAULT '',
                role TEXT NOT NULL DEFAULT 'user',
                status TEXT NOT NULL DEFAULT 'active',
                concurrency INTEGER NOT NULL DEFAULT 0,
                deleted_at TEXT
            );
            CREATE TABLE IF NOT EXISTS groups (
                id BIGINT PRIMARY KEY,
                name TEXT NOT NULL,
                rate_multiplier DOUBLE PRECISION NOT NULL DEFAULT 1.0,
                deleted_at TEXT
            );
            INSERT INTO groups (id, name, rate_multiplier) VALUES (1, 'coding', 1.0)
            ON CONFLICT (id) DO NOTHING;
            CREATE TABLE IF NOT EXISTS api_keys (
                id TEXT PRIMARY KEY,
                name TEXT,
                key TEXT UNIQUE NOT NULL,
                status TEXT DEFAULT 'active',
                max_concurrency INTEGER DEFAULT 4,
                quota_requests BIGINT DEFAULT 0,
                quota_requests_used BIGINT DEFAULT 0,
                rpm INTEGER DEFAULT 0,
                expires_at TEXT,
                created_at TEXT,
                updated_at TEXT,
                last_used_at TEXT,
                requests BIGINT DEFAULT 0,
                tokens_in BIGINT DEFAULT 0,
                tokens_out BIGINT DEFAULT 0,
                key_hash TEXT,
                cache_read_tokens BIGINT DEFAULT 0,
                cache_creation_tokens BIGINT DEFAULT 0,
                category TEXT NOT NULL DEFAULT 'oauth',
                user_id TEXT,
                group_id BIGINT DEFAULT 1,
                quota DOUBLE PRECISION NOT NULL DEFAULT 0,
                quota_used DOUBLE PRECISION NOT NULL DEFAULT 0,
                rate_limit_5h DOUBLE PRECISION NOT NULL DEFAULT 0,
                rate_limit_1d DOUBLE PRECISION NOT NULL DEFAULT 0,
                rate_limit_7d DOUBLE PRECISION NOT NULL DEFAULT 0,
                usage_5h DOUBLE PRECISION NOT NULL DEFAULT 0,
                usage_1d DOUBLE PRECISION NOT NULL DEFAULT 0,
                usage_7d DOUBLE PRECISION NOT NULL DEFAULT 0,
                window_5h_start TEXT,
                window_1d_start TEXT,
                window_7d_start TEXT,
                deleted_at TEXT,
                group_type TEXT NOT NULL DEFAULT 'all',
                allowed_vms TEXT NOT NULL DEFAULT '[]',
                vm_pool_id TEXT,
                allowed_models TEXT NOT NULL DEFAULT '[]',
                owner_id TEXT,
                permission_tier TEXT NOT NULL DEFAULT 'platform',
                default_pool_id TEXT,
                pool_binding_mode TEXT NOT NULL DEFAULT 'legacy_scope',
                allowed_endpoints TEXT NOT NULL DEFAULT '[]',
                allowed_gemini_envs TEXT NOT NULL DEFAULT '[]',
                api_endpoint_id TEXT,
                key_prefix TEXT,
                key_suffix TEXT
            );
            CREATE TABLE IF NOT EXISTS api_key_pool_bindings (
                api_key_id TEXT NOT NULL,
                pool_id TEXT NOT NULL,
                is_default INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (api_key_id, pool_id)
            );
            CREATE TABLE IF NOT EXISTS api_endpoints (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL DEFAULT '',
                disabled INTEGER NOT NULL DEFAULT 0,
                prefix TEXT,
                base_url TEXT NOT NULL,
                headers_json TEXT,
                disable_cooling INTEGER NOT NULL DEFAULT 0,
                priority INTEGER NOT NULL DEFAULT 0,
                protocol TEXT NOT NULL DEFAULT 'anthropic',
                body_policy TEXT NOT NULL DEFAULT 'caller',
                created_at TEXT
            );
            CREATE TABLE IF NOT EXISTS api_endpoint_keys (
                id TEXT PRIMARY KEY,
                endpoint_id TEXT NOT NULL,
                api_key TEXT NOT NULL,
                proxy_url TEXT,
                disabled INTEGER NOT NULL DEFAULT 0,
                cooldown_until TEXT,
                created_at TEXT
            );
            CREATE TABLE IF NOT EXISTS vm_daily_session_creations (
                platform TEXT NOT NULL,
                account_key TEXT NOT NULL,
                day_key TEXT NOT NULL,
                session_id TEXT NOT NULL,
                vm_id TEXT NOT NULL,
                created_at BIGINT NOT NULL,
                PRIMARY KEY (platform, account_key, day_key, session_id)
            );
            CREATE TABLE IF NOT EXISTS scheduler_sticky_bindings (
                scope_kind TEXT NOT NULL,
                pool_id TEXT NOT NULL,
                model_family TEXT NOT NULL,
                identity_id TEXT NOT NULL,
                node_type TEXT NOT NULL,
                node_id TEXT NOT NULL,
                machine_id TEXT,
                stood_in INTEGER NOT NULL DEFAULT 0,
                bound_at_ms BIGINT NOT NULL,
                last_seen_ms BIGINT NOT NULL,
                expires_at_ms BIGINT NOT NULL,
                hits BIGINT NOT NULL DEFAULT 1,
                generation BIGINT NOT NULL DEFAULT 1,
                PRIMARY KEY (scope_kind, pool_id, model_family, identity_id)
            );
            CREATE TABLE IF NOT EXISTS scheduler_node_penalties (
                node_type TEXT NOT NULL,
                node_id TEXT NOT NULL,
                model_scope TEXT NOT NULL,
                reason TEXT NOT NULL,
                cooldown_until_ms BIGINT NOT NULL,
                ladder_step INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT,
                PRIMARY KEY (node_type, node_id, model_scope)
            );
            CREATE TABLE IF NOT EXISTS api_endpoint_models (
                id TEXT PRIMARY KEY,
                endpoint_id TEXT NOT NULL,
                sort INTEGER NOT NULL DEFAULT 0,
                upstream_name TEXT NOT NULL,
                alias TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS usage_logs (
                id TEXT PRIMARY KEY,
                request_id TEXT UNIQUE,
                created_at TEXT NOT NULL,
                log_mode TEXT,
                method TEXT,
                path TEXT,
                protocol TEXT,
                model TEXT,
                stream INTEGER,
                status INTEGER,
                duration_ms BIGINT,
                api_key_kind TEXT,
                api_key_id TEXT,
                vm_id TEXT,
                account_id TEXT,
                workspace TEXT,
                input_tokens BIGINT,
                output_tokens BIGINT,
                error_code TEXT,
                error_message TEXT,
                user_agent TEXT,
                ip_address TEXT,
                api_key_presented TEXT,
                has_tools INTEGER,
                via TEXT,
                cache_read_tokens BIGINT,
                cache_creation_tokens BIGINT,
                cache_creation_5m_tokens BIGINT,
                cache_creation_1h_tokens BIGINT,
                requested_model TEXT,
                upstream_model TEXT,
                model_mismatch INTEGER,
                first_token_ms BIGINT,
                first_byte_ms BIGINT,
                generation_ms BIGINT,
                stop_reason TEXT,
                attempt_count INTEGER,
                final_state TEXT,
                final_account_id TEXT,
                usage_account_id TEXT,
                input_cost DOUBLE PRECISION,
                output_cost DOUBLE PRECISION,
                cache_read_cost DOUBLE PRECISION,
                cache_creation_cost DOUBLE PRECISION,
                web_search_requests INTEGER,
                web_search_cost DOUBLE PRECISION,
                total_cost DOUBLE PRECISION,
                pricing_model TEXT,
                price_source TEXT,
                price_version TEXT,
                user_id TEXT,
                group_id BIGINT,
                actual_cost DOUBLE PRECISION,
                rate_multiplier DOUBLE PRECISION,
                service_tier TEXT,
                upstream_service_tier TEXT,
                speed TEXT,
                long_context INTEGER,
                session_id TEXT,
                outbound_session_id TEXT,
                scheduler_session_id TEXT,
                reasoning_effort TEXT,
                actual_reasoning_effort TEXT,
                inbound_device_id TEXT,
                upstream_status INTEGER,
                upstream_400_message TEXT,
                intercept TEXT,
                jev_state TEXT,
                vm_owner_user_id TEXT,
                image_model TEXT,
                image_usage TEXT,
                image_billing_snapshot JSONB,
                image_input_tokens BIGINT,
                image_output_tokens BIGINT,
                image_cost DOUBLE PRECISION,
                advisor_usage TEXT,
                advisor_cost DOUBLE PRECISION,
                upstream_type TEXT,
                error_details TEXT
            );
            CREATE TABLE IF NOT EXISTS request_attempts (
                id BIGSERIAL PRIMARY KEY,
                request_id TEXT NOT NULL,
                attempt_no INTEGER NOT NULL,
                vm_id TEXT,
                account_id TEXT,
                model TEXT,
                selection_reason TEXT,
                selection_notes_json TEXT,
                started_at TEXT NOT NULL,
                completed_at TEXT,
                upstream_status INTEGER,
                error_scope TEXT,
                action TEXT,
                cooldown_until BIGINT,
                downstream_committed INTEGER NOT NULL DEFAULT 0,
                terminal_state TEXT,
                usage_json TEXT,
                wait_ms BIGINT,
                ttft_ms BIGINT,
                latency_ms BIGINT,
                queue_wait_ms BIGINT,
                scheduling_ms BIGINT,
                error_code TEXT,
                upstream_type TEXT,
                error_details_json TEXT,
                hop_request_id TEXT,
                provider_run_id TEXT,
                provider_turn_id TEXT,
                provider_attempt_id BIGINT,
                provider_request_id TEXT,
                UNIQUE(request_id, attempt_no)
            );
            CREATE TABLE IF NOT EXISTS request_log_debug (
                request_id TEXT PRIMARY KEY,
                ts TEXT NOT NULL,
                record_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS refusal_guards (
                fingerprint TEXT PRIMARY KEY,
                model TEXT NOT NULL DEFAULT '',
                first_seen_at TEXT NOT NULL,
                last_seen_at TEXT NOT NULL,
                hit_count BIGINT NOT NULL DEFAULT 0,
                source_request_id TEXT,
                error_message TEXT,
                preview TEXT,
                expires_at TEXT,
                signature TEXT,
                chunk_signatures TEXT
            );
            CREATE TABLE IF NOT EXISTS risk_dynamic_rules (
                rule_id TEXT PRIMARY KEY,
                category TEXT NOT NULL,
                source_kind TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'shadow',
                phrases_json TEXT NOT NULL,
                confidence DOUBLE PRECISION NOT NULL DEFAULT 0.0,
                distinct_principals INTEGER NOT NULL DEFAULT 1,
                principal_hashes_json TEXT NOT NULL DEFAULT '[]',
                source_request_id TEXT,
                upstream_error_preview TEXT,
                sample_preview TEXT,
                hit_count BIGINT NOT NULL DEFAULT 0,
                shadow_hit_count BIGINT NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                promoted_at TEXT,
                expires_at TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_risk_dynamic_rules_status_expires
                ON risk_dynamic_rules (status, expires_at);
            CREATE TABLE IF NOT EXISTS refusal_device_blocks (
                device_id TEXT PRIMARY KEY,
                first_seen_at TEXT NOT NULL,
                last_seen_at TEXT NOT NULL,
                hit_count BIGINT NOT NULL DEFAULT 0,
                source_request_id TEXT,
                fingerprint TEXT,
                reason TEXT,
                subject_kind TEXT NOT NULL DEFAULT 'device',
                identity_value TEXT,
                session_id TEXT,
                violations INTEGER NOT NULL DEFAULT 1,
                expires_at TEXT
            );
            CREATE TABLE IF NOT EXISTS risk_device_aliases (
                alias_key TEXT PRIMARY KEY,
                device_key TEXT NOT NULL REFERENCES refusal_device_blocks(device_id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS policy_device_cooldowns (
                device_id TEXT PRIMARY KEY,
                first_seen_at TEXT NOT NULL,
                last_seen_at TEXT NOT NULL,
                cooldown_expires_at TEXT NOT NULL,
                hit_count BIGINT NOT NULL DEFAULT 0,
                strike_count BIGINT NOT NULL DEFAULT 0,
                distinct_fingerprints TEXT NOT NULL DEFAULT '[]',
                last_category TEXT,
                last_reason TEXT
            );
            CREATE TABLE IF NOT EXISTS refusal_session_blocks (
                session_id TEXT PRIMARY KEY,
                first_seen_at TEXT NOT NULL,
                last_seen_at TEXT NOT NULL,
                hit_count BIGINT NOT NULL DEFAULT 0,
                source_request_id TEXT,
                account_id TEXT,
                model TEXT,
                preview TEXT,
                reason TEXT
            );
            "#,
        )
        .await
        .expect("seed pg e2e schema");
    client.batch_execute(SCHEDULER_HEALTH_SCHEMA).await.unwrap();
    client
        .batch_execute(include_str!(
            "../../../../../../migrations/057_request_quota_holds.sql"
        ))
        .await
        .expect("seed request quota holds");
    client
        .batch_execute(include_str!(
            "../../../../../../migrations/063_request_recovery.sql"
        ))
        .await
        .expect("seed request recovery");
    client
        .batch_execute(include_str!(
            "../../../../../../migrations/064_execution_board_epochs.sql"
        ))
        .await
        .expect("seed execution board epochs");
    client
        .batch_execute(include_str!(
            "../../../../../../migrations/066_api_endpoint_max_concurrency.sql"
        ))
        .await
        .expect("seed api endpoint max concurrency");
    client
        .batch_execute(include_str!(
            "../../../../../../migrations/067_request_commit_order.sql"
        ))
        .await
        .expect("seed request commit order");
    client
        .execute(
            "INSERT INTO api_keys (id, name, key, key_hash, status, max_concurrency, group_id) VALUES ($1, 'e2e', $2, $3, 'active', 4, 1)",
            &[&"ak_e2e_1", &"sk-e2e-redacted", &key_hash],
        )
        .await
        .expect("seed api_keys");
    client
        .execute(
            "INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default) VALUES ('ak_e2e_1', '__virtual_claude__', 1)",
            &[],
        )
        .await
        .expect("seed api_key_pool_bindings");
    client
        .execute(
            "INSERT INTO api_endpoints (id, name, disabled, base_url, protocol, body_policy) VALUES ('ep1', 'Mock Anthropic', 0, $1, 'anthropic', 'caller')",
            &[&upstream_base_url],
        )
        .await
        .expect("seed api_endpoints");
    client
        .execute(
            "INSERT INTO api_endpoint_keys (id, endpoint_id, api_key, disabled) VALUES ('epk1', 'ep1', 'sk-ant-upstream', 0)",
            &[],
        )
        .await
        .expect("seed api_endpoint_keys");
}
