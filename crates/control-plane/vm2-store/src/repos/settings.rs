//! `settings` (key → JSON text). Port of `src/lib/db/repos/settings-repo.mjs`.
//! Reads go through the 15 s L1 cache (`entity:setting:<key>`); writes invalidate that key.

use crate::Store;
use crate::error::Result;
use crate::jscompat_local::json_stringify;
use serde_json::{Map, Value};

/// `parseSettingRow` result (cached, including "not found").
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SettingEntry {
    pub found: bool,
    pub value: Value,
}

/// `JSON.parse(row.value)`; a NULL column parses as `null` (JS stringifies it first).
fn parse_value(raw: Option<&str>) -> SettingEntry {
    match serde_json::from_str::<Value>(raw.unwrap_or("null")) {
        Ok(v) => SettingEntry {
            found: true,
            value: v,
        },
        Err(_) => SettingEntry {
            found: false,
            value: Value::Null,
        },
    }
}

pub struct SettingsRepo {
    store: Store,
}

impl SettingsRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    fn invalidate_key(&self, key: &str) {
        self.store
            .cache()
            .invalidate(crate::cache::Invalidation::keys([format!(
                "{}{key}",
                crate::cache::SETTING_PREFIX
            )]));
    }

    /// Uncached read of one entry.
    pub async fn read_entry(&self, key: &str) -> Result<SettingEntry> {
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt("SELECT value FROM settings WHERE key = $1", &[&key])
            .await?;
        Ok(match row {
            None => SettingEntry {
                found: false,
                value: Value::Null,
            },
            Some(r) => parse_value(r.get::<_, Option<&str>>(0)),
        })
    }

    /// `get(key)`: `None` when missing or unparseable (the caller applies its fallback).
    pub async fn get(&self, key: &str) -> Result<Option<Value>> {
        let entry = if key.is_empty() {
            self.read_entry(key).await?
        } else {
            self.store
                .caches()
                .settings
                .get_or_load(key, || self.read_entry(key))
                .await?
        };
        Ok(entry.found.then_some(entry.value))
    }

    /// `get(key, fallback)`.
    pub async fn get_or(&self, key: &str, fallback: Value) -> Result<Value> {
        Ok(self.get(key).await?.unwrap_or(fallback))
    }

    /// Merge one catalog entry under the setting row lock. Concurrent edits to a
    /// different model can proceed, while a stale version of this model conflicts.
    pub async fn set_price_override(
        &self,
        key: &str,
        model: &str,
        expected: Option<&Value>,
        next: Option<&Value>,
    ) -> Result<Option<Value>> {
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        let now = self.store.now_iso();
        tx.execute("INSERT INTO settings(key, value, updated_at) VALUES($1,'{}',$2) ON CONFLICT(key) DO NOTHING", &[&key, &now]).await?;
        let changed = tx.query_opt(
            "UPDATE settings SET value = (CASE WHEN $4::jsonb IS NULL THEN value::jsonb - $2::text
                ELSE jsonb_set(value::jsonb, ARRAY[$2::text], $4::jsonb) END)::text, updated_at=$5
             WHERE key=$1 AND jsonb_typeof(value::jsonb)='object'
               AND (value::jsonb -> $2::text) IS NOT DISTINCT FROM $3::jsonb RETURNING value::jsonb",
            &[&key, &model, &expected, &next, &now],
        ).await?;
        let Some(row) = changed else {
            return Ok(None);
        };
        let value = row.try_get(0)?;
        tx.commit().await?;
        self.invalidate_key(key);
        Ok(Some(value))
    }

    /// A delayed usage touch must not restore revoked scopes, deleted tokens or an old hash.
    pub async fn touch_integration_token(
        &self,
        key: &str,
        index: i32,
        hash: &str,
        timestamp: &str,
    ) -> Result<()> {
        let c = self.store.db().write().await?;
        let changed = c.execute(
            "UPDATE settings SET value=jsonb_set(value::jsonb, ARRAY[($2::int)::text,'last_used_at'],to_jsonb($4::text))::text,
                updated_at=$4 WHERE key=$1 AND value::jsonb -> $2::int ->> 'token_hash' = $3",
            &[&key, &index, &hash, &timestamp],
        ).await?;
        if changed > 0 {
            self.invalidate_key(key);
        }
        Ok(())
    }

    /// `set(key, value)`: upsert `JSON.stringify(value)`; returns the stored value.
    pub async fn set(&self, key: &str, value: &Value) -> Result<Value> {
        let text = json_stringify(value);
        let now = self.store.now_iso();
        let c = self.store.db().write().await?;
        c.execute(
            "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3) \
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
            &[&key, &text, &now],
        )
        .await?;
        self.invalidate_key(key);
        Ok(value.clone())
    }

    /// `setIfAbsent(key, value)`: first writer wins; returns what is stored.
    pub async fn set_if_absent(&self, key: &str, value: &Value) -> Result<Value> {
        let text = json_stringify(value);
        let now = self.store.now_iso();
        let n = {
            let c = self.store.db().write().await?;
            c.execute(
                "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3) ON CONFLICT (key) DO NOTHING",
                &[&key, &text, &now],
            )
            .await?
        };
        let entry = self.read_entry(key).await?;
        if n > 0 {
            self.invalidate_key(key);
        }
        Ok(if entry.found {
            entry.value
        } else {
            value.clone()
        })
    }

    pub async fn has(&self, key: &str) -> Result<bool> {
        let c = self.store.db().hot().await?;
        Ok(
            c.query_opt("SELECT 1 FROM settings WHERE key = $1 LIMIT 1", &[&key])
                .await?
                .is_some(),
        )
    }

    pub async fn remove(&self, key: &str) -> Result<()> {
        let c = self.store.db().write().await?;
        c.execute("DELETE FROM settings WHERE key = $1", &[&key])
            .await?;
        drop(c);
        self.invalidate_key(key);
        Ok(())
    }

    /// `all()`: every key, unparseable values as `null`, ordered by key.
    pub async fn all(&self) -> Result<Map<String, Value>> {
        let c = self.store.db().heavy().await?;
        let rows = c
            .query("SELECT key, value FROM settings ORDER BY key", &[])
            .await?;
        let mut out = Map::new();
        for r in rows {
            let entry = parse_value(r.get::<_, Option<&str>>(1));
            out.insert(
                r.get(0),
                if entry.found {
                    entry.value
                } else {
                    Value::Null
                },
            );
        }
        Ok(out)
    }

    /// Raw `panel_2fa:*` rows for `twoFactorEnabledForAsync` (panel-2fa.mjs:240), same SQL.
    pub async fn two_factor_rows(&self) -> Result<Vec<(String, Option<String>)>> {
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT key, value FROM settings WHERE key LIKE 'panel_2fa:%'",
                &[],
            )
            .await?;
        Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
    }

    /// Warm the L1 cache with every row (`warmCacheAsync`); returns the number of keys.
    pub async fn warm_cache(&self) -> Result<usize> {
        let c = self.store.db().heavy().await?;
        let rows = c.query("SELECT key, value FROM settings", &[]).await?;
        let mut n = 0;
        for r in rows {
            let key: String = r.get(0);
            self.store
                .caches()
                .settings
                .put(&key, &parse_value(r.get::<_, Option<&str>>(1)));
            n += 1;
        }
        Ok(n)
    }
}
