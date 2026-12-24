//! `policy_device_cooldowns` (PG migration `037`): graduated local cooldowns per client device,
//! serialized per device via `pg_advisory_xact_lock` on `GatewayStore`'s shared PG pool.

use super::js_compat::{
    EPOCH_ISO, iso_from_ms, js_trim, json_stringify, number_value, parse_date_ms, to_js_string,
    to_number, truthy, utf16_prefix,
};
use super::similarity::{
    REFUSAL_SIMILARITY, SHORT_ASK_SIMILARITY, decode_signature, gram_similarity,
    signature_similarity,
};
use super::{Vm2Result, Vm2RiskStore, map_pg_err, retry_conflicts};
use deadpool_postgres::GenericClient;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio_postgres::Row;

pub const DISTINCT_FINGERPRINTS_THRESHOLD: i64 = 2;
pub const WINDOW_MS: i64 = 60 * 60 * 1000;
pub const COOLDOWN_MS: i64 = 30 * 60 * 1000;
pub const MAX_FINGERPRINTS_RECORDED: usize = 10;
pub const MAX_ROWS: i64 = 1000;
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
    pub fn from_row(r: &Row) -> Self {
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

    pub fn has_upstream_marker(&self) -> bool {
        self.entries()
            .iter()
            .any(|e| e.get("upstream") == Some(&Value::Bool(true)))
    }

    fn counts_as_cooldown(&self) -> bool {
        self.strike_count >= DISTINCT_FINGERPRINTS_THRESHOLD || self.has_upstream_marker()
    }
}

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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UpstreamOutcome {
    pub started: bool,
    pub record: Option<CooldownRecord>,
    #[serde(skip)]
    pub receipt: Option<UpstreamMarkerReceipt>,
}

/// One upstream marker as [`PolicyDeviceCooldownsRepo::start_upstream_cooldown`] wrote it, with
/// the row before and after, so that a false positive can be taken back.
#[derive(Clone, Debug, PartialEq)]
pub struct UpstreamMarkerReceipt {
    device_id: String,
    fingerprint: String,
    marked_at_ms: i64,
    prior: Option<CooldownRecord>,
    written: CooldownRecord,
}

impl UpstreamMarkerReceipt {
    fn marks(&self, entry: &Value) -> bool {
        entry.get("upstream") == Some(&Value::Bool(true))
            && entry.get("fp").and_then(Value::as_str) == Some(self.fingerprint.as_str())
    }

    fn is_own_marker(&self, entry: &Value) -> bool {
        self.marks(entry) && entry.get("ts").and_then(Value::as_i64) == Some(self.marked_at_ms)
    }

    /// The row without this marker after others have written to it; `None` when nothing is left.
    fn taken_out_of(&self, current: &CooldownRecord) -> Option<CooldownRecord> {
        let mut entries: Vec<Value> = current
            .entries()
            .iter()
            .filter(|e| !self.is_own_marker(e))
            .cloned()
            .collect();
        let replaced = self.prior.iter().flat_map(|p| p.entries());
        entries.extend(replaced.filter(|e| self.marks(e)).cloned());
        if entries.is_empty() {
            return None;
        }
        let mut row = current.clone();
        // Someone who extended the cooldown since set their own end. Otherwise it is ours to
        // work out again from the remaining markers, unless local strikes may have set it.
        let strikes_cooled = |r: &CooldownRecord| r.strike_count >= DISTINCT_FINGERPRINTS_THRESHOLD;
        if current.cooldown_expires_at == self.written.cooldown_expires_at
            && !strikes_cooled(current)
            && !self.prior.as_ref().is_some_and(strikes_cooled)
        {
            row.cooldown_expires_at = entries
                .iter()
                .filter(|e| e.get("upstream") == Some(&Value::Bool(true)))
                .filter_map(|e| e.get("ts").and_then(Value::as_i64))
                .map(|ts| iso_from_ms(ts + UPSTREAM_REFUSAL_COOLDOWN_MS))
                .max()
                .unwrap_or_else(|| EPOCH_ISO.to_string());
        }
        row.distinct_fingerprints = Value::Array(entries);
        Some(row)
    }
}

/// `hit_count` and `last_seen_at` move whenever a cooling device is turned away, so they are not
/// part of what a write said.
fn same_penalty(a: &CooldownRecord, b: &CooldownRecord) -> bool {
    a.first_seen_at == b.first_seen_at
        && a.cooldown_expires_at == b.cooldown_expires_at
        && a.strike_count == b.strike_count
        && a.distinct_fingerprints == b.distinct_fingerprints
        && a.last_category == b.last_category
        && a.last_reason == b.last_reason
}

/// Take `receipt`'s marker back. Restores the earlier row when nothing else has been written since.
pub(crate) async fn retract_upstream_marker(
    conn: &mut deadpool_postgres::Client,
    receipt: &UpstreamMarkerReceipt,
) -> Vm2Result<bool> {
    let id = receipt.device_id.as_str();
    let tx = conn.transaction().await.map_err(map_pg_err)?;
    tx.execute(LOCK_SQL, &[&id]).await.map_err(map_pg_err)?;
    let Some(current) = get_raw(&tx, id).await? else {
        return Ok(false);
    };
    // A later refusal of the same prompt writes its own marker over this one; that one stays.
    if !current.entries().iter().any(|e| receipt.is_own_marker(e)) {
        return Ok(false);
    }
    let restored = if same_penalty(&current, &receipt.written) {
        receipt.prior.clone()
    } else {
        receipt.taken_out_of(&current)
    };
    match restored {
        None => {
            tx.execute(
                "DELETE FROM policy_device_cooldowns WHERE device_id = $1",
                &[&id],
            )
            .await
        }
        Some(row) => {
            let fingerprints = json_stringify(&row.distinct_fingerprints);
            tx.execute(
                "UPDATE policy_device_cooldowns SET cooldown_expires_at = $2, strike_count = $3,
                    distinct_fingerprints = $4, last_category = $5, last_reason = $6
                 WHERE device_id = $1",
                &[
                    &id,
                    &row.cooldown_expires_at,
                    &row.strike_count,
                    &fingerprints,
                    &row.last_category,
                    &row.last_reason,
                ],
            )
            .await
        }
    }
    .map_err(map_pg_err)?;
    tx.commit().await.map_err(map_pg_err)?;
    Ok(true)
}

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
            if !truthy(fp) {
                return None;
            }
            let mut m = Map::new();
            m.insert("fp".into(), Value::String(to_js_string(fp)));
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

fn is_upstream(e: &Map<String, Value>) -> bool {
    e.get("upstream").is_some_and(truthy)
}

fn local_strikes(entries: &[Map<String, Value>]) -> i64 {
    entries.iter().filter(|e| !is_upstream(e)).count() as i64
}

fn clip80(v: Option<&str>) -> Option<String> {
    v.filter(|s| !s.is_empty())
        .map(|s| utf16_prefix(s, 80).into_owned())
}

async fn get_raw<C: GenericClient>(c: &C, id: &str) -> Vm2Result<Option<CooldownRecord>> {
    Ok(c.query_opt(
        "SELECT * FROM policy_device_cooldowns WHERE device_id = $1",
        &[&id],
    )
    .await
    .map_err(map_pg_err)?
    .as_ref()
    .map(CooldownRecord::from_row))
}

fn active_only(rec: Option<CooldownRecord>, now_iso: &str) -> Option<CooldownRecord> {
    let rec = rec?;
    if !rec.cooldown_expires_at.is_empty() && rec.cooldown_expires_at.as_str() <= now_iso {
        return None;
    }
    rec.counts_as_cooldown().then_some(rec)
}

async fn count_rows<C: GenericClient>(c: &C) -> Vm2Result<i64> {
    Ok(
        c.query_one("SELECT COUNT(*) AS n FROM policy_device_cooldowns", &[])
            .await
            .map_err(map_pg_err)?
            .get(0),
    )
}

async fn prune_lru<C: GenericClient>(c: &C, now_iso: &str, n: i64) -> Vm2Result<u64> {
    c.execute(
        "DELETE FROM policy_device_cooldowns
      WHERE device_id IN (
        SELECT device_id FROM policy_device_cooldowns
        WHERE cooldown_expires_at <= $1
        ORDER BY last_seen_at ASC LIMIT $2
      )",
        &[&now_iso, &n],
    )
    .await
    .map_err(map_pg_err)
}

async fn prune(
    tx: &mut deadpool_postgres::Transaction<'_>,
    now_iso: &str,
    window_ms: i64,
) -> Vm2Result<()> {
    let sp = tx.savepoint("vm2store_prune").await.map_err(map_pg_err)?;
    let res: Vm2Result<()> = async {
        let cutoff = iso_from_ms(parse_date_ms(now_iso).unwrap_or(0) - window_ms);
        sp.execute(
            "DELETE FROM policy_device_cooldowns WHERE cooldown_expires_at <= $1 AND last_seen_at <= $2",
            &[&now_iso, &cutoff],
        )
        .await
        .map_err(map_pg_err)?;
        let total = count_rows(&sp).await?;
        if total > MAX_ROWS {
            prune_lru(&sp, now_iso, total - MAX_ROWS).await?;
        }
        Ok(())
    }
    .await;
    match res {
        Ok(()) => sp.commit().await.map_err(map_pg_err)?,
        Err(_) => sp.rollback().await.map_err(map_pg_err)?,
    }
    Ok(())
}

pub struct PolicyDeviceCooldownsRepo {
    store: Vm2RiskStore,
}

impl PolicyDeviceCooldownsRepo {
    pub fn new(store: Vm2RiskStore) -> Self {
        Self { store }
    }

    pub async fn get(&self, device_id: &str) -> Vm2Result<Option<CooldownRecord>> {
        let id = js_trim(device_id);
        if id.is_empty() {
            return Ok(None);
        }
        let now_iso = self.store.now_iso();
        let c = self.store.get_conn().await?;
        Ok(active_only(get_raw(&c, id).await?, &now_iso))
    }

    pub async fn get_raw(&self, device_id: &str) -> Vm2Result<Option<CooldownRecord>> {
        let id = js_trim(device_id);
        if id.is_empty() {
            return Ok(None);
        }
        let c = self.store.get_conn().await?;
        get_raw(&c, id).await
    }

    pub async fn record_violation(&self, input: &ViolationInput) -> Vm2Result<ViolationOutcome> {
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
    ) -> Vm2Result<ViolationOutcome> {
        let window_ms = input.window_ms.unwrap_or(WINDOW_MS);
        let cooldown_ms = input.cooldown_ms.unwrap_or(COOLDOWN_MS);
        let threshold = input.threshold.unwrap_or(DISTINCT_FINGERPRINTS_THRESHOLD);
        let now_iso = iso_from_ms(now_ms);
        let mut conn = self.store.get_conn().await?;
        let mut tx = conn.transaction().await.map_err(map_pg_err)?;
        tx.execute(LOCK_SQL, &[&id]).await.map_err(map_pg_err)?;
        prune(&mut tx, &now_iso, window_ms).await?;
        let rec = get_raw(&tx, id).await?;
        if rec.is_none() && count_rows(&tx).await? >= MAX_ROWS {
            tx.commit().await.map_err(map_pg_err)?;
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
        let fps_json = json_stringify(&Value::Array(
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
        .await
        .map_err(map_pg_err)?;
        prune(&mut tx, &now_iso, window_ms).await?;
        let raw = get_raw(&tx, id).await?;
        tx.commit().await.map_err(map_pg_err)?;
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

    pub async fn start_upstream_cooldown(
        &self,
        device_id: &str,
        fingerprint: Option<&str>,
        cooldown_ms: Option<i64>,
    ) -> Vm2Result<Option<UpstreamOutcome>> {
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
    ) -> Vm2Result<Option<UpstreamOutcome>> {
        let now_iso = iso_from_ms(now_ms);
        let mut conn = self.store.get_conn().await?;
        let mut tx = conn.transaction().await.map_err(map_pg_err)?;
        tx.execute(LOCK_SQL, &[&id]).await.map_err(map_pg_err)?;
        prune(&mut tx, &now_iso, WINDOW_MS).await?;
        let rec = get_raw(&tx, id).await?;
        if rec.is_none() && count_rows(&tx).await? >= MAX_ROWS {
            prune_lru(&tx, &now_iso, 1).await?;
            if count_rows(&tx).await? >= MAX_ROWS {
                tx.commit().await.map_err(map_pg_err)?;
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
                        if !o.get("fp").is_some_and(truthy) {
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
        marker.insert("fp".into(), Value::String(marker_fp.clone()));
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
        let fps_json = json_stringify(&Value::Array(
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
        .await
        .map_err(map_pg_err)?;
        let raw = get_raw(&tx, id).await?;
        tx.commit().await.map_err(map_pg_err)?;
        let receipt = raw.clone().map(|written| UpstreamMarkerReceipt {
            device_id: id.to_string(),
            fingerprint: marker_fp,
            marked_at_ms: now_ms,
            prior: rec,
            written,
        });
        Ok(Some(UpstreamOutcome {
            started: !running,
            record: active_only(raw.clone(), &now_iso).or(raw),
            receipt,
        }))
    }

    pub async fn hit(&self, device_id: &str) -> Vm2Result<Option<CooldownRecord>> {
        let now = self.store.now_iso();
        self.hit_at(device_id, now).await
    }

    pub async fn hit_at(&self, device_id: &str, now: String) -> Vm2Result<Option<CooldownRecord>> {
        let id = js_trim(device_id);
        if id.is_empty() {
            return Ok(None);
        }
        {
            let c = self.store.get_conn().await?;
            c.execute(
                "UPDATE policy_device_cooldowns SET hit_count = hit_count + 1, last_seen_at = $1 WHERE device_id = $2",
                &[&now, &id],
            )
            .await
            .map_err(map_pg_err)?;
        }
        self.get(id).await
    }

    pub async fn list_active(&self, limit: Option<i64>) -> Vm2Result<Vec<CooldownRecord>> {
        let n = match limit {
            Some(l) if l != 0 => l.clamp(1, 500),
            _ => 200,
        };
        let now = self.store.now_iso();
        let c = self.store.get_conn().await?;
        let rows = c
            .query(
                "SELECT * FROM policy_device_cooldowns
      WHERE cooldown_expires_at > $1
      ORDER BY cooldown_expires_at DESC, device_id LIMIT $2",
                &[&now, &n],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(rows
            .iter()
            .map(CooldownRecord::from_row)
            .filter(CooldownRecord::counts_as_cooldown)
            .collect())
    }

    pub async fn remove(&self, device_id: &str) -> Vm2Result<bool> {
        let id = js_trim(device_id);
        if id.is_empty() {
            return Ok(false);
        }
        let c = self.store.get_conn().await?;
        Ok(c.execute(
            "DELETE FROM policy_device_cooldowns WHERE device_id = $1",
            &[&id],
        )
        .await
        .map_err(map_pg_err)?
            > 0)
    }

    pub async fn clear(&self) -> Vm2Result<u64> {
        let c = self.store.get_conn().await?;
        c.execute("DELETE FROM policy_device_cooldowns", &[])
            .await
            .map_err(map_pg_err)
    }
}
