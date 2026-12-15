//! Database handle of the vm2 control-plane repositories.
//!
//! vm2api runs one PostgreSQL pool per process: the `deadpool_postgres::Pool` that
//! `gateway_store::GatewayStore` builds from `StoreConfig` (`StoreDatabase::Postgres`). This
//! crate never builds a pool of its own. The only DDL it runs is the schema migration set
//! (`src/lib/db/pg/pg-migrations/`, see [`crate::migrations`]), over one unpooled session from
//! [`connect_direct`] so the advisory lock and `CREATE INDEX CONCURRENTLY` stay on one connection.
//!
//! [`Db`] is a thin, cheap-to-clone wrapper around that shared pool. The four [`PoolRole`]s the
//! repositories were written against (hot / log / write / heavy) are kept as call-site labels so
//! every repository keeps its original shape, but all of them borrow from the same pool.

use crate::error::{Result, StoreError};
use deadpool_postgres::{Object, Pool};
use gateway_store::{
    GatewayStore, PgMakeTlsConnect, PgPoolOptions, StoreConfig, StoreDatabase, parse_pg_connection,
};
use serde::Serialize;
use std::time::Instant;

/// Which kind of work a query is (label only: every role uses the shared gateway pool).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PoolRole {
    Hot,
    Log,
    Write,
    Heavy,
}

/// Shared-pool counters (`getPgPoolStats`).
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct PoolStats {
    pub total: usize,
    pub idle: usize,
    pub waiting: usize,
    pub active: usize,
    pub max: usize,
}

/// Health probe result (`probePgPool`).
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Health {
    pub ok: bool,
    #[serde(rename = "latencyMs")]
    pub latency_ms: Option<f64>,
    pub error: Option<String>,
}

/// Shared database handle: borrows the gateway-store pool (zero extra connections).
#[derive(Clone)]
pub struct Db {
    pool: Pool,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = self.pool.status();
        f.debug_struct("Db")
            .field("shared_pool_max", &s.max_size)
            .finish()
    }
}

impl Db {
    /// Wrap an existing pool (the gateway-store pool; never a freshly built one).
    pub fn from_pool(pool: Pool) -> Db {
        Db { pool }
    }

    /// Borrow the pool of `GatewayStore::db`.
    pub fn from_store_database(db: &StoreDatabase) -> Db {
        Db::from_pool(db.pool().clone())
    }

    /// Borrow the pool of a wired `GatewayStore`.
    pub fn from_gateway(store: &GatewayStore) -> Db {
        Db::from_store_database(&store.db)
    }

    /// The shared pool (any role).
    pub fn pool(&self, _role: PoolRole) -> &Pool {
        &self.pool
    }

    /// The shared pool as a `StoreDatabase` (for gateway-store helpers such as NOTIFY publishing).
    pub fn store_database(&self) -> StoreDatabase {
        StoreDatabase::Postgres(self.pool.clone())
    }

    pub async fn get(&self, _role: PoolRole) -> Result<Object> {
        Ok(self.pool.get().await?)
    }

    /// Request-path reads.
    pub async fn hot(&self) -> Result<Object> {
        self.get(PoolRole::Hot).await
    }
    /// Batched log writes.
    pub async fn log(&self) -> Result<Object> {
        self.get(PoolRole::Log).await
    }
    /// Business writes (risk writer, panel writes).
    pub async fn write(&self) -> Result<Object> {
        self.get(PoolRole::Write).await
    }
    /// Panel lists, exports, maintenance.
    pub async fn heavy(&self) -> Result<Object> {
        self.get(PoolRole::Heavy).await
    }

    /// `probePgPool`.
    pub async fn probe(&self) -> Health {
        let started = Instant::now();
        let res: Result<()> = async {
            let c = self.hot().await?;
            c.simple_query("SELECT 1 AS ok").await?;
            Ok(())
        }
        .await;
        match res {
            Ok(()) => {
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                Health {
                    ok: true,
                    latency_ms: Some((ms * 1000.0).round() / 1000.0),
                    error: None,
                }
            }
            Err(e) => Health {
                ok: false,
                latency_ms: None,
                error: Some(e.to_string()),
            },
        }
    }

    /// `getPgPoolStats` of the shared pool.
    pub fn stats(&self) -> PoolStats {
        let s = self.pool.status();
        PoolStats {
            total: s.size,
            idle: s.available,
            waiting: s.waiting,
            active: s.size.saturating_sub(s.available),
            max: s.max_size,
        }
    }
}

/// One unpooled PostgreSQL session built from the same URL / TLS / timeout settings as the
/// `GatewayStore` pool (`StoreConfig.database_url`, `sslmode`, `sslrootcert`, connect timeout,
/// keepalive, `application_name`). Session-scoped state (advisory locks, `SET lock_timeout`,
/// `CREATE INDEX CONCURRENTLY`) needs a connection no other caller can borrow in between.
/// Driver errors keep their SQLSTATE ([`StoreError::Db`]).
pub async fn connect_direct(config: &StoreConfig) -> Result<tokio_postgres::Client> {
    let url = config
        .database_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or_else(|| StoreError::Config("database_url is not configured".to_string()))?;
    let opts = PgPoolOptions::from_store_config(config);
    let parsed = parse_pg_connection(url, &opts).map_err(|e| StoreError::Config(e.to_string()))?;
    let tls =
        PgMakeTlsConnect::from_parsed(&parsed).map_err(|e| StoreError::Config(e.to_string()))?;
    let (client, connection) = parsed.pg_config.connect(tls).await?;
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            tracing::debug!(error = %e, "direct postgres session closed");
        }
    });
    Ok(client)
}
