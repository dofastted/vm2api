//! `proxies`: persistence surface of the egress proxy pool (the pool keeps its working set in
//! memory; this is loadAll / upsertMany / deleteByIds / replaceAll + the pool config setting).
//! Port of `src/lib/db/repos/proxies-repo.mjs` plus the multi-slot `bound_vm_id` encoding of
//! `src/lib/vm/proxy-pool.mjs:237-280` (`parseBoundVmIds` / `encodeBoundVmIds` / `boundVmIdsOf`).
//!
//! Rows are returned as JSON objects exactly like Node's `rowToProxy` (`{ ...row, port, scheme,
//! enabled: bool, … }`), so the egress actor and panel see the same shape.

use super::{Committed, committed, row_json, text_param};
use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{cmp_utf16, js_trim, to_js_string, to_number, truthy};
use serde_json::{Map, Value};
use tokio_postgres::types::ToSql;

pub const CONFIG_KEY: &str = "proxy_pool_config";
/// `BIND_LIMIT_MAX` (proxy-pool.mjs:41): at most this many slots per proxy row.
pub const BIND_LIMIT_MAX: usize = 32;

pub const COLUMNS: &[&str] = &[
    "id",
    "protocol",
    "host",
    "port",
    "username",
    "password",
    "raw",
    "status",
    "enabled",
    "name",
    "label",
    "owner_user_id",
    "bound_vm_id",
    "consecutive_failures",
    "latency_ms",
    "last_probe_at",
    "last_error",
    "geo_ip",
    "geo_country",
    "geo_country_code",
    "geo_region",
    "geo_city",
    "geo_isp",
    "geo_timezone",
    "geo_checked_at",
    "geo_error",
    "geo_v6_ip",
    "geo_v6_country",
    "geo_v6_country_code",
    "geo_v6_region",
    "geo_v6_city",
    "geo_v6_isp",
    "geo_v6_timezone",
    "geo_v6_checked_at",
    "geo_v6_error",
    "created_at",
    "updated_at",
    "domain_forward",
    "dns_disable_svcb_https",
    "retired_for",
];

const INT_COLUMNS: &[&str] = &[
    "port",
    "consecutive_failures",
    "latency_ms",
    "enabled",
    "domain_forward",
    "dns_disable_svcb_https",
];

const PG_INSERT_CHUNK_ROWS: usize = 50;
const PG_DELETE_CHUNK_IDS: usize = 500;

/// `normalizeVmIds(list)`: `String(item || '').trim()`, distinct, capped at 32.
fn normalize_vm_ids(list: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in list {
        let id = if truthy(item) {
            js_trim(&to_js_string(item)).to_string()
        } else {
            String::new()
        };
        if id.is_empty() || out.contains(&id) {
            continue;
        }
        out.push(id);
        if out.len() >= BIND_LIMIT_MAX {
            break;
        }
    }
    out
}

/// `parseBoundVmIds(value)`: array, `{ ids: [...] }`, JSON array text, comma list or one id.
pub fn parse_bound_vm_ids(value: &Value) -> Vec<String> {
    match value {
        Value::Array(a) => return normalize_vm_ids(a),
        Value::Object(o) => {
            if let Some(Value::Array(a)) = o.get("ids") {
                return normalize_vm_ids(a);
            }
        }
        Value::Null => return Vec::new(),
        Value::String(s) if s.is_empty() => return Vec::new(),
        _ => {}
    }
    let raw = js_trim(&to_js_string(value)).to_string();
    if raw.is_empty() {
        return Vec::new();
    }
    if raw.starts_with('[') {
        return match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Array(a)) => normalize_vm_ids(&a),
            // JSON.parse succeeded on a non-array: normalizeVmIds iterates nothing useful.
            Ok(_) | Err(_) => Vec::new(),
        };
    }
    if raw.contains(',') {
        let parts: Vec<Value> = raw
            .split(',')
            .map(|p| Value::String(p.to_string()))
            .collect();
        return normalize_vm_ids(&parts);
    }
    normalize_vm_ids(&[Value::String(raw)])
}

/// `encodeBoundVmIds(ids)`: `None` for none, the bare id for one, a JSON array for several.
pub fn encode_bound_vm_ids(ids: &Value) -> Option<String> {
    let next = parse_bound_vm_ids(ids);
    match next.len() {
        0 => None,
        1 => next.into_iter().next(),
        _ => Some(crate::jscompat_local::json_stringify(&Value::Array(
            next.into_iter().map(Value::String).collect(),
        ))),
    }
}

/// `boundVmIdsOf(proxy)`: `bound_vm_ids` when non-empty, else `bound_vm_id`.
pub fn bound_vm_ids_of(proxy: &Map<String, Value>) -> Vec<String> {
    if let Some(Value::Array(a)) = proxy.get("bound_vm_ids") {
        if !a.is_empty() {
            return normalize_vm_ids(a);
        }
    }
    parse_bound_vm_ids(proxy.get("bound_vm_id").unwrap_or(&Value::Null))
}

/// `toNullableInt(v)`.
fn to_nullable_int(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(_)) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(v) => {
            let n = to_number(v);
            n.is_finite().then(|| n.trunc())
        }
    }
}

/// `rowToProxy(row)`.
pub fn row_to_proxy(row: &tokio_postgres::Row) -> Map<String, Value> {
    let mut m = row_json(row);
    let port = to_nullable_int(m.get("port")).map(|n| Value::from(n as i64));
    let cf = to_nullable_int(m.get("consecutive_failures"))
        .unwrap_or(0.0)
        .max(0.0) as i64;
    let lat = to_nullable_int(m.get("latency_ms")).map(|n| Value::from(n as i64));
    m.insert("port".into(), port.unwrap_or(Value::Null));
    m.insert("consecutive_failures".into(), Value::from(cf));
    m.insert("latency_ms".into(), lat.unwrap_or(Value::Null));
    let scheme = m.get("protocol").cloned().unwrap_or(Value::Null);
    m.insert("scheme".into(), scheme);
    for k in ["enabled", "domain_forward", "dns_disable_svcb_https"] {
        let b = m.get(k).is_some_and(truthy);
        m.insert(k.into(), Value::Bool(b));
    }
    m
}

enum Param {
    Text(Option<String>),
    Int(Option<i32>),
}

/// `proxyColumnValues(p)` as comparable text (`sameRowValues` in the pool's PG diff): one entry
/// per [`COLUMNS`] column, `None` for NULL. `Err` when an integer column is out of range.
pub fn proxy_column_fingerprint(p: &Map<String, Value>) -> Result<Vec<Option<String>>> {
    Ok(proxy_column_values(p)?
        .into_iter()
        .map(|v| match v {
            Param::Text(t) => t,
            Param::Int(i) => i.map(|n| n.to_string()),
        })
        .collect())
}

/// `proxyColumnValues(p)`.
fn proxy_column_values(p: &Map<String, Value>) -> Result<Vec<Param>> {
    let mut out = Vec::with_capacity(COLUMNS.len());
    for &c in COLUMNS {
        let v = match c {
            "id" => Param::Text(match p.get("id") {
                None | Some(Value::Null) => None,
                Some(v) => Some(js_trim(&to_js_string(v)).to_string()).filter(|s| !s.is_empty()),
            }),
            "port" | "latency_ms" => Param::Int(
                to_nullable_int(p.get(c))
                    .map(crate::loose::to_i32)
                    .transpose()?,
            ),
            "consecutive_failures" => Param::Int(Some(crate::loose::to_i32(
                to_nullable_int(p.get(c)).unwrap_or(0.0).max(0.0),
            )?)),
            "enabled" => Param::Int(Some(if p.get("enabled") == Some(&Value::Bool(false)) {
                0
            } else {
                1
            })),
            "domain_forward" | "dns_disable_svcb_https" => {
                Param::Int(Some(p.get(c).is_some_and(truthy) as i32))
            }
            "protocol" => Param::Text(Some(
                text_param(p.get("scheme").filter(|v| !v.is_null()))
                    .or_else(|| text_param(p.get("protocol")))
                    .unwrap_or_else(|| "socks5".into()),
            )),
            "name" => Param::Text(Some(match p.get("name").filter(|v| !v.is_null()) {
                Some(v) => to_js_string(v),
                None => {
                    let port = to_nullable_int(p.get("port"));
                    match (p.get("host").filter(|v| truthy(v)), port) {
                        (Some(h), Some(port)) => format!(
                            "{}:{}",
                            to_js_string(h),
                            crate::jscompat_local::number_to_string(port)
                        ),
                        _ => js_trim(
                            &p.get("id")
                                .filter(|v| !v.is_null())
                                .map(to_js_string)
                                .unwrap_or_default(),
                        )
                        .to_string(),
                    }
                }
            })),
            "retired_for" => Param::Text(match p.get("retired_for") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if s.trim().is_empty() => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(v) => Some(serde_json::to_string(v).unwrap_or_default()),
            }),
            _ => {
                debug_assert!(!INT_COLUMNS.contains(&c));
                Param::Text(text_param(p.get(c)))
            }
        };
        out.push(v);
    }
    Ok(out)
}

/// `normalizeUpsertRows`: last row per trimmed id wins, sorted by id.
fn normalize_upsert_rows(proxies: &[Map<String, Value>]) -> Vec<&Map<String, Value>> {
    let mut by_id: Vec<(String, &Map<String, Value>)> = Vec::new();
    for p in proxies {
        let Some(id) = p.get("id").filter(|v| !v.is_null()) else {
            continue;
        };
        let id = js_trim(&to_js_string(id)).to_string();
        if id.is_empty() {
            continue;
        }
        match by_id.iter_mut().find(|(k, _)| *k == id) {
            Some(slot) => slot.1 = p,
            None => by_id.push((id, p)),
        }
    }
    by_id.sort_by(|a, b| cmp_utf16(&a.0, &b.0));
    by_id.into_iter().map(|(_, p)| p).collect()
}

/// `normalizeDeleteIds`.
fn normalize_delete_ids(ids: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in ids {
        if raw.is_null() {
            continue;
        }
        let id = js_trim(&to_js_string(raw)).to_string();
        if !id.is_empty() && !out.contains(&id) {
            out.push(id);
        }
    }
    out.sort_by(|a, b| cmp_utf16(a, b));
    out
}

fn upsert_set_clause() -> String {
    COLUMNS
        .iter()
        .filter(|c| **c != "id")
        .map(|c| format!("{c} = EXCLUDED.{c}"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub struct ProxiesRepo {
    store: Store,
}

impl ProxiesRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// `loadAllAsync()`.
    pub async fn load_all(&self) -> Result<Vec<Map<String, Value>>> {
        let c = self.store.db().heavy().await?;
        let rows = c
            .query("SELECT * FROM proxies ORDER BY created_at, id", &[])
            .await?;
        Ok(rows.iter().map(row_to_proxy).collect())
    }

    async fn insert_chunks(
        tx: &tokio_postgres::Transaction<'_>,
        rows: &[&Map<String, Value>],
        conflict: &str,
    ) -> Result<()> {
        let ncol = COLUMNS.len();
        for chunk in rows.chunks(PG_INSERT_CHUNK_ROWS) {
            let mut params: Vec<Box<dyn ToSql + Sync + Send>> =
                Vec::with_capacity(chunk.len() * ncol);
            let mut tuples = Vec::with_capacity(chunk.len());
            for (ri, p) in chunk.iter().enumerate() {
                let base = ri * ncol;
                tuples.push(format!(
                    "({})",
                    (0..ncol)
                        .map(|ci| format!("${}", base + ci + 1))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                for v in proxy_column_values(p)? {
                    match v {
                        Param::Text(t) => params.push(Box::new(t)),
                        Param::Int(i) => params.push(Box::new(i)),
                    }
                }
            }
            let sql = format!(
                "INSERT INTO proxies ({}) VALUES {}{conflict}",
                COLUMNS.join(", "),
                tuples.join(", ")
            );
            let refs: Vec<&(dyn ToSql + Sync)> = params
                .iter()
                .map(|b| b.as_ref() as &(dyn ToSql + Sync))
                .collect();
            tx.execute(&sql, &refs).await?;
        }
        Ok(())
    }

    /// `upsertManyAsync(proxies)`: one transaction, 50 rows per statement, ids sorted (stable lock
    /// order). Returns the number of distinct rows written.
    pub async fn upsert_many(&self, proxies: &[Map<String, Value>]) -> Result<Committed<usize>> {
        let sorted = normalize_upsert_rows(proxies);
        if sorted.is_empty() {
            return Ok(Committed::new(0, super::Invalidation::none()));
        }
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        let conflict = format!(" ON CONFLICT (id) DO UPDATE SET {}", upsert_set_clause());
        Self::insert_chunks(&tx, &sorted, &conflict).await?;
        tx.commit().await?;
        Ok(committed(sorted.len(), &["proxies"]))
    }

    /// `deleteByIdsAsync(ids)`.
    pub async fn delete_by_ids(&self, ids: &[Value]) -> Result<Committed<usize>> {
        let sorted = normalize_delete_ids(ids);
        if sorted.is_empty() {
            return Ok(Committed::new(0, super::Invalidation::none()));
        }
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        for chunk in sorted.chunks(PG_DELETE_CHUNK_IDS) {
            tx.execute(
                "DELETE FROM proxies WHERE id = ANY($1::text[])",
                &[&chunk.to_vec()],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(committed(sorted.len(), &["proxies"]))
    }

    /// `replaceAllAsync(proxies)`.
    pub async fn replace_all(&self, proxies: &[Map<String, Value>]) -> Result<Committed<()>> {
        let sorted = normalize_upsert_rows(proxies);
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        tx.execute("DELETE FROM proxies", &[]).await?;
        Self::insert_chunks(&tx, &sorted, "").await?;
        tx.commit().await?;
        Ok(committed((), &["proxies"]))
    }

    /// `getConfigAsync(fallback)` (settings key `proxy_pool_config`).
    pub async fn get_config(&self, fallback: Value) -> Result<Value> {
        self.store.settings().get_or(CONFIG_KEY, fallback).await
    }

    /// `setConfigAsync(config)`.
    pub async fn set_config(&self, config: &Value) -> Result<Value> {
        self.store.settings().set(CONFIG_KEY, config).await
    }
}
