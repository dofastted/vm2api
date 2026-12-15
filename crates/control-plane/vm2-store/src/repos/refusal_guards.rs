//! `refusal_guards`: remembered refusal fingerprints + user-text MinHash signatures. Port of
//! `src/lib/db/repos/refusal-guards-repo.mjs`.
//!
//! Lookups (`get`, `nearest`) are served from an in-process snapshot of all active rows,
//! reloaded at most every 60 s and dropped on any `risk:guards:` invalidation (local or NOTIFY).
//! Writes are single atomic statements; `remember` returns the row as stored (`RETURNING *`)
//! and patches the warm snapshot under its lock instead of forcing a reload.

use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{js_trim, parse_date_ms, utf16_prefix};
use crate::repos::clamp_limit;
use crate::repos::similarity::{REFUSAL_SIMILARITY, decode_signature, signature_similarity};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio_postgres::Row;

pub const SNAPSHOT_TTL_MS: i64 = 60_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GuardRecord {
    pub fingerprint: String,
    pub model: String,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub hit_count: i64,
    pub source_request_id: Option<String>,
    pub error_message: Option<String>,
    pub preview: Option<String>,
    pub expires_at: Option<String>,
}

impl GuardRecord {
    fn from_row(r: &Row) -> Self {
        GuardRecord {
            fingerprint: r.get("fingerprint"),
            model: r.get("model"),
            first_seen_at: r.get("first_seen_at"),
            last_seen_at: r.get("last_seen_at"),
            hit_count: r.get("hit_count"),
            source_request_id: r.get("source_request_id"),
            error_message: r.get("error_message"),
            preview: r.get("preview"),
            expires_at: r
                .get::<_, Option<String>>("expires_at")
                .filter(|e| !e.is_empty()),
        }
    }
    fn expires_at_ms(&self) -> Option<i64> {
        self.expires_at.as_deref().and_then(parse_date_ms)
    }
}

/// `nearest()` hit: the record plus its similarity score.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GuardMatch {
    #[serde(flatten)]
    pub record: GuardRecord,
    pub score: f64,
}

struct Snapshot {
    loaded_at: i64,
    revision: u64,
    by_fp: HashMap<String, (GuardRecord, Option<i64>)>,
    signatures: Vec<(String, Vec<u32>, Option<i64>)>,
}

/// Shared snapshot slot (one per store); cleared by invalidation listeners.
#[derive(Default)]
pub struct GuardSnapshotCell {
    snap: Mutex<Option<Arc<Mutex<Snapshot>>>>,
    revision: std::sync::atomic::AtomicU64,
}

impl GuardSnapshotCell {
    pub fn clear(&self) {
        *self.snap.lock() = None;
    }
}

fn expired(exp: Option<i64>, now: i64) -> bool {
    exp.is_some_and(|e| e <= now)
}

/// Arguments of `remember`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RememberInput {
    pub fingerprint: String,
    pub model: Option<String>,
    pub request_id: Option<String>,
    pub error_message: Option<String>,
    pub preview: Option<String>,
    pub expires_at: Option<String>,
    pub signature: Option<String>,
}

pub struct RefusalGuardsRepo {
    store: Store,
}

impl RefusalGuardsRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    fn cell(&self) -> &GuardSnapshotCell {
        &self.store.inner.guards
    }

    /// Current snapshot, reloading when missing or older than 60 s.
    async fn snapshot(&self, now: i64) -> Result<Arc<Mutex<Snapshot>>> {
        if let Some(s) = self.cell().snap.lock().clone() {
            if now - s.lock().loaded_at < SNAPSHOT_TTL_MS {
                return Ok(s);
            }
        }
        let now_iso = crate::jscompat_local::iso_from_ms(now);
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT fingerprint, model, first_seen_at, last_seen_at, hit_count,
              source_request_id, error_message, preview, expires_at, signature
       FROM refusal_guards
       WHERE expires_at IS NULL OR expires_at > $1",
                &[&now_iso],
            )
            .await?;
        let mut by_fp = HashMap::new();
        let mut signatures = Vec::new();
        for r in &rows {
            let rec = GuardRecord::from_row(r);
            let exp = rec.expires_at_ms();
            if expired(exp, now) {
                continue;
            }
            if let Some(sig) = decode_signature(r.get::<_, Option<&str>>("signature")) {
                signatures.push((rec.fingerprint.clone(), sig, exp));
            }
            by_fp.insert(rec.fingerprint.clone(), (rec, exp));
        }
        let revision = self
            .cell()
            .revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let snap = Arc::new(Mutex::new(Snapshot {
            loaded_at: now,
            revision,
            by_fp,
            signatures,
        }));
        *self.cell().snap.lock() = Some(snap.clone());
        Ok(snap)
    }

    /// Snapshot revision (increments on each reload).
    pub async fn snapshot_revision(&self) -> Result<u64> {
        let s = self.snapshot(self.store.now_ms()).await?;
        let r = s.lock().revision;
        Ok(r)
    }

    /// Exact fingerprint lookup from the snapshot; an expired hit is deleted.
    pub async fn get(&self, fingerprint: &str) -> Result<Option<GuardRecord>> {
        if fingerprint.is_empty() {
            return Ok(None);
        }
        let now = self.store.now_ms();
        let snap = self.snapshot(now).await?;
        let entry = snap.lock().by_fp.get(fingerprint).cloned();
        match entry {
            None => Ok(None),
            Some((_, exp)) if expired(exp, now) => {
                self.remove(fingerprint).await?;
                Ok(None)
            }
            Some((rec, _)) => Ok(Some(rec)),
        }
    }

    /// `remember(...)`: upsert, keep first-seen details, merge expiry (NULL = forever wins).
    pub async fn remember(&self, input: &RememberInput) -> Result<Option<GuardRecord>> {
        let fp = js_trim(&input.fingerprint).to_string();
        if fp.is_empty() {
            return Ok(None);
        }
        let now_ms = self.store.now_ms();
        let now = crate::jscompat_local::iso_from_ms(now_ms);
        let model = input.model.clone().unwrap_or_default();
        let err = input
            .error_message
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| utf16_prefix(s, 500).into_owned());
        let preview = input
            .preview
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| utf16_prefix(s, 240).into_owned());
        let exp = input.expires_at.clone().filter(|s| !s.is_empty());
        let sig = input.signature.clone().filter(|s| !s.is_empty());
        let c = self.store.db().write().await?;
        let row = c
            .query_one(
                "INSERT INTO refusal_guards (
        fingerprint, model, first_seen_at, last_seen_at, hit_count,
        source_request_id, error_message, preview, expires_at, signature
      ) VALUES ($1, $2, $3, $4, 0, $5, $6, $7, $8, $9)
      ON CONFLICT(fingerprint) DO UPDATE SET
        last_seen_at = excluded.last_seen_at,
        error_message = COALESCE(excluded.error_message, refusal_guards.error_message),
        preview = COALESCE(excluded.preview, refusal_guards.preview),
        signature = COALESCE(excluded.signature, refusal_guards.signature),
        expires_at = CASE
          WHEN refusal_guards.expires_at IS NULL THEN NULL
          WHEN excluded.expires_at IS NULL THEN NULL
          ELSE excluded.expires_at
        END
      RETURNING *",
                &[
                    &fp,
                    &model,
                    &now,
                    &now,
                    &input.request_id,
                    &err,
                    &preview,
                    &exp,
                    &sig,
                ],
            )
            .await?;
        drop(c);
        let rec = GuardRecord::from_row(&row);
        let stored_sig = decode_signature(row.get::<_, Option<&str>>("signature"));
        let exp_ms = rec.expires_at_ms();
        let is_expired = expired(exp_ms, now_ms);
        if let Some(s) = self.cell().snap.lock().clone() {
            let mut g = s.lock();
            g.signatures.retain(|(f, _, _)| f != &fp);
            if is_expired {
                g.by_fp.remove(&fp);
            } else {
                g.by_fp.insert(fp.clone(), (rec.clone(), exp_ms));
                if let Some(sig) = stored_sig {
                    g.signatures.push((fp.clone(), sig, exp_ms));
                }
            }
        }
        Ok(if is_expired { None } else { Some(rec) })
    }

    /// `hit` / `recordHit`: atomic counter bump; the warm snapshot is patched too.
    pub async fn hit(&self, fingerprint: &str) -> Result<Option<GuardRecord>> {
        let now = self.store.now_iso();
        self.hit_at(fingerprint, now).await
    }

    /// [`Self::hit`] with the hit time taken by the caller: a write queued behind other
    /// writes still records when the hit happened (Node stamps it synchronously).
    pub async fn hit_at(&self, fingerprint: &str, now: String) -> Result<Option<GuardRecord>> {
        let fp = js_trim(fingerprint);
        if fp.is_empty() {
            return Ok(None);
        }
        let c = self.store.db().write().await?;
        let row = c
            .query_opt(
                "UPDATE refusal_guards SET hit_count = hit_count + 1, last_seen_at = $1 WHERE fingerprint = $2 RETURNING *",
                &[&now, &fp],
            )
            .await?;
        drop(c);
        if let Some(r) = &row {
            let rec = GuardRecord::from_row(r);
            if let Some(s) = self.cell().snap.lock().clone() {
                let mut g = s.lock();
                if let Some(entry) = g.by_fp.get_mut(fp) {
                    entry.0.hit_count = rec.hit_count;
                    entry.0.last_seen_at = rec.last_seen_at.clone();
                    return Ok(Some(entry.0.clone()));
                }
            }
        }
        self.get(fp).await
    }

    /// Highest stored signature at or above `threshold` (from the snapshot).
    pub async fn nearest(
        &self,
        signature: &[u32],
        threshold: Option<f64>,
    ) -> Result<Option<GuardMatch>> {
        if signature.is_empty() {
            return Ok(None);
        }
        let threshold = threshold.unwrap_or(REFUSAL_SIMILARITY);
        let now = self.store.now_ms();
        let snap = self.snapshot(now).await?;
        let mut best: Option<(String, f64)> = None;
        {
            let g = snap.lock();
            for (fp, sig, exp) in &g.signatures {
                if expired(*exp, now) {
                    continue;
                }
                let score = signature_similarity(Some(signature), Some(sig));
                if score < threshold {
                    continue;
                }
                if best.as_ref().is_none_or(|(_, b)| score > *b) {
                    best = Some((fp.clone(), score));
                }
                if score == 1.0 {
                    break;
                }
            }
        }
        let Some((fp, score)) = best else {
            return Ok(None);
        };
        Ok(self
            .get(&fp)
            .await?
            .map(|record| GuardMatch { record, score }))
    }

    /// `nearest` with the encoded signature string.
    pub async fn nearest_encoded(
        &self,
        signature: &str,
        threshold: Option<f64>,
    ) -> Result<Option<GuardMatch>> {
        match decode_signature(Some(signature)) {
            Some(sig) => self.nearest(&sig, threshold).await,
            None => Ok(None),
        }
    }

    pub async fn list(&self, limit: Option<i64>) -> Result<Vec<GuardRecord>> {
        let n = clamp_limit(limit, 200, 500);
        let now = self.store.now_iso();
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                "SELECT fingerprint, model, first_seen_at, last_seen_at, hit_count,
                source_request_id, error_message, preview, expires_at
         FROM refusal_guards
         WHERE expires_at IS NULL OR expires_at > $1
         ORDER BY last_seen_at DESC, fingerprint
         LIMIT $2",
                &[&now, &n],
            )
            .await?;
        Ok(rows.iter().map(GuardRecord::from_row).collect())
    }

    pub async fn count(&self) -> Result<i64> {
        let now = self.store.now_iso();
        let c = self.store.db().hot().await?;
        Ok(c.query_one(
            "SELECT COUNT(*) AS n FROM refusal_guards WHERE expires_at IS NULL OR expires_at > $1",
            &[&now],
        )
        .await?
        .get(0))
    }

    /// Bounded GC of expired rows (`pruneExpired`).
    pub async fn prune_expired(&self, limit: Option<i64>) -> Result<u64> {
        let n = match limit {
            Some(l) if l != 0 => l.clamp(1, 5_000),
            _ => 500,
        };
        let now_ms = self.store.now_ms();
        let cutoff = crate::jscompat_local::iso_from_ms(now_ms);
        let c = self.store.db().write().await?;
        let deleted = c
            .execute(
                "DELETE FROM refusal_guards
         WHERE fingerprint IN (
           SELECT fingerprint FROM refusal_guards
           WHERE expires_at IS NOT NULL AND expires_at <= $1
           ORDER BY expires_at ASC
           LIMIT $2
         )",
                &[&cutoff, &n],
            )
            .await?;
        drop(c);
        if deleted > 0 {
            if let Some(s) = self.cell().snap.lock().clone() {
                let mut g = s.lock();
                g.by_fp.retain(|_, (_, e)| !expired(*e, now_ms));
                g.signatures.retain(|(_, _, e)| !expired(*e, now_ms));
            }
        }
        Ok(deleted)
    }

    pub async fn remove(&self, fingerprint: &str) -> Result<bool> {
        let fp = js_trim(fingerprint);
        if fp.is_empty() {
            return Ok(false);
        }
        let c = self.store.db().write().await?;
        let n = c
            .execute("DELETE FROM refusal_guards WHERE fingerprint = $1", &[&fp])
            .await?;
        drop(c);
        if n > 0 {
            self.store.cache().on_tables_mutated(&["refusal_guards"]);
        }
        Ok(n > 0)
    }

    pub async fn clear(&self) -> Result<u64> {
        let c = self.store.db().write().await?;
        let n = c.execute("DELETE FROM refusal_guards", &[]).await?;
        drop(c);
        self.store.cache().on_tables_mutated(&["refusal_guards"]);
        Ok(n)
    }
}
