//! `groups` (fixed dictionary; panel tunes a few columns). Port of
//! `src/lib/db/repos/groups-repo.mjs`; `rate_multiplier(id)` is cached 30 s (`entity:group:rate:`).

use crate::Store;
use crate::cache::{GROUP_RATE_PREFIX, Invalidation};
use crate::error::Result;
use crate::jscompat_local::js_trim;
use serde::{Deserialize, Serialize};
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

pub const DEFAULT_GROUP_ID: i64 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroupRecord {
    pub id: i64,
    pub name: String,
    pub description: Option<String>,
    pub rate_multiplier: f64,
    pub is_exclusive: bool,
    pub platform: String,
    pub rpm_limit: i64,
    pub sort_order: i64,
    pub status: String,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

impl GroupRecord {
    fn from_row(r: &Row) -> Self {
        GroupRecord {
            id: r.get("id"),
            name: r.get("name"),
            description: r.get("description"),
            rate_multiplier: r.get("rate_multiplier"),
            is_exclusive: r.get::<_, i32>("is_exclusive") != 0,
            platform: r.get("platform"),
            rpm_limit: r.get::<_, i32>("rpm_limit") as i64,
            sort_order: r.get::<_, i32>("sort_order") as i64,
            status: r.get("status"),
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
        }
    }
}

/// Editable attributes (`EDITABLE`); `None` leaves a column unchanged.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GroupPatch {
    pub description: Option<String>,
    pub rate_multiplier: Option<f64>,
    pub is_exclusive: Option<bool>,
    pub rpm_limit: Option<i64>,
    pub sort_order: Option<i64>,
    pub status: Option<String>,
}

/// `_parseRateMultiplier`: finite and ≥ 0, else 1.
pub fn parse_rate_multiplier(v: Option<f64>) -> f64 {
    match v {
        Some(n) if n.is_finite() && n >= 0.0 => n,
        _ => 1.0,
    }
}

pub struct GroupsRepo {
    store: Store,
}

impl GroupsRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    pub async fn list(&self) -> Result<Vec<GroupRecord>> {
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                "SELECT * FROM groups WHERE deleted_at IS NULL ORDER BY sort_order, id",
                &[],
            )
            .await?;
        Ok(rows.iter().map(GroupRecord::from_row).collect())
    }

    pub async fn get_by_id(&self, id: i64) -> Result<Option<GroupRecord>> {
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(
                "SELECT * FROM groups WHERE id = $1 AND deleted_at IS NULL",
                &[&id],
            )
            .await?;
        Ok(row.as_ref().map(GroupRecord::from_row))
    }

    pub async fn get_by_name(&self, name: &str) -> Result<Option<GroupRecord>> {
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(
                "SELECT * FROM groups WHERE name = $1 AND deleted_at IS NULL",
                &[&js_trim(name)],
            )
            .await?;
        Ok(row.as_ref().map(GroupRecord::from_row))
    }

    pub async fn get_default(&self) -> Result<Option<GroupRecord>> {
        self.get_by_id(DEFAULT_GROUP_ID).await
    }

    /// Effective billing multiplier (missing group → 1; explicit 0 kept). Cached 30 s.
    pub async fn rate_multiplier(&self, id: Option<i64>) -> Result<f64> {
        let gid = id.unwrap_or(DEFAULT_GROUP_ID);
        self.store
            .caches()
            .group_rate
            .get_or_load(&gid.to_string(), || async move {
                let g = self.get_by_id(gid).await?;
                Ok(parse_rate_multiplier(Some(
                    g.map(|g| g.rate_multiplier).unwrap_or(1.0),
                )))
            })
            .await
    }

    /// Patch editable attributes only.
    pub async fn update(&self, id: i64, patch: &GroupPatch) -> Result<Option<GroupRecord>> {
        let mut sets: Vec<String> = Vec::new();
        let mut params: Vec<Box<dyn ToSql + Sync + Send>> = Vec::new();
        let mut add = |col: &str, v: Box<dyn ToSql + Sync + Send>| {
            params.push(v);
            sets.push(format!("{col} = ${}", params.len()));
        };
        if let Some(v) = &patch.description {
            add("description", Box::new(v.clone()));
        }
        if let Some(v) = patch.rate_multiplier {
            add("rate_multiplier", Box::new(v));
        }
        if let Some(v) = patch.is_exclusive {
            add("is_exclusive", Box::new(if v { 1i32 } else { 0i32 }));
        }
        if let Some(v) = patch.rpm_limit {
            add("rpm_limit", Box::new(v as i32));
        }
        if let Some(v) = patch.sort_order {
            add("sort_order", Box::new(v as i32));
        }
        if let Some(v) = &patch.status {
            add("status", Box::new(v.clone()));
        }
        if sets.is_empty() {
            return self.get_by_id(id).await;
        }
        params.push(Box::new(self.store.now_iso()));
        let updated_idx = params.len();
        params.push(Box::new(id));
        let sql = format!(
            "UPDATE groups SET {}, updated_at = ${updated_idx} WHERE id = ${} AND deleted_at IS NULL RETURNING *",
            sets.join(", "),
            params.len()
        );
        let refs: Vec<&(dyn ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn ToSql + Sync))
            .collect();
        let c = self.store.db().write().await?;
        let row = c.query_opt(&sql, &refs).await?;
        drop(c);
        self.store
            .cache()
            .invalidate(Invalidation::keys([format!("{GROUP_RATE_PREFIX}{id}")]));
        self.store.cache().on_tables_mutated(&["groups"]);
        Ok(row.as_ref().map(GroupRecord::from_row))
    }
}
