//! Repositories. Hot-path tables (F3) plus the configuration tables (F4) and the runtime / log /
//! billing / risk tables (F5). Writes added in F4/F5 return [`Committed<T>`] carrying the cache
//! invalidation the caller must publish (`Committed::publish(store.cache().as_ref())`).

pub mod account_runtime;
pub mod accounts;
pub mod api_endpoints;
pub mod api_keys;
pub mod backup_records;
pub mod cluster_nodes;
pub mod codex_slot_runtime;
pub mod credential_lifecycles;
pub mod daily_session_gate;
pub mod evidence_files;
pub mod gemini_owners;
pub mod groups;
pub mod jev_usage;
pub mod notify_audit;
pub mod panel_sessions;
pub mod plugins;
pub mod policy_device_cooldowns;
pub mod proxies;
pub mod redeem_codes;
pub mod refusal_device_blocks;
pub mod refusal_guards;
pub mod refusal_session_blocks;
pub mod remediation;
pub mod scheduler_pools;
pub mod settings;
pub mod similarity;
pub mod slot_identities;
pub mod sticky_sessions;
pub mod thinking_owners;
pub mod users;
pub mod vm_pools;
pub mod vms;

use crate::error::Result;
use std::future::Future;
use std::pin::Pin;
pub use vm2_core::{Committed, Invalidation};

/// `value` committed by a write to `tables` (Node `notifyPrimaryTablesMutated(db, tables)`).
pub(crate) fn committed<T>(value: T, tables: &[&str]) -> Committed<T> {
    Committed::new(value, crate::cache::CacheHub::tables_invalidation(tables))
}

/// A write that changed nothing publishes nothing.
pub(crate) fn committed_if<T>(value: T, changed: bool, tables: &[&str]) -> Committed<T> {
    if changed {
        committed(value, tables)
    } else {
        Committed::new(value, Invalidation::none())
    }
}

/// Boxed future returned by a transaction hook.
pub type HookFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<String>>> + Send + 'a>>;

/// Node's `afterTx(client, value)`: runs inside the repository's transaction after its own
/// statements (e.g. the `scheduler_pools` dual write of a `vm_pools` change) and returns the extra
/// tables it mutated, which join the published invalidation.
pub type TxHook<'h, T> = &'h (
        dyn for<'a> Fn(&'a tokio_postgres::Transaction<'a>, &'a T) -> HookFuture<'a> + Send + Sync
    );

/// Union of a write's own tables and the tables a hook reported.
pub(crate) fn with_extra_tables(base: &[&str], extra: &[String]) -> Vec<String> {
    let mut out: Vec<String> = base.iter().map(|t| t.to_string()).collect();
    for t in extra {
        if !out.contains(t) {
            out.push(t.clone());
        }
    }
    out
}

/// A row as node-postgres returns it (`{ ...row }`): TEXT → string, INT2/INT4/INT8 → number
/// (vm2 parses INT8 as a JS number), FLOAT → number, BOOL → boolean, NULL → null.
pub(crate) fn row_json(row: &tokio_postgres::Row) -> serde_json::Map<String, serde_json::Value> {
    use serde_json::Value;
    use tokio_postgres::types::Type;
    let mut m = serde_json::Map::new();
    for (i, col) in row.columns().iter().enumerate() {
        let t = col.type_();
        let v = if *t == Type::INT4 {
            row.get::<_, Option<i32>>(i).map(Value::from)
        } else if *t == Type::INT8 {
            row.get::<_, Option<i64>>(i).map(Value::from)
        } else if *t == Type::INT2 {
            row.get::<_, Option<i16>>(i).map(Value::from)
        } else if *t == Type::FLOAT8 {
            row.get::<_, Option<f64>>(i)
                .map(crate::jscompat_local::number_value)
        } else if *t == Type::FLOAT4 {
            row.get::<_, Option<f32>>(i)
                .map(|f| crate::jscompat_local::number_value(f as f64))
        } else if *t == Type::BOOL {
            row.get::<_, Option<bool>>(i).map(Value::Bool)
        } else {
            row.try_get::<_, Option<String>>(i)
                .ok()
                .flatten()
                .map(Value::String)
        };
        m.insert(col.name().to_string(), v.unwrap_or(Value::Null));
    }
    m
}

/// A JS value bound to a TEXT parameter the way node-postgres sends it (`String(v)`; objects
/// and arrays as JSON).
pub(crate) fn text_param(v: Option<&serde_json::Value>) -> Option<String> {
    use serde_json::Value;
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(v @ (Value::Object(_) | Value::Array(_))) => {
            Some(crate::jscompat_local::json_stringify(v))
        }
        Some(v) => Some(crate::jscompat_local::to_js_string(v)),
    }
}

/// `crypto.randomBytes(n).toString('hex')`.
pub(crate) fn random_hex(n: usize) -> String {
    use aes_gcm::aead::OsRng;
    use aes_gcm::aead::rand_core::RngCore;
    let mut b = vec![0u8; n];
    OsRng.fill_bytes(&mut b);
    hex::encode(b)
}

pub(crate) fn committed_tables<T>(value: T, tables: &[String]) -> Committed<T> {
    let refs: Vec<&str> = tables.iter().map(String::as_str).collect();
    committed(value, &refs)
}

/// Retries a unit of work that hit a deadlock / serialization failure (at most 3 attempts).
pub(crate) async fn retry_conflicts<T, F, Fut>(mut f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut attempt = 0;
    loop {
        match f().await {
            Err(e) if e.is_retryable_conflict() && attempt < 3 => {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(5 * attempt)).await;
            }
            other => return other,
        }
    }
}

/// Clamp a list limit like `Math.min(500, Math.max(1, Number(limit) || 200))`.
pub(crate) fn clamp_limit(limit: Option<i64>, default: i64, max: i64) -> i64 {
    match limit {
        Some(n) if n != 0 => n.clamp(1, max),
        _ => default,
    }
}
