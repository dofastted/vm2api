use crate::error::{Result, StoreError};
use deadpool_postgres::{Object, Pool};
use gateway_store::{
    GatewayStore, PgMakeTlsConnect, PgPoolOptions, StoreConfig, StoreDatabase, parse_pg_connection,
};
use serde::Serialize;
use std::time::Instant;

/// Call-site label only; all roles share the single gateway pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PoolRole {
    Hot,
    Log,
    Write,
    Heavy,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct PoolStats {
    pub total: usize,
    pub idle: usize,
    pub waiting: usize,
    pub active: usize,
    pub max: usize,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Health {
    pub ok: bool,
    #[serde(rename = "latencyMs")]
    pub latency_ms: Option<f64>,
    pub error: Option<String>,
}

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
    pub fn from_pool(pool: Pool) -> Db {
        Db { pool }
    }

    pub fn from_store_database(db: &StoreDatabase) -> Db {
        Db::from_pool(db.pool().clone())
    }

    pub fn from_gateway(store: &GatewayStore) -> Db {
        Db::from_store_database(&store.db)
    }

    pub fn pool(&self, _role: PoolRole) -> &Pool {
        &self.pool
    }

    pub fn store_database(&self) -> StoreDatabase {
        StoreDatabase::Postgres(self.pool.clone())
    }

    pub async fn get(&self, _role: PoolRole) -> Result<Object> {
        Ok(self.pool.get().await?)
    }

    pub async fn hot(&self) -> Result<Object> {
        self.get(PoolRole::Hot).await
    }
    pub async fn log(&self) -> Result<Object> {
        self.get(PoolRole::Log).await
    }
    pub async fn write(&self) -> Result<Object> {
        self.get(PoolRole::Write).await
    }
    pub async fn heavy(&self) -> Result<Object> {
        self.get(PoolRole::Heavy).await
    }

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

/// Unpooled session required for session-scoped state (advisory locks, `lock_timeout`, `CREATE INDEX CONCURRENTLY`).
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
