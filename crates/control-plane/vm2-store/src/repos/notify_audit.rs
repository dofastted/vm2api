//! `notify_deliveries` (delivery audit) + `notify_incident_state` (active incidents). Port of the
//! async paths of `src/lib/db/repos/notify-audit-repo.mjs`, including the JS-side KPI / efficiency
//! aggregation (`computeEfficiencyKpi`, `buildEfficiencyResult`) so the panel sees identical
//! numbers (`Number(x.toFixed(4))` rounding included).

use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{iso_from_ms, js_trim, json_stringify, parse_date_ms, utf16_prefix};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

pub const NOTIFY_DECISIONS: &[&str] = &[
    "sent",
    "suppressed_debounce",
    "suppressed_dedup",
    "suppressed_cooldown",
    "suppressed_quiet_hours",
    "merged",
    "skipped_healthy",
    "failed",
];

fn is_suppressed(d: &str) -> bool {
    matches!(
        d,
        "suppressed_debounce"
            | "suppressed_dedup"
            | "suppressed_cooldown"
            | "suppressed_quiet_hours"
    )
}

/// `(hours, bucketMs, bucketCount, mode is hour)` of `RANGE_SPECS`.
fn range_spec(range: &str) -> (&'static str, i64, i64, i64, bool) {
    match range {
        "7d" => ("7d", 24 * 7, 86_400_000, 7, false),
        "30d" => ("30d", 24 * 30, 86_400_000, 30, false),
        _ => ("24h", 24, 3_600_000, 24, true),
    }
}

/// `Number(x.toFixed(4))` (ties go to the larger value, like ECMAScript `toFixed`).
pub fn to_fixed4(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let scaled = format!("{:.60}", x.abs());
    let (int, frac) = scaled.split_once('.').unwrap_or((&scaled, ""));
    let keep: String = frac.chars().take(4).collect();
    let rest: String = frac.chars().skip(4).collect();
    let mut n: i64 = format!("{int}{keep}").parse().unwrap_or(0);
    let first = rest.chars().next().unwrap_or('0');
    if first >= '5' {
        n += 1;
    }
    let v = n as f64 / 10_000.0;
    if x < 0.0 { -v } else { v }
}

/// `safeStr(value, maxLen)` (UTF-16 length like `String.slice`).
fn safe_str(v: Option<&Value>, max: usize) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = crate::jscompat_local::to_js_string(v);
            Some(utf16_prefix(&s, max).into_owned())
        }
    }
}

/// `String(x || d).slice(0, n)`.
fn str_or(v: Option<&Value>, d: &str, max: usize) -> String {
    let s = match v.filter(|v| crate::jscompat_local::truthy(v)) {
        Some(v) => crate::jscompat_local::to_js_string(v),
        None => d.to_string(),
    };
    utf16_prefix(&s, max).into_owned()
}

/// `normalizeFiniteNumber(raw)`.
fn finite_num(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(v) => Some(crate::jscompat_local::to_number(v)).filter(|n| n.is_finite()),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Incident {
    pub fingerprint: String,
    pub event_type: String,
    pub severity: String,
    pub platform: String,
    pub state: String,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub last_sent_at: Option<String>,
    pub last_sent_value: Option<f64>,
    pub sent_count: i64,
    pub resolved_at: Option<String>,
    pub meta: Value,
}

impl Incident {
    fn from_row(r: &Row) -> Self {
        let ne = |c: &str| r.get::<_, Option<String>>(c).filter(|s| !s.is_empty());
        Incident {
            fingerprint: r.get("fingerprint"),
            event_type: r.get("event_type"),
            severity: r.get("severity"),
            platform: ne("platform").unwrap_or_else(|| "all".into()),
            state: r.get("state"),
            first_seen_at: r.get("first_seen_at"),
            last_seen_at: r.get("last_seen_at"),
            last_sent_at: ne("last_sent_at"),
            last_sent_value: r
                .get::<_, Option<f64>>("last_sent_value")
                .filter(|n| n.is_finite()),
            sent_count: r.get::<_, i32>("sent_count") as i64,
            resolved_at: ne("resolved_at"),
            meta: ne("meta_json")
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or(Value::Null),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Delivery {
    pub id: String,
    pub created_at: String,
    pub category: String,
    pub event_type: String,
    pub severity: String,
    pub platform: String,
    pub fingerprint: String,
    pub decision: String,
    pub channel: String,
    pub merged_count: i64,
    pub reason: Option<String>,
    pub title: Option<String>,
    pub payload_preview: Option<String>,
    pub latency_ms: Option<i64>,
    pub error_message: Option<String>,
}

impl Delivery {
    fn from_row(r: &Row) -> Self {
        let ne = |c: &str| r.get::<_, Option<String>>(c).filter(|s| !s.is_empty());
        let mc = r.get::<_, i32>("merged_count") as i64;
        Delivery {
            id: r.get("id"),
            created_at: r.get("created_at"),
            category: r.get("category"),
            event_type: r.get("event_type"),
            severity: r.get("severity"),
            platform: ne("platform").unwrap_or_else(|| "all".into()),
            fingerprint: r.get("fingerprint"),
            decision: r.get("decision"),
            channel: r.get("channel"),
            merged_count: if mc == 0 { 1 } else { mc },
            reason: ne("reason"),
            title: ne("title"),
            payload_preview: ne("payload_preview"),
            latency_ms: r.get::<_, Option<i32>>("latency_ms").map(i64::from),
            error_message: ne("error_message"),
        }
    }
}

/// `{ items, next_cursor, has_more }`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeliveryPage {
    pub items: Vec<Delivery>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

/// `listDeliveries` filter.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct DeliveryFilter {
    pub decision: Option<String>,
    pub category: Option<String>,
    pub channel: Option<String>,
    pub limit: Option<f64>,
    pub cursor: Option<String>,
}

/// Minimal row for the KPI / efficiency reducers.
#[derive(Clone, Debug, Default)]
struct KpiRow {
    created_at: String,
    category: String,
    event_type: String,
    severity: String,
    platform: String,
    decision: String,
}

/// `computeEfficiencyKpi(rows, activeIncidentsCount)` over delivery rows as JSON (NOTIFY3: the
/// monitor's in-memory audit store for tests).
pub fn compute_efficiency_kpi(rows: &[Value], active: f64) -> Value {
    let s = |r: &Value, k: &str| {
        r.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let rows: Vec<KpiRow> = rows
        .iter()
        .map(|r| KpiRow {
            created_at: s(r, "created_at"),
            category: s(r, "category"),
            event_type: s(r, "event_type"),
            severity: s(r, "severity"),
            platform: s(r, "platform"),
            decision: s(r, "decision"),
        })
        .collect();
    compute_kpi(&rows, active as i64)
}

/// `computeEfficiencyKpi(rows, activeIncidentsCount)`.
fn compute_kpi(rows: &[KpiRow], active: i64) -> Value {
    let (
        mut sent,
        mut failed,
        mut sd,
        mut sdd,
        mut sc,
        mut sq,
        mut merged,
        mut skipped,
        mut high,
        mut inc,
    ) = (0i64, 0i64, 0i64, 0i64, 0i64, 0i64, 0i64, 0i64, 0i64, 0i64);
    for r in rows {
        if r.category == "incident" {
            inc += 1;
        }
        match r.decision.as_str() {
            "sent" => {
                sent += 1;
                if r.severity == "p0"
                    || r.severity == "p1"
                    || matches!(
                        r.category.as_str(),
                        "daily" | "weekly" | "monthly" | "recovery"
                    )
                {
                    high += 1;
                }
            }
            "failed" => failed += 1,
            "suppressed_debounce" => sd += 1,
            "suppressed_dedup" => sdd += 1,
            "suppressed_cooldown" => sc += 1,
            "suppressed_quiet_hours" => sq += 1,
            "merged" => merged += 1,
            "skipped_healthy" => skipped += 1,
            _ => {}
        }
    }
    let suppressed = sd + sdd + sc + sq;
    let noise = suppressed + merged + skipped;
    let total = sent + failed + noise;
    let attempted = sent + failed;
    let rate = |a: i64, b: i64, d: f64| if b > 0 { a as f64 / b as f64 } else { d };
    json!({
        "total_evaluated": total,
        "sent": sent,
        "failed": failed,
        "suppressed": suppressed,
        "suppressed_debounce": sd,
        "suppressed_dedup": sdd,
        "suppressed_cooldown": sc,
        "suppressed_quiet_hours": sq,
        "merged": merged,
        "skipped_healthy": skipped,
        "noise_reduced": noise,
        "noise_reduction_rate": to_fixed4(rate(noise, total, 0.0)),
        "delivery_success_rate": to_fixed4(rate(sent, attempted, 1.0)),
        "effective_signal_rate": to_fixed4(rate(high, attempted, 0.0)),
        "debounce_suppression_rate": to_fixed4(rate(sd, inc, 0.0)),
        "active_incidents": active,
    })
}

/// `formatBucketLabel(ms, mode)` (UTC).
fn bucket_label(ms: i64, hour: bool) -> String {
    let iso = iso_from_ms(ms);
    if hour {
        format!("{}:00", &iso[11..13])
    } else {
        format!("{}-{}", &iso[5..7], &iso[8..10])
    }
}

pub struct NotifyAuditRepo {
    store: Store,
}

impl NotifyAuditRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// `recordDeliveryAsync(entry)`: returns the normalized row as stored.
    pub async fn record_delivery(&self, e: &Map<String, Value>) -> Result<Delivery> {
        let id = e
            .get("id")
            .filter(|v| crate::jscompat_local::truthy(v))
            .map(crate::jscompat_local::to_js_string)
            .unwrap_or_else(crate::log_writer::new_uuid);
        let created = e
            .get("created_at")
            .filter(|v| crate::jscompat_local::truthy(v))
            .map(crate::jscompat_local::to_js_string)
            .unwrap_or_else(|| self.store.now_iso());
        let fp_default = str_or(e.get("event_type"), "default", usize::MAX);
        let mc = {
            let n = e
                .get("merged_count")
                .filter(|v| crate::jscompat_local::truthy(v))
                .map(crate::jscompat_local::to_number)
                .unwrap_or(1.0);
            let n = if n.is_nan() || n == 0.0 { 1.0 } else { n };
            n.max(1.0)
        };
        let latency = match e.get("latency_ms") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let n = crate::jscompat_local::to_number(v);
                let n = if n.is_nan() { 0.0 } else { n };
                Some(crate::jscompat_local::math_round(n).max(0.0))
            }
        };
        let row = Delivery {
            id,
            created_at: created,
            category: str_or(e.get("category"), "incident", 40),
            event_type: str_or(e.get("event_type"), "unknown", 80),
            severity: str_or(e.get("severity"), "info", 16),
            platform: str_or(e.get("platform"), "all", 32),
            fingerprint: str_or(e.get("fingerprint"), &fp_default, 160),
            decision: str_or(e.get("decision"), "sent", 40),
            channel: str_or(e.get("channel"), "all", 32),
            merged_count: crate::loose::to_i32(mc)? as i64,
            reason: safe_str(e.get("reason"), 400),
            title: safe_str(e.get("title"), 240),
            payload_preview: safe_str(e.get("payload_preview"), 2000),
            latency_ms: latency.map(|n| n as i64),
            error_message: safe_str(e.get("error_message"), 400),
        };
        let c = self.store.db().write().await?;
        c.execute(
            "INSERT INTO notify_deliveries (id, created_at, category, event_type, severity, platform, fingerprint, \
             decision, channel, merged_count, reason, title, payload_preview, latency_ms, error_message) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
            &[
                &row.id,
                &row.created_at,
                &row.category,
                &row.event_type,
                &row.severity,
                &row.platform,
                &row.fingerprint,
                &row.decision,
                &row.channel,
                &(row.merged_count as i32),
                &row.reason,
                &row.title,
                &row.payload_preview,
                &row.latency_ms.map(|n| n as i32),
                &row.error_message,
            ],
        )
        .await?;
        Ok(row)
    }

    /// `pruneDeliveriesAsync({ retentionDays, now })` → `(deleted, cutoff)`.
    pub async fn prune_deliveries(
        &self,
        retention_days: Option<f64>,
        now_ms: Option<i64>,
    ) -> Result<(u64, String)> {
        let now = now_ms.unwrap_or_else(|| self.store.now_ms());
        // `Math.max(1, Math.min(365, Math.round(Number(retentionDays) || 30)))`.
        let days = match retention_days {
            Some(d) if !d.is_nan() && d != 0.0 => {
                crate::jscompat_local::math_round(d).clamp(1.0, 365.0) as i64
            }
            _ => 30,
        };
        let cutoff = iso_from_ms(now - days * 86_400_000);
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "DELETE FROM notify_deliveries WHERE created_at < $1",
                &[&cutoff],
            )
            .await?;
        Ok((n, cutoff))
    }

    pub async fn get_incident_state(&self, fingerprint: &str) -> Result<Option<Incident>> {
        let fp = js_trim(fingerprint);
        if fp.is_empty() {
            return Ok(None);
        }
        let c = self.store.db().hot().await?;
        Ok(c.query_opt(
            "SELECT * FROM notify_incident_state WHERE fingerprint = $1",
            &[&fp],
        )
        .await?
        .as_ref()
        .map(Incident::from_row))
    }

    /// `listIncidentStatesAsync({ state })`: newest `last_seen_at` first.
    pub async fn list_incident_states(&self, state: Option<&str>) -> Result<Vec<Incident>> {
        let c = self.store.db().hot().await?;
        let rows = match state.filter(|s| !s.is_empty()) {
            Some(s) => {
                c.query(
                    "SELECT * FROM notify_incident_state WHERE state = $1 ORDER BY last_seen_at DESC",
                    &[&s],
                )
                .await?
            }
            None => {
                c.query("SELECT * FROM notify_incident_state ORDER BY last_seen_at DESC", &[])
                    .await?
            }
        };
        Ok(rows.iter().map(Incident::from_row).collect())
    }

    pub async fn list_active_incidents(&self) -> Result<Vec<Incident>> {
        self.list_incident_states(Some("firing")).await
    }

    /// `upsertIncidentStateAsync(state)`: `first_seen_at` is kept unless given explicitly.
    pub async fn upsert_incident_state(&self, s: &Map<String, Value>) -> Result<Option<Incident>> {
        let fp = s
            .get("fingerprint")
            .filter(|v| !v.is_null())
            .map(|v| js_trim(&crate::jscompat_local::to_js_string(v)).to_string())
            .unwrap_or_default();
        if fp.is_empty() {
            return Ok(None);
        }
        let now = self.store.now_iso();
        let t = |k: &str| {
            s.get(k)
                .filter(|v| crate::jscompat_local::truthy(v))
                .map(crate::jscompat_local::to_js_string)
        };
        let explicit_first = t("first_seen_at");
        let meta_json = match s.get("meta") {
            None | Some(Value::Null) => match s.get("meta_json") {
                Some(Value::String(m)) => Some(m.clone()),
                _ => None,
            },
            Some(m) => Some(json_stringify(m)),
        };
        let sent_count = {
            let n = s
                .get("sent_count")
                .filter(|v| crate::jscompat_local::truthy(v))
                .map(crate::jscompat_local::to_number)
                .unwrap_or(0.0);
            let n = if n.is_nan() { 0.0 } else { n };
            crate::jscompat_local::math_round(n).max(0.0)
        };
        let c = self.store.db().write().await?;
        let row = c
            .query_one(
                "INSERT INTO notify_incident_state (fingerprint, event_type, severity, platform, state, first_seen_at, \
                 last_seen_at, last_sent_at, last_sent_value, sent_count, resolved_at, meta_json) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) ON CONFLICT (fingerprint) DO UPDATE SET \
                 event_type = excluded.event_type, severity = excluded.severity, platform = excluded.platform, \
                 state = excluded.state, first_seen_at = COALESCE($13, notify_incident_state.first_seen_at), \
                 last_seen_at = excluded.last_seen_at, last_sent_at = excluded.last_sent_at, \
                 last_sent_value = excluded.last_sent_value, sent_count = excluded.sent_count, \
                 resolved_at = excluded.resolved_at, meta_json = excluded.meta_json RETURNING *",
                &[
                    &fp,
                    &t("event_type").unwrap_or_else(|| "unknown".into()),
                    &t("severity").unwrap_or_else(|| "p1".into()),
                    &t("platform").unwrap_or_else(|| "all".into()),
                    &t("state").unwrap_or_else(|| "pending_debounce".into()),
                    &explicit_first.clone().unwrap_or_else(|| now.clone()),
                    &t("last_seen_at").unwrap_or_else(|| now.clone()),
                    &t("last_sent_at"),
                    &finite_num(s.get("last_sent_value")),
                    &crate::loose::to_i32(sent_count)?,
                    &t("resolved_at"),
                    &meta_json,
                    &explicit_first,
                ],
            )
            .await?;
        Ok(Some(Incident::from_row(&row)))
    }

    pub async fn delete_incident_state(&self, fingerprint: &str) -> Result<bool> {
        let fp = js_trim(fingerprint);
        if fp.is_empty() {
            return Ok(false);
        }
        let c = self.store.db().write().await?;
        Ok(c.execute(
            "DELETE FROM notify_incident_state WHERE fingerprint = $1",
            &[&fp],
        )
        .await?
            > 0)
    }

    /// `listDeliveriesAsync({ decision, category, channel, limit, cursor })`: keyset pages on
    /// `(created_at, id)` descending; cursor `"<created_at>|<id>"`.
    pub async fn list_deliveries(&self, f: &DeliveryFilter) -> Result<DeliveryPage> {
        // `Math.max(1, Math.min(200, Math.round(Number(limit) || 50)))`.
        let limit = match f.limit {
            Some(l) if !l.is_nan() && l != 0.0 => {
                crate::jscompat_local::math_round(l).clamp(1.0, 200.0) as i64
            }
            _ => 50,
        };
        let mut params: Vec<String> = Vec::new();
        let mut clauses: Vec<String> = Vec::new();
        let dec = js_trim(f.decision.as_deref().unwrap_or("")).to_string();
        if !dec.is_empty() {
            if dec == "suppressed" {
                clauses.push("decision IN ('suppressed_debounce', 'suppressed_dedup', 'suppressed_cooldown', 'suppressed_quiet_hours')".into());
            } else {
                params.push(dec);
                clauses.push(format!("decision = ${}", params.len()));
            }
        }
        for (col, v) in [("category", &f.category), ("channel", &f.channel)] {
            let t = js_trim(v.as_deref().unwrap_or("")).to_string();
            if !t.is_empty() {
                params.push(t);
                clauses.push(format!("{col} = ${}", params.len()));
            }
        }
        let cur = js_trim(f.cursor.as_deref().unwrap_or("")).to_string();
        if !cur.is_empty() {
            match cur.find('|').filter(|i| *i > 0) {
                Some(i) => {
                    params.push(cur[..i].to_string());
                    let ts = params.len();
                    params.push(cur[i + 1..].to_string());
                    let id = params.len();
                    clauses.push(format!(
                        "(created_at < ${ts} OR (created_at = ${ts} AND id < ${id}))"
                    ));
                }
                None => {
                    params.push(cur);
                    clauses.push(format!("created_at < ${}", params.len()));
                }
            }
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let lim = limit + 1;
        let mut refs: Vec<&(dyn ToSql + Sync)> =
            params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
        refs.push(&lim);
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                &format!(
                    "SELECT id, created_at, category, event_type, severity, platform, fingerprint, decision, channel, \
                     merged_count, reason, title, payload_preview, latency_ms, error_message FROM notify_deliveries \
                     {where_sql} ORDER BY created_at DESC, id DESC LIMIT ${}",
                    params.len() + 1
                ),
                &refs,
            )
            .await?;
        let has_more = rows.len() as i64 > limit;
        let items: Vec<Delivery> = rows
            .iter()
            .take(limit as usize)
            .map(Delivery::from_row)
            .collect();
        let next_cursor = if has_more {
            items.last().map(|i| format!("{}|{}", i.created_at, i.id))
        } else {
            None
        };
        Ok(DeliveryPage {
            items,
            next_cursor,
            has_more,
        })
    }

    async fn kpi_rows(&self, since: &str, ordered: bool) -> Result<Vec<KpiRow>> {
        let c = self.store.db().heavy().await?;
        // Same column list and ORDER BY as Node so ties in created_at come back in the same order
        // (the event / platform breakdowns keep first-seen order for equal totals).
        let sql = if ordered {
            "SELECT created_at, category, event_type, severity, platform, decision, merged_count FROM notify_deliveries WHERE created_at >= $1 ORDER BY created_at ASC"
        } else {
            "SELECT created_at, category, event_type, severity, platform, decision FROM notify_deliveries WHERE created_at >= $1"
        };
        Ok(c.query(sql, &[&since])
            .await?
            .iter()
            .map(|r| KpiRow {
                created_at: r.get(0),
                category: r.get(1),
                event_type: r.get(2),
                severity: r.get(3),
                platform: r.get(4),
                decision: r.get(5),
            })
            .collect())
    }

    /// `getSummaryAsync({ range, now })`.
    pub async fn get_summary(&self, range: &str, now_ms: Option<i64>) -> Result<Value> {
        let now = now_ms.unwrap_or_else(|| self.store.now_ms());
        let (_, hours, ..) = range_spec(range);
        let rows = self
            .kpi_rows(&iso_from_ms(now - hours * 3_600_000), false)
            .await?;
        let c = self.store.db().hot().await?;
        let active: i64 = c
            .query_one(
                "SELECT COUNT(*) AS cnt FROM notify_incident_state WHERE state = 'firing'",
                &[],
            )
            .await?
            .get(0);
        Ok(compute_kpi(&rows, active))
    }

    /// `getEfficiencyAsync({ range, now })`.
    pub async fn get_efficiency(&self, range: &str, now_ms: Option<i64>) -> Result<Value> {
        let now = now_ms.unwrap_or_else(|| self.store.now_ms());
        let (norm, _, bucket_ms, count, hour) = range_spec(range);
        let end = now.div_euclid(bucket_ms) * bucket_ms + bucket_ms;
        let start = end - count * bucket_ms;
        let rows = self.kpi_rows(&iso_from_ms(start), true).await?;
        let active = self.list_active_incidents().await?;
        let kpi = compute_kpi(&rows, active.len() as i64);
        let mut buckets: Vec<Map<String, Value>> = (0..count)
            .map(|i| {
                let ms = start + i * bucket_ms;
                let mut m = Map::new();
                m.insert("bucket".into(), Value::String(iso_from_ms(ms)));
                m.insert("label".into(), Value::String(bucket_label(ms, hour)));
                for k in ["sent", "suppressed", "merged", "skipped_healthy", "failed"] {
                    m.insert(k.into(), Value::from(0));
                }
                m
            })
            .collect();
        let bump = |m: &mut Map<String, Value>, k: &str| {
            let n = m.get(k).and_then(Value::as_i64).unwrap_or(0) + 1;
            m.insert(k.into(), Value::from(n));
        };
        let mut decisions: Vec<(String, i64)> = NOTIFY_DECISIONS
            .iter()
            .map(|d| (d.to_string(), 0))
            .collect();
        let mut events: Vec<Map<String, Value>> = Vec::new();
        let mut platforms: Vec<Map<String, Value>> = Vec::new();
        for r in &rows {
            if let Some(ts) = parse_date_ms(&r.created_at) {
                let idx = (ts - start).div_euclid(bucket_ms);
                if idx >= 0 && idx < count {
                    let b = &mut buckets[idx as usize];
                    match r.decision.as_str() {
                        "sent" => bump(b, "sent"),
                        "failed" => bump(b, "failed"),
                        "merged" => bump(b, "merged"),
                        "skipped_healthy" => bump(b, "skipped_healthy"),
                        d if is_suppressed(d) => bump(b, "suppressed"),
                        _ => {}
                    }
                }
            }
            match decisions.iter_mut().find(|(d, _)| *d == r.decision) {
                Some(e) => e.1 += 1,
                None => decisions.push((r.decision.clone(), 1)),
            }
            let ek = if r.event_type.is_empty() {
                "unknown".to_string()
            } else {
                r.event_type.clone()
            };
            let ei = match events
                .iter()
                .position(|e| e["event_type"] == Value::String(ek.clone()))
            {
                Some(i) => i,
                None => {
                    events.push(
                        json!({"event_type": ek, "sent": 0, "suppressed": 0, "merged": 0, "failed": 0, "total": 0})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    );
                    events.len() - 1
                }
            };
            bump(&mut events[ei], "total");
            match r.decision.as_str() {
                "sent" => bump(&mut events[ei], "sent"),
                "failed" => bump(&mut events[ei], "failed"),
                "merged" => bump(&mut events[ei], "merged"),
                _ => bump(&mut events[ei], "suppressed"),
            }
            let pk = if r.platform.is_empty() {
                "all".to_string()
            } else {
                r.platform.clone()
            };
            let pi = match platforms
                .iter()
                .position(|e| e["platform"] == Value::String(pk.clone()))
            {
                Some(i) => i,
                None => {
                    platforms.push(
                        json!({"platform": pk, "sent": 0, "suppressed": 0, "failed": 0, "total": 0})
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    );
                    platforms.len() - 1
                }
            };
            bump(&mut platforms[pi], "total");
            match r.decision.as_str() {
                "sent" => bump(&mut platforms[pi], "sent"),
                "failed" => bump(&mut platforms[pi], "failed"),
                _ => bump(&mut platforms[pi], "suppressed"),
            }
        }
        let total = kpi["total_evaluated"].as_i64().unwrap_or(0).max(1);
        let by_decision: Vec<Value> = NOTIFY_DECISIONS
            .iter()
            .map(|d| {
                let count = decisions.iter().find(|(x, _)| x == d).map(|x| x.1).unwrap_or(0);
                json!({"decision": d, "count": count, "pct": to_fixed4(count as f64 / total as f64)})
            })
            .collect();
        let tot = |m: &Map<String, Value>| m.get("total").and_then(Value::as_i64).unwrap_or(0);
        events.sort_by_key(|e| std::cmp::Reverse(tot(e)));
        events.truncate(12);
        platforms.sort_by_key(|e| std::cmp::Reverse(tot(e)));
        Ok(json!({
            "range": norm,
            "window_start": iso_from_ms(start),
            "window_end": iso_from_ms(now),
            "kpi": kpi,
            "series": buckets,
            "by_decision": by_decision,
            "by_event_type": events,
            "by_platform": platforms,
            "active_incidents": active,
        }))
    }
}
