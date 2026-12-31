use crate::db::StoreDatabase;
use crate::error::StoreError;
use crate::scheduler_persistence::{assemble_proxy_url, is_local_direct_proxy};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyUnavailable {
    Deleted,
    Disabled,
    InvalidAddress,
}

impl ProxyUnavailable {
    pub fn message(self) -> &'static str {
        match self {
            Self::Deleted => "代理已删除",
            Self::Disabled => "代理已停用",
            Self::InvalidAddress => "代理地址不完整",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KeyEgress {
    Direct,
    Proxy(String),
    Unavailable(ProxyUnavailable),
}

#[derive(Debug, Default)]
pub struct ProxyDirectory(HashMap<String, KeyEgress>);

impl ProxyDirectory {
    pub async fn load<'a>(
        db: &StoreDatabase,
        proxy_ids: impl Iterator<Item = &'a str>,
    ) -> Result<Self, StoreError> {
        let StoreDatabase::Postgres(pool) = db;
        let deadline = tokio::time::Instant::now() + crate::db::LOCKED_QUERY_TIMEOUT;
        let client = tokio::time::timeout_at(deadline, pool.get())
            .await
            .map_err(|_| StoreError::Timeout("proxy directory PG checkout timed out".into()))?
            .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
        let client = crate::db::InUse::new(client);
        let dir = tokio::time::timeout_at(deadline, Self::load_with(&client, proxy_ids))
            .await
            .map_err(|_| StoreError::Timeout("proxy directory PG query timed out".into()))??;
        drop(client.release());
        Ok(dir)
    }

    pub(crate) async fn load_with<'a>(
        client: &deadpool_postgres::Object,
        proxy_ids: impl Iterator<Item = &'a str>,
    ) -> Result<Self, StoreError> {
        let ids: Vec<&str> = proxy_ids
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .collect();
        if ids.is_empty() {
            return Ok(Self::default());
        }
        let rows = client
            .query(
                "SELECT id, protocol, host, port, username, password, raw,
                        COALESCE(enabled, 1) <> 0 OR COALESCE(last_error, '') <> '', deleted_at IS NOT NULL
                 FROM proxies WHERE id = ANY($1)",
                &[&ids],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        Ok(Self(
            rows.iter()
                .map(|r| {
                    let id: String = r.get(0);
                    let (protocol, host): (Option<String>, Option<String>) = (r.get(1), r.get(2));
                    // Failed probe leaves `last_error` (still tries address); operator disable clears `last_error`.
                    let egress = if r.get(8) {
                        KeyEgress::Unavailable(ProxyUnavailable::Deleted)
                    } else if !r.get::<_, bool>(7) {
                        KeyEgress::Unavailable(ProxyUnavailable::Disabled)
                    } else if is_local_direct_proxy(&id, protocol.as_deref(), host.as_deref()) {
                        KeyEgress::Direct
                    } else {
                        assemble_proxy_url(protocol, host, r.get(3), r.get(4), r.get(5), r.get(6))
                            .map_or(
                                KeyEgress::Unavailable(ProxyUnavailable::InvalidAddress),
                                KeyEgress::Proxy,
                            )
                    };
                    (id, egress)
                })
                .collect(),
        ))
    }

    pub fn egress(&self, proxy_id: &str, proxy_url: &str) -> KeyEgress {
        let id = proxy_id.trim();
        if !id.is_empty() {
            return self
                .0
                .get(id)
                .cloned()
                .unwrap_or(KeyEgress::Unavailable(ProxyUnavailable::Deleted));
        }
        match proxy_url.trim() {
            "" => KeyEgress::Direct,
            url if url.eq_ignore_ascii_case("direct") => KeyEgress::Direct,
            url => KeyEgress::Proxy(url.to_owned()),
        }
    }
}
