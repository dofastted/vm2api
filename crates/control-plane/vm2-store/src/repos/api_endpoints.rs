//! `api_endpoints`, `api_endpoint_keys`, `api_endpoint_models`: upstream direct API channels.
//!
//! 1:1 PostgreSQL port of `src/lib/db/repos/api-endpoints-repo.mjs` sharing the single PG pool.

use super::{Committed, committed, committed_if};
use crate::Store;
use crate::error::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApiEndpointKeyRecord {
    pub id: String,
    pub endpoint_id: String,
    pub api_key: String,
    pub proxy_url: String,
    pub proxy_id: String,
    pub disabled: bool,
    pub cooldown_until: Option<String>,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApiEndpointModelRecord {
    pub id: String,
    pub endpoint_id: String,
    pub sort: i32,
    pub name: String,
    pub alias: String,
    pub image: bool,
    pub thinking_levels: Option<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApiEndpointRecord {
    pub id: String,
    pub name: String,
    pub disabled: bool,
    pub prefix: String,
    pub base_url: String,
    pub headers: Map<String, Value>,
    pub disable_cooling: bool,
    pub priority: i32,
    pub max_concurrency: i32,
    pub kind: String,
    pub protocol: String,
    pub risk_review_enabled: bool,
    pub body_policy: String,
    pub owner_user_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub api_key_entries: Vec<ApiEndpointKeyRecord>,
    pub models: Vec<ApiEndpointModelRecord>,
}

#[derive(Clone, Debug, Default)]
pub struct ApiEndpointKeyPatch {
    pub api_key: Option<String>,
    pub proxy_url: Option<String>,
    pub proxy_id: Option<String>,
    pub disabled: Option<bool>,
    pub cooldown_until: Option<Option<String>>,
}

fn bool_i32(v: bool) -> i32 {
    if v { 1 } else { 0 }
}

fn row_ep(row: &tokio_postgres::Row) -> ApiEndpointRecord {
    let headers_json: Option<String> = row.get("headers_json");
    let headers = headers_json
        .and_then(|s| serde_json::from_str::<Map<String, Value>>(&s).ok())
        .unwrap_or_default();
    let owner: Option<String> = row.get("owner_user_id");
    let body_policy: Option<String> = row.get("body_policy");
    let kind: Option<String> = row.get("kind");
    let protocol: Option<String> = row.get("protocol");
    let prefix: Option<String> = row.get("prefix");
    let created_at: Option<String> = row.get("created_at");
    let updated_at: Option<String> = row.get("updated_at");
    ApiEndpointRecord {
        id: row.get("id"),
        name: row.get("name"),
        disabled: row.get::<_, i32>("disabled") != 0,
        prefix: prefix.unwrap_or_default(),
        base_url: row.get("base_url"),
        headers,
        disable_cooling: row.get::<_, i32>("disable_cooling") != 0,
        priority: row.get("priority"),
        max_concurrency: row.get("max_concurrency"),
        kind: kind
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "custom".into()),
        protocol: protocol
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "anthropic".into()),
        risk_review_enabled: row.get::<_, i32>("risk_review_enabled") != 0,
        body_policy: if body_policy.as_deref() == Some("persona") {
            "persona".into()
        } else {
            "caller".into()
        },
        owner_user_id: owner.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()),
        created_at: created_at.unwrap_or_default(),
        updated_at: updated_at.unwrap_or_default(),
        api_key_entries: Vec::new(),
        models: Vec::new(),
    }
}

fn row_key(row: &tokio_postgres::Row) -> ApiEndpointKeyRecord {
    let proxy_url: Option<String> = row.get("proxy_url");
    let proxy_id: Option<String> = row.get("proxy_id");
    let cooldown_until: Option<String> = row.get("cooldown_until");
    let created_at: Option<String> = row.get("created_at");
    ApiEndpointKeyRecord {
        id: row.get("id"),
        endpoint_id: row.get("endpoint_id"),
        api_key: row.get("api_key"),
        proxy_url: proxy_url.unwrap_or_default(),
        proxy_id: proxy_id.unwrap_or_default(),
        disabled: row.get::<_, i32>("disabled") != 0,
        cooldown_until: cooldown_until.filter(|s| !s.is_empty()),
        created_at: created_at.unwrap_or_default(),
    }
}

fn row_model(row: &tokio_postgres::Row) -> ApiEndpointModelRecord {
    let thinking_json: Option<String> = row.get("thinking_levels_json");
    let thinking_levels = thinking_json.and_then(|s| serde_json::from_str::<Value>(&s).ok());
    ApiEndpointModelRecord {
        id: row.get("id"),
        endpoint_id: row.get("endpoint_id"),
        sort: row.get("sort"),
        name: row.get("upstream_name"),
        alias: row.get("alias"),
        image: row.get::<_, i32>("image") != 0,
        thinking_levels,
    }
}

pub struct ApiEndpointsRepo {
    store: Store,
}

impl ApiEndpointsRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    pub async fn list_hydrated(&self) -> Result<Vec<ApiEndpointRecord>> {
        let c = self.store.db().hot().await?;
        let ep_rows = c
            .query(
                "SELECT id, name, disabled, prefix, base_url, headers_json, disable_cooling, \
                 priority, kind, protocol, risk_review_enabled, body_policy, owner_user_id, \
                 created_at, updated_at, max_concurrency \
                 FROM api_endpoints ORDER BY priority DESC, created_at, id",
                &[],
            )
            .await?;
        if ep_rows.is_empty() {
            return Ok(Vec::new());
        }
        let key_rows = c
            .query(
                "SELECT id, endpoint_id, api_key, proxy_url, proxy_id, disabled, cooldown_until, created_at \
                 FROM api_endpoint_keys ORDER BY created_at, id",
                &[],
            )
            .await?;
        let model_rows = c
            .query(
                "SELECT id, endpoint_id, sort, upstream_name, alias, image, thinking_levels_json \
                 FROM api_endpoint_models ORDER BY sort, id",
                &[],
            )
            .await?;

        let mut keys_by_ep: HashMap<String, Vec<ApiEndpointKeyRecord>> = HashMap::new();
        for r in &key_rows {
            let k = row_key(r);
            keys_by_ep.entry(k.endpoint_id.clone()).or_default().push(k);
        }
        let mut models_by_ep: HashMap<String, Vec<ApiEndpointModelRecord>> = HashMap::new();
        for r in &model_rows {
            let m = row_model(r);
            models_by_ep
                .entry(m.endpoint_id.clone())
                .or_default()
                .push(m);
        }

        let mut out = Vec::with_capacity(ep_rows.len());
        for r in &ep_rows {
            let mut ep = row_ep(r);
            ep.api_key_entries = keys_by_ep.remove(&ep.id).unwrap_or_default();
            ep.models = models_by_ep.remove(&ep.id).unwrap_or_default();
            out.push(ep);
        }
        Ok(out)
    }

    pub async fn get_hydrated(&self, id: &str) -> Result<Option<ApiEndpointRecord>> {
        let c = self.store.db().hot().await?;
        let Some(r) = c
            .query_opt(
                "SELECT id, name, disabled, prefix, base_url, headers_json, disable_cooling, \
                 priority, kind, protocol, risk_review_enabled, body_policy, owner_user_id, \
                 created_at, updated_at, max_concurrency \
                 FROM api_endpoints WHERE id = $1",
                &[&id],
            )
            .await?
        else {
            return Ok(None);
        };
        let mut ep = row_ep(&r);
        let key_rows = c
            .query(
                "SELECT id, endpoint_id, api_key, proxy_url, proxy_id, disabled, cooldown_until, created_at \
                 FROM api_endpoint_keys WHERE endpoint_id = $1 ORDER BY created_at, id",
                &[&ep.id],
            )
            .await?;
        let model_rows = c
            .query(
                "SELECT id, endpoint_id, sort, upstream_name, alias, image, thinking_levels_json \
                 FROM api_endpoint_models WHERE endpoint_id = $1 ORDER BY sort, id",
                &[&ep.id],
            )
            .await?;
        ep.api_key_entries = key_rows.iter().map(row_key).collect();
        ep.models = model_rows.iter().map(row_model).collect();
        Ok(Some(ep))
    }

    pub async fn insert_endpoint(
        &self,
        rec: &ApiEndpointRecord,
    ) -> Result<Committed<ApiEndpointRecord>> {
        let headers_json = Value::Object(rec.headers.clone()).to_string();
        let body_policy = if rec.body_policy == "persona" {
            "persona"
        } else {
            "caller"
        };
        let disabled = bool_i32(rec.disabled);
        let disable_cooling = bool_i32(rec.disable_cooling);
        let risk_review = bool_i32(rec.risk_review_enabled);
        let c = self.store.db().write().await?;
        c.execute(
            "INSERT INTO api_endpoints ( \
               id, name, disabled, prefix, base_url, headers_json, disable_cooling, \
               priority, kind, protocol, risk_review_enabled, body_policy, owner_user_id, \
               created_at, updated_at, max_concurrency \
             ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)",
            &[
                &rec.id,
                &rec.name,
                &disabled,
                &rec.prefix,
                &rec.base_url,
                &headers_json,
                &disable_cooling,
                &rec.priority,
                &rec.kind,
                &rec.protocol,
                &risk_review,
                &body_policy,
                &rec.owner_user_id,
                &rec.created_at,
                &rec.updated_at,
                &rec.max_concurrency,
            ],
        )
        .await?;
        let hydrated = self
            .get_hydrated(&rec.id)
            .await?
            .unwrap_or_else(|| rec.clone());
        Ok(committed(hydrated, &["api_endpoints"]))
    }

    pub async fn update_endpoint(
        &self,
        rec: &ApiEndpointRecord,
    ) -> Result<Committed<Option<ApiEndpointRecord>>> {
        let headers_json = Value::Object(rec.headers.clone()).to_string();
        let body_policy = if rec.body_policy == "persona" {
            "persona"
        } else {
            "caller"
        };
        let disabled = bool_i32(rec.disabled);
        let disable_cooling = bool_i32(rec.disable_cooling);
        let risk_review = bool_i32(rec.risk_review_enabled);
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "UPDATE api_endpoints SET \
                   name = $1, disabled = $2, prefix = $3, base_url = $4, headers_json = $5, \
                   disable_cooling = $6, priority = $7, kind = $8, protocol = $9, \
                   risk_review_enabled = $10, body_policy = $11, owner_user_id = $12, \
                   created_at = $13, updated_at = $14, max_concurrency = $15 \
                 WHERE id = $16",
                &[
                    &rec.name,
                    &disabled,
                    &rec.prefix,
                    &rec.base_url,
                    &headers_json,
                    &disable_cooling,
                    &rec.priority,
                    &rec.kind,
                    &rec.protocol,
                    &risk_review,
                    &body_policy,
                    &rec.owner_user_id,
                    &rec.created_at,
                    &rec.updated_at,
                    &rec.max_concurrency,
                    &rec.id,
                ],
            )
            .await?;
        let hydrated = if n > 0 {
            self.get_hydrated(&rec.id).await?
        } else {
            None
        };
        Ok(committed_if(hydrated, n > 0, &["api_endpoints"]))
    }

    pub async fn remove_endpoint(&self, id: &str) -> Result<Committed<bool>> {
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        tx.execute(
            "DELETE FROM api_endpoint_keys WHERE endpoint_id = $1",
            &[&id],
        )
        .await?;
        tx.execute(
            "DELETE FROM api_endpoint_models WHERE endpoint_id = $1",
            &[&id],
        )
        .await?;
        let res = tx
            .execute("DELETE FROM api_endpoints WHERE id = $1", &[&id])
            .await?;
        tx.commit().await?;
        let removed = res > 0;
        Ok(committed_if(
            removed,
            removed,
            &["api_endpoint_keys", "api_endpoint_models", "api_endpoints"],
        ))
    }

    pub async fn insert_key(
        &self,
        rec: &ApiEndpointKeyRecord,
    ) -> Result<Committed<ApiEndpointKeyRecord>> {
        let disabled = bool_i32(rec.disabled);
        let c = self.store.db().write().await?;
        let row = c
            .query_one(
                "INSERT INTO api_endpoint_keys \
                 (id, endpoint_id, api_key, proxy_url, proxy_id, disabled, cooldown_until, created_at) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8) \
                 RETURNING id, endpoint_id, api_key, proxy_url, proxy_id, disabled, cooldown_until, created_at",
                &[
                    &rec.id,
                    &rec.endpoint_id,
                    &rec.api_key,
                    &rec.proxy_url,
                    &rec.proxy_id,
                    &disabled,
                    &rec.cooldown_until,
                    &rec.created_at,
                ],
            )
            .await?;
        Ok(committed(row_key(&row), &["api_endpoint_keys"]))
    }

    pub async fn remove_key(&self, id: &str) -> Result<Committed<bool>> {
        let c = self.store.db().write().await?;
        let n = c
            .execute("DELETE FROM api_endpoint_keys WHERE id = $1", &[&id])
            .await?;
        Ok(committed_if(n > 0, n > 0, &["api_endpoint_keys"]))
    }

    pub async fn update_key(
        &self,
        id: &str,
        patch: &ApiEndpointKeyPatch,
    ) -> Result<Committed<Option<ApiEndpointKeyRecord>>> {
        let c = self.store.db().write().await?;
        let Some(found) = c
            .query_opt(
                "SELECT id, endpoint_id, api_key, proxy_url, proxy_id, disabled, cooldown_until, created_at \
                 FROM api_endpoint_keys WHERE id = $1",
                &[&id],
            )
            .await?
        else {
            return Ok(Committed::new(None, super::Invalidation::none()));
        };
        let mut rec = row_key(&found);
        if let Some(ref k) = patch.api_key {
            let next = k.trim();
            if next.len() >= 4 {
                rec.api_key = next.to_owned();
            }
        }
        if let Some(ref u) = patch.proxy_url {
            rec.proxy_url = u.trim().to_owned();
        }
        if let Some(ref p) = patch.proxy_id {
            rec.proxy_id = p.trim().to_owned();
        }
        if let Some(d) = patch.disabled {
            rec.disabled = d;
        }
        if let Some(ref cd) = patch.cooldown_until {
            rec.cooldown_until = cd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
        let disabled = bool_i32(rec.disabled);
        let row = c
            .query_one(
                "UPDATE api_endpoint_keys SET api_key = $1, proxy_url = $2, proxy_id = $3, \
                 disabled = $4, cooldown_until = $5 WHERE id = $6 \
                 RETURNING id, endpoint_id, api_key, proxy_url, proxy_id, disabled, cooldown_until, created_at",
                &[
                    &rec.api_key,
                    &rec.proxy_url,
                    &rec.proxy_id,
                    &disabled,
                    &rec.cooldown_until,
                    &rec.id,
                ],
            )
            .await?;
        Ok(committed(Some(row_key(&row)), &["api_endpoint_keys"]))
    }

    pub async fn replace_models(
        &self,
        endpoint_id: &str,
        models: &[ApiEndpointModelRecord],
    ) -> Result<Committed<Option<ApiEndpointRecord>>> {
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        tx.execute(
            "DELETE FROM api_endpoint_models WHERE endpoint_id = $1",
            &[&endpoint_id],
        )
        .await?;
        for (idx, m) in models.iter().enumerate() {
            let sort = if m.sort == 0 && idx > 0 {
                idx as i32
            } else {
                m.sort
            };
            let image = bool_i32(m.image);
            let thinking_json = m.thinking_levels.as_ref().map(|v| v.to_string());
            tx.execute(
                "INSERT INTO api_endpoint_models \
                 (id, endpoint_id, sort, upstream_name, alias, image, thinking_levels_json) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7)",
                &[
                    &m.id,
                    &endpoint_id,
                    &sort,
                    &m.name,
                    &m.alias,
                    &image,
                    &thinking_json,
                ],
            )
            .await?;
        }
        tx.commit().await?;
        let hydrated = self.get_hydrated(endpoint_id).await?;
        Ok(committed(hydrated, &["api_endpoint_models"]))
    }
}
