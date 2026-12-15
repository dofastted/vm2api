//! `policy_device_cooldowns` (fork, migration 900): graduated local cooldowns per client device.
//! Port of `src/lib/db/repos/policy-device-cooldowns-repo.mjs`.
//!
//! Node reads the row, rewrites the `distinct_fingerprints` JSON array in JS and upserts the
//! whole row with no transaction (safe only on its single thread; data.md 难点 1). Here each
//! `record_violation` / `start_upstream_cooldown` is one transaction holding the per-device
//! advisory lock `(hashtext('vm2store:policy_device_cooldowns'), hashtext(device_id))`, so
//! concurrent strikes for one device are applied one after another and none is lost. The
//! array logic itself is a line-by-line port (order, de-duplication, truncation to the last 10).

use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{
    EPOCH_ISO, iso_from_ms, js_trim, number_value, parse_date_ms, to_number, utf16_prefix,
};
use crate::repos::retry_conflicts;
use crate::repos::similarity::{
    REFUSAL_SIMILARITY, SHORT_ASK_SIMILARITY, decode_signature, gram_similarity,
    signature_similarity,
};
use deadpool_postgres::GenericClient;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio_postgres::Row;

/// `LOCAL_COOLDOWN_CONFIG` (`src/lib/protocol/policy-rollout.mjs:24`).
pub const DISTINCT_FINGERPRINTS_THRESHOLD: i64 = 2;
pub const WINDOW_MS: i64 = 60 * 60 * 1000;
pub const COOLDOWN_MS: i64 = 30 * 60 * 1000;
pub const MAX_FINGERPRINTS_RECORDED: usize = 10;
pub const MAX_ROWS: i64 = 1000;
/// `UPSTREAM_REFUSAL_COOLDOWN_MS`.
pub const UPSTREAM_REFUSAL_COOLDOWN_MS: i64 = 30 * 60 * 1000;

const LOCK_SQL: &str =
    "SELECT pg_advisory_xact_lock(hashtext('vm2store:policy_device_cooldowns'), hashtext($1))";

const UPSERT_SQL: &str = "INSERT INTO policy_device_cooldowns (
        device_id, first_seen_at, last_seen_at, cooldown_expires_at, hit_count, strike_count,
        distinct_fingerprints, last_category, last_reason
      ) VALUES ($1, $2, $3, $4, 0, $5, $6, $7, $8)
      ON CONFLICT(device_id) DO UPDATE SET
        last_seen_at = excluded.last_seen_at,
        cooldown_expires_at = excluded.cooldown_expires_at,
        strike_count = excluded.strike_count,
        distinct_fingerprints = excluded.distinct_fingerprints,
        last_category = excluded.last_category,
        last_reason = excluded.last_reason";

/// `rowToRec` shape. `distinct_fingerprints` is whatever JSON was stored (normally an array of
/// `{ fp, ts, sig?, grams?, ask?, upstream? }`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CooldownRecord {
    pub device_id: String,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub cooldown_expires_at: String,
    pub hit_count: i64,
    pub strike_count: i64,
    pub distinct_fingerprints: Value,
    pub last_category: Option<String>,
    pub last_reason: Option<String>,
}

impl CooldownRecord {
    fn from_row(r: &Row) -> Self {
        let raw: Option<String> = r.get("distinct_fingerprints");
        let fps =
            serde_json::from_str::<Value>(raw.as_deref().filter(|s| !s.is_empty()).unwrap_or("[]"))
                .unwrap_or_else(|_| Value::Array(Vec::new()));
        CooldownRecord {
            device_id: r.get("device_id"),
            first_seen_at: r.get("first_seen_at"),
            last_seen_at: r.get("last_seen_at"),
            cooldown_expires_at: r.get("cooldown_expires_at"),
            hit_count: r.get("hit_count"),
            strike_count: r.get("strike_count"),
            distinct_fingerprints: fps,
            last_category: r
                .get::<_, Option<String>>("last_category")
                .filter(|s| !s.is_empty()),
            last_reason: r
                .get::<_, Option<String>>("last_reason")
                .filter(|s| !s.is_empty()),
        }
    }

    fn entries(&self) -> &[Value] {
        self.distinct_fingerprints
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// `hasUpstreamMarker(rec)`.
    pub fn has_upstream_marker(&self) -> bool {
        self.entries()
            .iter()
            .any(|e| e.get("upstream") == Some(&Value::Bool(true)))
    }

    /// The test `get()` applies (threshold met or upstream marker present).
    fn counts_as_cooldown(&self) -> bool {
        self.strike_count >= DISTINCT_FINGERPRINTS_THRESHOLD || self.has_upstream_marker()
    }
}

/// Arguments of `recordViolation`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ViolationInput {
    pub device_id: String,
    pub fingerprint: Option<String>,
    pub signature: Option<String>,
    pub grams: Option<String>,
    pub ask: Option<String>,
    pub heads: Option<Vec<Value>>,
    pub category: Option<String>,
    pub reason: Option<String>,
    pub window_ms: Option<i64>,
    pub cooldown_ms: Option<i64>,
    pub threshold: Option<i64>,
}

/// `recordViolation` result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViolationOutcome {
    pub in_cooldown: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub started: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub strike_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub fingerprint: Option<Option<String>>,
    pub record: Option<CooldownRecord>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub capacity: Option<bool>,
}

/// `startUpstreamCooldown` result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UpstreamOutcome {
    pub started: bool,
    pub record: Option<CooldownRecord>,
}

/// Normalise one stored entry for `recordViolation` (`map` + `filter` in Node).
fn normalize_entry(item: &Value, now_ms: i64) -> Option<Map<String, Value>> {
    match item {
        Value::String(s) => {
            let mut m = Map::new();
            m.insert("fp".into(), Value::String(s.clone()));
            m.insert("ts".into(), Value::from(now_ms));
            Some(m)
        }
        Value::Object(o) => {
            let fp = o.get("fp")?;
            if !crate::jscompat_local::truthy(fp) {
                return None;
            }
            let mut m = Map::new();
            m.insert(
                "fp".into(),
                Value::String(crate::jscompat_local::to_js_string(fp)),
            );
            let ts = o.get("ts").map(to_number).unwrap_or(f64::NAN);
            let ts = if ts.is_nan() || ts == 0.0 {
                now_ms as f64
            } else {
                ts
            };
            m.insert("ts".into(), number_value(ts));
            for k in ["sig", "grams", "ask"] {
                if let Some(Value::String(s)) = o.get(k) {
                    m.insert(k.into(), Value::String(s.clone()));
                }
            }
            if o.get("upstream") == Some(&Value::Bool(true)) {
                m.insert("upstream".into(), Value::Bool(true));
            }
            Some(m)
        }
        _ => None,
    }
}

fn entry_ts(e: &Map<String, Value>) -> f64 {
    e.get("ts").and_then(Value::as_f64).unwrap_or(f64::NAN)
}

/// `entry.upstream` truthiness (Node tests it loosely everywhere except `hasUpstreamMarker`).
fn is_upstream(e: &Map<String, Value>) -> bool {
    e.get("upstream").is_some_and(crate::jscompat_local::truthy)
}

/// `localStrikes(entries)`.
fn local_strikes(entries: &[Map<String, Value>]) -> i64 {
    entries.iter().filter(|e| !is_upstream(e)).count() as i64
}

fn clip80(v: Option<&str>) -> Option<String> {
    v.filter(|s| !s.is_empty())
        .map(|s| utf16_prefix(s, 80).into_owned())
}

async fn get_raw<C: GenericClient>(c: &C, id: &str) -> Result<Option<CooldownRecord>> {
    Ok(c.query_opt(
        "SELECT * FROM policy_device_cooldowns WHERE device_id = $1",
        &[&id],
    )
    .await?
    .as_ref()
    .map(CooldownRecord::from_row))
}

/// `get(deviceId, nowIso)` on a row: active cooldown only.
fn active_only(rec: Option<CooldownRecord>, now_iso: &str) -> Option<CooldownRecord> {
    let rec = rec?;
    if !rec.cooldown_expires_at.is_empty() && rec.cooldown_expires_at.as_str() <= now_iso {
        return None;
    }
    rec.counts_as_cooldown().then_some(rec)
}

async fn count_rows<C: GenericClient>(c: &C) -> Result<i64> {
    Ok(
        c.query_one("SELECT COUNT(*) AS n FROM policy_device_cooldowns", &[])
            .await?
            .get(0),
    )
}

async fn prune_lru<C: GenericClient>(c: &C, now_iso: &str, n: i64) -> Result<u64> {
    Ok(c.execute(
        "DELETE FROM policy_device_cooldowns
      WHERE device_id IN (
        SELECT device_id FROM policy_device_cooldowns
        WHERE cooldown_expires_at <= $1
        ORDER BY last_seen_at ASC LIMIT $2
      )",
        &[&now_iso, &n],
    )
    .await?)
}

/// `prune(nowIso, windowMs)`: best effort (wrapped in a savepoint inside transactions).
async fn prune(
    tx: &mut deadpool_postgres::Transaction<'_>,
    now_iso: &str,
    window_ms: i64,
) -> Result<()> {
    let sp = tx.savepoint("vm2store_prune").await?;
    let res: Result<()> = async {
        let cutoff = iso_from_ms(parse_date_ms(now_iso).unwrap_or(0) - window_ms);
        sp.execute(
            "DELETE FROM policy_device_cooldowns WHERE cooldown_expires_at <= $1 AND last_seen_at <= $2",
            &[&now_iso, &cutoff],
        )
        .await?;
        let total = count_rows(&sp).await?;
        if total > MAX_ROWS {
            prune_lru(&sp, now_iso, total - MAX_ROWS).await?;
        }
        Ok(())
    }
    .await;
    match res {
        Ok(()) => sp.commit().await?,
        Err(_) => sp.rollback().await?,
    }
    Ok(())
}

pub struct PolicyDeviceCooldownsRepo {
    store: Store,
}

impl PolicyDeviceCooldownsRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// The record only while the device is cooling down right now.
    pub async fn get(&self, device_id: &str) -> Result<Option<CooldownRecord>> {
        let id = js_trim(device_id);
        if id.is_empty() {
            return Ok(None);
        }
        let now_iso = self.store.now_iso();
        let c = self.store.db().hot().await?;
        Ok(active_only(get_raw(&c, id).await?, &now_iso))
    }

    /// The row as stored (no cooldown test).
    pub async fn get_raw(&self, device_id: &str) -> Result<Option<CooldownRecord>> {
        let id = js_trim(device_id);
        if id.is_empty() {
            return Ok(None);
        }
        let c = self.store.db().hot().await?;
        get_raw(&c, id).await
    }

    /// `recordViolation(...)`.
    pub async fn record_violation(&self, input: &ViolationInput) -> Result<ViolationOutcome> {
        let id = js_trim(&input.device_id).to_string();
        if id.is_empty() {
            return Ok(ViolationOutcome {
                in_cooldown: false,
                started: None,
                strike_count: None,
                fingerprint: None,
                record: None,
                capacity: None,
            });
        }
        let now_ms = self.store.now_ms();
        retry_conflicts(|| self.record_violation_tx(&id, input, now_ms)).await
    }

    async fn record_violation_tx(
        &self,
        id: &str,
        input: &ViolationInput,
        now_ms: i64,
    ) -> Result<ViolationOutcome> {
        let window_ms = input.window_ms.unwrap_or(WINDOW_MS);
        let cooldown_ms = input.cooldown_ms.unwrap_or(COOLDOWN_MS);
        let threshold = input.threshold.unwrap_or(DISTINCT_FINGERPRINTS_THRESHOLD);
        let now_iso = iso_from_ms(now_ms);
        let mut conn = self.store.db().write().await?;
        let mut tx = conn.transaction().await?;
        tx.execute(LOCK_SQL, &[&id]).await?;
        prune(&mut tx, &now_iso, window_ms).await?;
        let rec = get_raw(&tx, id).await?;
        if rec.is_none() && count_rows(&tx).await? >= MAX_ROWS {
            tx.commit().await?;
            return Ok(ViolationOutcome {
                in_cooldown: false,
                started: None,
                strike_count: None,
                fingerprint: None,
                record: None,
                capacity: Some(true),
            });
        }
        let fp: Option<String> = input
            .fingerprint
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| js_trim(s).to_string());
        let mut entries: Vec<Map<String, Value>> = rec
            .as_ref()
            .map(|r| {
                r.entries()
                    .iter()
                    .filter_map(|e| normalize_entry(e, now_ms))
                    .collect()
            })
            .unwrap_or_default();
        entries.retain(|e| (now_ms as f64 - entry_ts(e)) <= window_ms as f64);

        let mut is_new = false;
        let mut strike_fp: Option<String> = None;
        if let Some(fp) = fp.as_deref().filter(|s| !s.is_empty()) {
            let sig = decode_signature(input.signature.as_deref());
            let folded: Vec<&str> = input
                .heads
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter_map(Value::as_str)
                .collect();
            let grams = input.grams.as_deref().filter(|g| !g.is_empty());
            let existing = entries.iter().find(|e| {
                !is_upstream(e)
                    && (e.get("fp").and_then(Value::as_str) == Some(fp)
                        || sig.as_ref().is_some_and(|s| {
                            signature_similarity(
                                Some(s),
                                decode_signature(e.get("sig").and_then(Value::as_str)).as_deref(),
                            ) >= REFUSAL_SIMILARITY
                        })
                        || grams.is_some_and(|g| {
                            gram_similarity(Some(g), e.get("grams").and_then(Value::as_str))
                                >= SHORT_ASK_SIMILARITY
                        })
                        || e.get("ask")
                            .and_then(Value::as_str)
                            .filter(|a| !a.is_empty())
                            .is_some_and(|a| folded.contains(&a)))
            });
            strike_fp = Some(match existing {
                Some(e) => e
                    .get("fp")
                    .and_then(Value::as_str)
                    .unwrap_or(fp)
                    .to_string(),
                None => fp.to_string(),
            });
            if existing.is_none() {
                let mut entry = Map::new();
                entry.insert("fp".into(), Value::String(fp.to_string()));
                entry.insert("ts".into(), Value::from(now_ms));
                if sig.is_some() {
                    entry.insert(
                        "sig".into(),
                        Value::String(input.signature.clone().unwrap_or_default()),
                    );
                }
                if let Some(g) = grams {
                    entry.insert("grams".into(), Value::String(g.to_string()));
                }
                if let Some(a) = input.ask.as_deref().filter(|a| !a.is_empty()) {
                    entry.insert("ask".into(), Value::String(a.to_string()));
                }
                entries.push(entry);
                is_new = true;
                if entries.len() > MAX_FINGERPRINTS_RECORDED {
                    entries.drain(..entries.len() - MAX_FINGERPRINTS_RECORDED);
                }
            }
        }
        let strike_count = local_strikes(&entries);
        let meets = strike_count >= threshold;
        let mut cooldown_expires_at = rec
            .as_ref()
            .map(|r| r.cooldown_expires_at.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| EPOCH_ISO.to_string());
        if meets && is_new {
            cooldown_expires_at = iso_from_ms(now_ms + cooldown_ms);
        }
        let first_seen_at = rec
            .as_ref()
            .map(|r| r.first_seen_at.clone())
            .unwrap_or_else(|| now_iso.clone());
        let fps_json = crate::jscompat_local::json_stringify(&Value::Array(
            entries.into_iter().map(Value::Object).collect(),
        ));
        tx.execute(
            UPSERT_SQL,
            &[
                &id,
                &first_seen_at,
                &now_iso,
                &cooldown_expires_at,
                &strike_count,
                &fps_json,
                &clip80(input.category.as_deref()),
                &clip80(input.reason.as_deref()),
            ],
        )
        .await?;
        prune(&mut tx, &now_iso, window_ms).await?;
        let raw = get_raw(&tx, id).await?;
        tx.commit().await?;
        let active = active_only(raw.clone(), &now_iso);
        let in_cooldown = active.is_some();
        Ok(ViolationOutcome {
            in_cooldown,
            started: Some(in_cooldown && meets && is_new),
            strike_count: Some(strike_count),
            fingerprint: Some(strike_fp),
            record: active.or(raw),
            capacity: None,
        })
    }

    /// `startUpstreamCooldown(...)`: cool the device down for `cooldown_ms` at once; never shortens
    /// a running cooldown and never counts as a local strike.
    pub async fn start_upstream_cooldown(
        &self,
        device_id: &str,
        fingerprint: Option<&str>,
        cooldown_ms: Option<i64>,
    ) -> Result<Option<UpstreamOutcome>> {
        let id = js_trim(device_id).to_string();
        if id.is_empty() {
            return Ok(None);
        }
        let now_ms = self.store.now_ms();
        let cooldown_ms = cooldown_ms.unwrap_or(UPSTREAM_REFUSAL_COOLDOWN_MS);
        retry_conflicts(|| self.upstream_tx(&id, fingerprint, cooldown_ms, now_ms)).await
    }

    async fn upstream_tx(
        &self,
        id: &str,
        fingerprint: Option<&str>,
        cooldown_ms: i64,
        now_ms: i64,
    ) -> Result<Option<UpstreamOutcome>> {
        let now_iso = iso_from_ms(now_ms);
        let mut conn = self.store.db().write().await?;
        let mut tx = conn.transaction().await?;
        tx.execute(LOCK_SQL, &[&id]).await?;
        prune(&mut tx, &now_iso, WINDOW_MS).await?;
        let rec = get_raw(&tx, id).await?;
        if rec.is_none() && count_rows(&tx).await? >= MAX_ROWS {
            prune_lru(&tx, &now_iso, 1).await?;
            if count_rows(&tx).await? >= MAX_ROWS {
                tx.commit().await?;
                return Ok(None);
            }
        }
        let window_ms = WINDOW_MS.max(cooldown_ms);
        let mut entries: Vec<Map<String, Value>> = rec
            .as_ref()
            .map(|r| {
                r.entries()
                    .iter()
                    .filter_map(|item| {
                        let o = item.as_object()?;
                        if !o.get("fp").is_some_and(crate::jscompat_local::truthy) {
                            return None;
                        }
                        let ts = o.get("ts").map(to_number).unwrap_or(f64::NAN);
                        let ts = if ts.is_nan() { 0.0 } else { ts };
                        ((now_ms as f64 - ts) <= window_ms as f64).then(|| o.clone())
                    })
                    .collect()
            })
            .unwrap_or_default();
        let marker_fp = utf16_prefix(
            fingerprint.filter(|f| !f.is_empty()).unwrap_or("upstream"),
            80,
        )
        .into_owned();
        entries.retain(|e| {
            !(is_upstream(e) && e.get("fp").and_then(Value::as_str) == Some(marker_fp.as_str()))
        });
        let mut marker = Map::new();
        marker.insert("fp".into(), Value::String(marker_fp));
        marker.insert("ts".into(), Value::from(now_ms));
        marker.insert("upstream".into(), Value::Bool(true));
        entries.push(marker);
        if entries.len() > MAX_FINGERPRINTS_RECORDED {
            entries.drain(..entries.len() - MAX_FINGERPRINTS_RECORDED);
        }
        let running = rec.as_ref().is_some_and(|r| {
            !r.cooldown_expires_at.is_empty()
                && r.cooldown_expires_at.as_str() > now_iso.as_str()
                && active_only(Some(r.clone()), &now_iso).is_some()
        });
        let until = iso_from_ms(now_ms + cooldown_ms);
        let expires_at = match &rec {
            Some(r) if running && r.cooldown_expires_at > until => r.cooldown_expires_at.clone(),
            _ => until,
        };
        let strikes = local_strikes(&entries);
        let fps_json = crate::jscompat_local::json_stringify(&Value::Array(
            entries.into_iter().map(Value::Object).collect(),
        ));
        let first_seen = rec
            .as_ref()
            .map(|r| r.first_seen_at.clone())
            .unwrap_or_else(|| now_iso.clone());
        tx.execute(
            UPSERT_SQL,
            &[
                &id,
                &first_seen,
                &now_iso,
                &expires_at,
                &strikes,
                &fps_json,
                &"upstream_refusal",
                &"upstream_refusal",
            ],
        )
        .await?;
        let raw = get_raw(&tx, id).await?;
        tx.commit().await?;
        Ok(Some(UpstreamOutcome {
            started: !running,
            record: active_only(raw.clone(), &now_iso).or(raw),
        }))
    }

    /// `hit(deviceId)`: atomic counter bump, then `get`.
    pub async fn hit(&self, device_id: &str) -> Result<Option<CooldownRecord>> {
        let now = self.store.now_iso();
        self.hit_at(device_id, now).await
    }

    /// [`Self::hit`] with the hit time taken by the caller: a write queued behind other
    /// writes still records when the hit happened (Node stamps it synchronously).
    pub async fn hit_at(&self, device_id: &str, now: String) -> Result<Option<CooldownRecord>> {
        let id = js_trim(device_id);
        if id.is_empty() {
            return Ok(None);
        }
        {
            let c = self.store.db().write().await?;
            c.execute(
                "UPDATE policy_device_cooldowns SET hit_count = hit_count + 1, last_seen_at = $1 WHERE device_id = $2",
                &[&now, &id],
            )
            .await?;
        }
        self.get(id).await
    }

    /// Devices cooling down right now, latest expiry first (`listActive`).
    pub async fn list_active(&self, limit: Option<i64>) -> Result<Vec<CooldownRecord>> {
        let n = match limit {
            Some(l) if l != 0 => l.clamp(1, 500),
            _ => 200,
        };
        let now = self.store.now_iso();
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                "SELECT * FROM policy_device_cooldowns
      WHERE cooldown_expires_at > $1
      ORDER BY cooldown_expires_at DESC, device_id LIMIT $2",
                &[&now, &n],
            )
            .await?;
        Ok(rows
            .iter()
            .map(CooldownRecord::from_row)
            .filter(CooldownRecord::counts_as_cooldown)
            .collect())
    }

    pub async fn count(&self) -> Result<i64> {
        let c = self.store.db().hot().await?;
        count_rows(&c).await
    }

    pub async fn remove(&self, device_id: &str) -> Result<bool> {
        let id = js_trim(device_id);
        if id.is_empty() {
            return Ok(false);
        }
        let c = self.store.db().write().await?;
        Ok(c.execute(
            "DELETE FROM policy_device_cooldowns WHERE device_id = $1",
            &[&id],
        )
        .await?
            > 0)
    }

    pub async fn clear(&self) -> Result<u64> {
        let c = self.store.db().write().await?;
        Ok(c.execute("DELETE FROM policy_device_cooldowns", &[])
            .await?)
    }
}
