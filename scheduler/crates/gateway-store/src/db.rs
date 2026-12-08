use crate::config::{
    DEFAULT_PG_CONNECT_TIMEOUT_MS, DEFAULT_PG_POOL_MAX, DbBackend, MAX_PG_POOL_MAX,
    MIN_PG_POOL_MAX, StoreConfig,
};
use crate::error::StoreError;
pub use deadpool_postgres::Pool as PgPool;
use deadpool_postgres::{Manager, ManagerConfig, RecyclingMethod, Runtime, Timeouts};
use std::time::Duration;

const DEFAULT_PG_WAIT_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_PG_RECYCLE_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_PG_KEEPALIVE_IDLE_SECS: u64 = 30;
const DEFAULT_PG_APPLICATION_NAME: &str = "vm2api-gateway";

/// Production PostgreSQL 18 pool and TCP keepalive tuning options.
#[derive(Clone, Debug)]
pub struct PgPoolOptions {
    pub max_size: usize,
    pub connect_timeout: Duration,
    pub wait_timeout: Duration,
    pub create_timeout: Duration,
    pub recycle_timeout: Duration,
    pub keepalives: bool,
    pub keepalives_idle: Duration,
    pub application_name: String,
}

impl Default for PgPoolOptions {
    fn default() -> Self {
        Self {
            max_size: DEFAULT_PG_POOL_MAX,
            connect_timeout: Duration::from_millis(DEFAULT_PG_CONNECT_TIMEOUT_MS),
            wait_timeout: Duration::from_millis(DEFAULT_PG_WAIT_TIMEOUT_MS),
            create_timeout: Duration::from_millis(DEFAULT_PG_CONNECT_TIMEOUT_MS),
            recycle_timeout: Duration::from_millis(DEFAULT_PG_RECYCLE_TIMEOUT_MS),
            keepalives: true,
            keepalives_idle: Duration::from_secs(DEFAULT_PG_KEEPALIVE_IDLE_SECS),
            application_name: DEFAULT_PG_APPLICATION_NAME.to_string(),
        }
    }
}

impl PgPoolOptions {
    pub fn from_store_config(config: &StoreConfig) -> Self {
        let connect_timeout =
            Duration::from_millis(config.pg_connect_timeout_ms.clamp(1_000, 120_000));
        Self {
            max_size: config.pg_pool_max.clamp(MIN_PG_POOL_MAX, MAX_PG_POOL_MAX),
            connect_timeout,
            create_timeout: connect_timeout,
            ..Self::default()
        }
    }
}

/// Parse a PostgreSQL URL into a `tokio_postgres::Config` hardened with connect timeout,
/// TCP keepalive, and `application_name`.
pub fn configure_pg_client_config(
    database_url: &str,
    opts: &PgPoolOptions,
) -> Result<tokio_postgres::Config, StoreError> {
    let mut pg_cfg: tokio_postgres::Config = database_url
        .parse()
        .map_err(|e| StoreError::Config(format!("invalid postgres database_url: {e}")))?;
    pg_cfg.connect_timeout(opts.connect_timeout);
    pg_cfg.keepalives(opts.keepalives);
    pg_cfg.keepalives_idle(opts.keepalives_idle);
    if !opts.application_name.is_empty() {
        pg_cfg.application_name(&opts.application_name);
    }
    Ok(pg_cfg)
}

/// Build a production-hardened `deadpool-postgres` connection pool with connect/wait/create/recycle
/// timeouts, TCP keepalives, `application_name`, and `RecyclingMethod::Fast`.
pub fn build_pg_pool_with_options(
    database_url: &str,
    opts: &PgPoolOptions,
) -> Result<PgPool, StoreError> {
    let pg_cfg = configure_pg_client_config(database_url, opts)?;
    let mgr_cfg = ManagerConfig {
        recycling_method: RecyclingMethod::Fast,
    };
    let mgr = Manager::from_config(pg_cfg, tokio_postgres::NoTls, mgr_cfg);
    PgPool::builder(mgr)
        .max_size(opts.max_size.clamp(2, MAX_PG_POOL_MAX))
        .timeouts(Timeouts {
            wait: Some(opts.wait_timeout),
            create: Some(opts.create_timeout),
            recycle: Some(opts.recycle_timeout),
        })
        .runtime(Runtime::Tokio1)
        .build()
        .map_err(|e| StoreError::Database(format!("failed to create postgres pool: {e}")))
}

/// Build a `deadpool-postgres` connection pool from a PostgreSQL connection URL.
pub fn build_pg_pool(database_url: &str, max_size: usize) -> Result<PgPool, StoreError> {
    let opts = PgPoolOptions {
        max_size: max_size.max(2),
        ..PgPoolOptions::default()
    };
    build_pg_pool_with_options(database_url, &opts)
}

/// Unified PostgreSQL 18 database handle shared by `AuthStore`, `LogSink`,
/// `RuntimeViewStore`, `RiskSnapshotStore`, `GatewayObservabilityStore`, and `SchedulerPersistenceStore`.
#[derive(Clone)]
pub enum StoreDatabase {
    Postgres(PgPool),
}

impl StoreDatabase {
    pub fn open(config: &StoreConfig) -> Result<Self, StoreError> {
        match config.db_driver {
            DbBackend::Postgres => {
                let url = config
                    .database_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                    .ok_or_else(|| {
                        StoreError::Config(
                            "StoreConfig.db_driver=postgres requires database_url".to_string(),
                        )
                    })?;
                let opts = PgPoolOptions::from_store_config(config);
                Ok(Self::Postgres(build_pg_pool_with_options(url, &opts)?))
            }
        }
    }

    pub fn backend(&self) -> DbBackend {
        match self {
            Self::Postgres(_) => DbBackend::Postgres,
        }
    }

    pub fn pool(&self) -> &PgPool {
        match self {
            Self::Postgres(pool) => pool,
        }
    }

    pub fn pg_pool_status(&self) -> Option<(usize, usize)> {
        let st = self.pool().status();
        Some((st.size, st.available))
    }

    pub fn as_postgres(&self) -> Option<&PgPool> {
        Some(self.pool())
    }
}

#[cfg(test)]
pub(crate) mod test_pg {
    use super::*;

    pub(crate) fn test_pg_url() -> Option<String> {
        ["TEST_PG_URL", "VM2API_TEST_PG_URL"]
            .into_iter()
            .find_map(|k| {
                std::env::var(k)
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            })
    }

    pub(crate) fn with_search_path(base_url: &str, schema: &str) -> String {
        let sep = if base_url.contains('?') { '&' } else { '?' };
        format!("{base_url}{sep}options=-csearch_path%3D{schema}")
    }

    pub(crate) struct IsolatedPgSchema {
        base_url: String,
        schema: String,
        pub url: String,
        pub pool: PgPool,
    }

    impl IsolatedPgSchema {
        pub(crate) async fn open(tag: &str, max_conns: usize) -> Option<Self> {
            let base_url = test_pg_url()?;
            let clean_tag: String = tag
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(16)
                .collect();
            let suffix = uuid::Uuid::new_v4().simple().to_string();
            let schema = format!("t_{clean_tag}_{}", &suffix[..12]);
            let admin_pool = build_pg_pool(&base_url, 2).expect("build admin pg pool");
            let client = admin_pool.get().await.expect("connect admin pg");
            client
                .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
                .await
                .expect("create isolated test schema");
            drop(client);
            drop(admin_pool);

            let url = with_search_path(&base_url, &schema);
            let pool = build_pg_pool(&url, max_conns.max(2)).expect("build schema pg pool");
            Some(Self {
                base_url,
                schema,
                url,
                pool,
            })
        }

        pub(crate) fn db(&self) -> StoreDatabase {
            StoreDatabase::Postgres(self.pool.clone())
        }

        pub(crate) async fn cleanup(self) {
            self.pool.close();
            if let Ok(admin_pool) = build_pg_pool(&self.base_url, 2) {
                if let Ok(client) = admin_pool.get().await {
                    let _ = client
                        .batch_execute(&format!(
                            "DROP SCHEMA IF EXISTS \"{}\" CASCADE",
                            self.schema
                        ))
                        .await;
                }
            }
        }
    }
}
