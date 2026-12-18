//! `thinking_signature_owners`: which account produced a signed thinking block (first writer
//! wins), so a conversation that moves to another account can drop foreign thinking. Port of the
//! PostgreSQL paths of `src/lib/pool/thinking-owner.mjs` (`thinkingSignatureKey`, `ownersOfAsync`,
//! `record`, `_scheduleRefresh`). The in-process caches (positive 10 min, negative 60 s, refresh
//! throttle 60 s) are kept here so the request path stays off the database for known keys.

use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{js_trim, utf16_len};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};

pub const EDGE: usize = 100;
pub const MIN_SIGNATURE: usize = 24;
pub const TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
pub const PURGE_EVERY_MS: i64 = 60 * 60 * 1000;
pub const REFRESH_AFTER_MS: i64 = 24 * 60 * 60 * 1000;
pub const OWNER_CACHE_TTL_MS: i64 = 10 * 60 * 1000;
pub const NEG_CACHE_TTL_MS: i64 = 60_000;
pub const NEG_CACHE_MAX_ITEMS: usize = 16_384;
pub const REFRESH_THROTTLE_MS: i64 = 60 * 1000;
const QUERY_BATCH_CHUNK: usize = 500;

/// `thinkingSignatureKey(block)`: 32 hex chars of `sha256("<len>:<material>")`, where material is
/// the whole signature (≤ 200 UTF-16 units) or its first + last 100 units; `None` when the block
/// carries no usable signature (< 24 units after trim).
pub fn thinking_signature_key(block: &serde_json::Value) -> Option<String> {
    let raw = match block.get("type").and_then(|t| t.as_str()) {
        Some("thinking") => block.get("signature"),
        Some("redacted_thinking") => block.get("data"),
        _ => None,
    };
    let s = match raw {
        Some(v) if crate::jscompat_local::truthy(v) => crate::jscompat_local::to_js_string(v),
        _ => String::new(),
    };
    let sig = js_trim(&s);
    let len = utf16_len(sig);
    if len < MIN_SIGNATURE {
        return None;
    }
    let units: Vec<u16> = sig.encode_utf16().collect();
    let material: Vec<u16> = if len <= EDGE * 2 {
        units
    } else {
        units[..EDGE]
            .iter()
            .chain(units[len - EDGE..].iter())
            .copied()
            .collect()
    };
    // Lone surrogates from the cut become U+FFFD when Node hashes the string as UTF-8.
    let material = String::from_utf16_lossy(&material);
    let digest = Sha256::digest(format!("{len}:{material}").as_bytes());
    Some(hex::encode(digest)[..32].to_string())
}

#[derive(Default)]
pub struct OwnerCaches {
    owners: Mutex<HashMap<String, (String, i64)>>,
    negative: Mutex<HashMap<String, i64>>,
    last_refresh: Mutex<HashMap<String, i64>>,
    last_purge: Mutex<i64>,
}

impl OwnerCaches {
    pub fn clear(&self) {
        self.owners.lock().clear();
        self.negative.lock().clear();
        self.last_refresh.lock().clear();
    }
}

pub struct ThinkingOwnersRepo {
    store: Store,
}

fn unique(keys: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for k in keys {
        if !k.is_empty() && !out.contains(k) {
            out.push(k.clone());
        }
    }
    out
}

impl ThinkingOwnersRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    fn caches(&self) -> &OwnerCaches {
        &self.store.inner.thinking_owners
    }

    /// `clearLocalCaches()`.
    pub fn clear_caches(&self) {
        self.caches().clear();
    }

    /// `ownersOfAsync(keys, now)`: key → account for keys with a record (cache, then one
    /// `= ANY($1)` query per 500 keys). Found keys older than a day get their `created_at`
    /// refreshed (throttled to once a minute per key).
    pub async fn owners_of(
        &self,
        keys: &[String],
        now: Option<i64>,
    ) -> Result<BTreeMap<String, String>> {
        let now = now.unwrap_or_else(|| self.store.now_ms());
        let mut found = BTreeMap::new();
        let mut missing = Vec::new();
        {
            let owners = self.caches().owners.lock();
            let neg = self.caches().negative.lock();
            for k in unique(keys) {
                if let Some((acct, exp)) = owners.get(&k) {
                    if *exp > now {
                        found.insert(k, acct.clone());
                        continue;
                    }
                }
                if neg.get(&k).is_some_and(|exp| *exp > now) {
                    continue;
                }
                missing.push(k);
            }
        }
        if !missing.is_empty() {
            let c = self.store.db().hot().await?;
            for chunk in missing.chunks(QUERY_BATCH_CHUNK) {
                for r in c
                    .query(
                        "SELECT key, account_id FROM thinking_signature_owners WHERE key = ANY($1::text[])",
                        &[&chunk.to_vec()],
                    )
                    .await?
                {
                    found.insert(r.get(0), r.get(1));
                }
            }
            let mut owners = self.caches().owners.lock();
            let mut neg = self.caches().negative.lock();
            for k in &missing {
                match found.get(k) {
                    Some(a) => {
                        neg.remove(k);
                        if owners.len() >= 32_768 {
                            owners.retain(|_, (_, exp)| *exp > now);
                            if owners.len() >= 32_768 {
                                owners.clear();
                            }
                        }
                        owners.insert(k.clone(), (a.clone(), now + OWNER_CACHE_TTL_MS));
                    }
                    None => {
                        if neg.len() >= NEG_CACHE_MAX_ITEMS {
                            neg.clear();
                        }
                        neg.insert(k.clone(), now + NEG_CACHE_TTL_MS);
                    }
                }
            }
        }
        if !found.is_empty() {
            let keys: Vec<String> = found.keys().cloned().collect();
            self.refresh(&keys, now).await?;
        }
        Ok(found)
    }

    /// `_scheduleRefresh`: bump `created_at` of rows older than a day (throttled per key).
    async fn refresh(&self, keys: &[String], now: i64) -> Result<()> {
        let to_refresh: Vec<String> = {
            let mut last = self.caches().last_refresh.lock();
            let list: Vec<String> = keys
                .iter()
                .filter(|k| now - last.get(*k).copied().unwrap_or(0) >= REFRESH_THROTTLE_MS)
                .cloned()
                .collect();
            for k in &list {
                last.insert(k.clone(), now);
            }
            if last.len() > 8192 {
                last.clear();
            }
            list
        };
        if to_refresh.is_empty() {
            return Ok(());
        }
        let cutoff = now - REFRESH_AFTER_MS;
        let c = self.store.db().write().await?;
        for chunk in to_refresh.chunks(QUERY_BATCH_CHUNK) {
            c.execute(
                "UPDATE thinking_signature_owners SET created_at = $1::bigint WHERE key = ANY($2::text[]) AND created_at < $3::bigint",
                &[&now, &chunk.to_vec(), &cutoff],
            )
            .await?;
        }
        Ok(())
    }

    /// `record(keys, accountId, now)`: first writer wins (`ON CONFLICT DO NOTHING`); purges rows
    /// older than 30 days at most once an hour.
    pub async fn record(&self, keys: &[String], account_id: &str, now: Option<i64>) -> Result<()> {
        let now = now.unwrap_or_else(|| self.store.now_ms());
        let keys = unique(keys);
        if keys.is_empty() || account_id.is_empty() {
            return Ok(());
        }
        {
            // Only the negative entries are dropped: the stored owner (first writer) is cached when
            // it is read back, never assumed from this claim (another process may have won).
            let mut neg = self.caches().negative.lock();
            for k in &keys {
                neg.remove(k);
            }
        }
        let do_purge = {
            let mut lp = self.caches().last_purge.lock();
            let due = now - *lp >= PURGE_EVERY_MS;
            if due {
                *lp = now;
            }
            due
        };
        let c = self.store.db().write().await?;
        for chunk in keys.chunks(QUERY_BATCH_CHUNK) {
            c.execute(
                "INSERT INTO thinking_signature_owners (key, account_id, created_at) SELECT v.key, $2::text, $3::bigint \
                 FROM UNNEST($1::text[]) AS v(key) ON CONFLICT (key) DO NOTHING",
                &[&chunk.to_vec(), &account_id, &now],
            )
            .await?;
        }
        if do_purge {
            c.execute(
                "DELETE FROM thinking_signature_owners WHERE created_at < $1::bigint",
                &[&(now - TTL_MS)],
            )
            .await?;
        }
        Ok(())
    }
}
