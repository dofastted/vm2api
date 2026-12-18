//! `refusal_device_blocks` + `risk_device_aliases`: timed device / session bans (fork: never
//! permanent). Port of `src/lib/db/repos/refusal-device-blocks-repo.mjs`.
//!
//! Node's `recordViolation` / `block` read the row(s), decide in JS and write back, relying on
//! the single main thread (`BEGIN IMMEDIATE` only on SQLite). Here every such sequence runs in
//! one transaction that first takes the transaction-level advisory lock
//! `(hashtext('vm2store:refusal_device_blocks'), 0)`: ban writes are rare and touch several rows
//! (session subject, device subjects, aliases), so one serialisation point is the simplest
//! lost-update-free equivalent of Node's single writer.

use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{iso_from_ms, js_trim, parse_date_ms, utf16_prefix};
use crate::repos::{clamp_limit, retry_conflicts};
use deadpool_postgres::GenericClient;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_postgres::Row;

/// `DEFAULT_BAN_STEPS` (`src/lib/core/refusal-guard.mjs:34`).
pub const DEFAULT_BAN_STEPS: &[i64] = &[10, 30, 60];
/// `MAX_TIMED_BAN_MINUTES` (`refusal-guard.mjs:1085`).
pub const MAX_TIMED_BAN_MINUTES: i64 = 60;
const LOCK_SQL: &str =
    "SELECT pg_advisory_xact_lock(hashtext('vm2store:refusal_device_blocks'), 0)";

/// `timedBanSteps(steps)`: non-positive / non-integer steps become the longest earlier step.
pub fn timed_ban_steps(steps: &[f64]) -> Vec<i64> {
    let list: Vec<f64> = if steps.is_empty() {
        DEFAULT_BAN_STEPS.iter().map(|&n| n as f64).collect()
    } else {
        steps.to_vec()
    };
    let mut longest = 0i64;
    list.iter()
        .map(|&m| {
            if m.is_finite() && m.fract() == 0.0 && m > 0.0 {
                longest = longest.max(m as i64);
                m as i64
            } else if longest > 0 {
                longest
            } else {
                MAX_TIMED_BAN_MINUTES
            }
        })
        .collect()
}

/// `banMinutesFor(steps, violations)` (1-based, always > 0).
pub fn ban_minutes_for(steps: &[f64], violations: i64) -> i64 {
    let timed = timed_ban_steps(steps);
    let idx = violations.max(1).min(timed.len() as i64) - 1;
    timed[idx as usize]
}

/// Raw row.
#[derive(Clone, Debug, PartialEq)]
struct DeviceRow {
    device_id: String,
    first_seen_at: String,
    last_seen_at: String,
    hit_count: i64,
    source_request_id: Option<String>,
    fingerprint: Option<String>,
    reason: Option<String>,
    subject_kind: String,
    identity_value: Option<String>,
    session_id: Option<String>,
    violations: i32,
    expires_at: Option<String>,
}

impl DeviceRow {
    fn from_row(r: &Row) -> Self {
        DeviceRow {
            device_id: r.get("device_id"),
            first_seen_at: r.get("first_seen_at"),
            last_seen_at: r.get("last_seen_at"),
            hit_count: r.get("hit_count"),
            source_request_id: r.get("source_request_id"),
            fingerprint: r.get("fingerprint"),
            reason: r.get("reason"),
            subject_kind: r.get("subject_kind"),
            identity_value: r.get("identity_value"),
            session_id: r.get("session_id"),
            violations: r.get("violations"),
            expires_at: r.get("expires_at"),
        }
    }

    /// `banActive(row, now)`: permanent bans (`expires_at IS NULL`) stay active; timed bans expire at `expires_at`.
    fn active(&self, now_ms: i64) -> bool {
        match self.expires_at.as_deref().filter(|e| !e.is_empty()) {
            None => true,
            Some(e) => parse_date_ms(e).is_some_and(|t| t > now_ms),
        }
    }

    fn to_rec(&self) -> DeviceBanRecord {
        DeviceBanRecord {
            device_id: self.device_id.clone(),
            first_seen_at: self.first_seen_at.clone(),
            last_seen_at: self.last_seen_at.clone(),
            hit_count: self.hit_count,
            source_request_id: self.source_request_id.clone(),
            fingerprint: self.fingerprint.clone(),
            reason: self.reason.clone(),
            subject_kind: self.subject_kind.clone(),
            identity_value: self
                .identity_value
                .clone()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| self.device_id.clone()),
            session_id: self.session_id.clone(),
            violations: self.violations as i64,
            expires_at: self.expires_at.clone().filter(|e| !e.is_empty()),
            created: None,
        }
    }
}

/// `rowToRec` shape (+ `created` from `block`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceBanRecord {
    pub device_id: String,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub hit_count: i64,
    pub source_request_id: Option<String>,
    pub fingerprint: Option<String>,
    pub reason: Option<String>,
    pub subject_kind: String,
    pub identity_value: String,
    pub session_id: Option<String>,
    pub violations: i64,
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub created: Option<bool>,
}

/// Caller identity used to derive subject keys.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BanIdentity {
    pub principal: Option<String>,
    pub device_id: Option<String>,
    pub machine_id: Option<String>,
    pub session_id: Option<String>,
}

fn nz(v: &Option<String>) -> Option<&str> {
    v.as_deref().filter(|s| !s.is_empty())
}

/// `subjectKey(identity, kind, value)`: `risk:` + sha256(JSON.stringify([principal, kind, value])).
pub fn subject_key(identity: &BanIdentity, kind: &str, value: Option<&str>) -> String {
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return String::new();
    };
    let principal = nz(&identity.principal).unwrap_or("");
    let doc = serde_json::to_string(&[principal, kind, value]).unwrap_or_default();
    format!("risk:{}", hex::encode(Sha256::digest(doc.as_bytes())))
}

fn session_key(identity: &BanIdentity) -> String {
    subject_key(identity, "session", nz(&identity.session_id))
}

/// One device subject (`deviceSubjects`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSubject {
    pub alias: String,
    pub key: String,
    pub value: String,
}

/// Arguments of `recordViolation`.
#[derive(Clone, Debug, Default)]
pub struct ViolationInput {
    pub request_id: Option<String>,
    pub fingerprint: Option<String>,
    /// Defaults to `refusal_guard`.
    pub reason: Option<String>,
    pub steps: Vec<f64>,
}

/// Arguments of `block`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TimedBlockInput {
    pub device_id: String,
    pub request_id: Option<String>,
    pub fingerprint: Option<String>,
    /// Defaults to `refusal_guard`.
    pub reason: Option<String>,
    #[serde(default)]
    pub steps: Vec<f64>,
}

type Accepts<'a> = Option<&'a (dyn Fn(&DeviceBanRecord) -> bool + Sync)>;

fn accepts_ok(accepts: Accepts<'_>, rec: &DeviceBanRecord) -> bool {
    accepts.is_none_or(|f| f(rec))
}

pub struct RefusalDeviceBlocksRepo {
    store: Store,
}

async fn get_row<C: GenericClient>(c: &C, id: &str) -> Result<Option<DeviceRow>> {
    Ok(c.query_opt(
        "SELECT * FROM refusal_device_blocks WHERE device_id = $1",
        &[&id],
    )
    .await?
    .as_ref()
    .map(DeviceRow::from_row))
}

async fn get_active<C: GenericClient>(
    c: &C,
    id: &str,
    now: i64,
) -> Result<Option<DeviceBanRecord>> {
    if id.is_empty() {
        return Ok(None);
    }
    Ok(get_row(c, id)
        .await?
        .filter(|r| r.active(now))
        .map(|r| r.to_rec()))
}

async fn device_subjects<C: GenericClient>(
    c: &C,
    identity: &BanIdentity,
) -> Result<Vec<DeviceSubject>> {
    let mut values: Vec<&str> = Vec::new();
    for v in [nz(&identity.device_id), nz(&identity.machine_id)]
        .into_iter()
        .flatten()
    {
        if !values.contains(&v) {
            values.push(v);
        }
    }
    let mut out = Vec::new();
    for value in values {
        let alias = subject_key(identity, "device", Some(value));
        let key = c
            .query_opt(
                "SELECT device_key FROM risk_device_aliases WHERE alias_key = $1",
                &[&alias],
            )
            .await?
            .map(|r| r.get::<_, String>(0))
            .filter(|k| !k.is_empty())
            .unwrap_or_else(|| alias.clone());
        out.push(DeviceSubject {
            alias,
            key,
            value: value.to_string(),
        });
    }
    Ok(out)
}

async fn find_ban<C: GenericClient>(
    c: &C,
    identity: &BanIdentity,
    now: i64,
    accepts: Accepts<'_>,
) -> Result<Option<DeviceBanRecord>> {
    let skey = session_key(identity);
    if !skey.is_empty() {
        if let Some(s) = get_active(c, &skey, now).await? {
            if s.subject_kind == "session" && accepts_ok(accepts, &s) {
                return Ok(Some(s));
            }
        }
    }
    for sub in device_subjects(c, identity).await? {
        if let Some(d) = get_active(c, &sub.key, now).await? {
            if d.subject_kind == "device" && accepts_ok(accepts, &d) {
                return Ok(Some(d));
            }
        }
        if let Some(legacy) = get_row(c, &sub.value).await? {
            if nz(&legacy.identity_value).is_none() && legacy.active(now) {
                let rec = legacy.to_rec();
                if accepts_ok(accepts, &rec) {
                    return Ok(Some(rec));
                }
            }
        }
    }
    Ok(None)
}

const VIOLATION_SQL: &str = "INSERT INTO refusal_device_blocks (
        device_id, first_seen_at, last_seen_at, source_request_id, fingerprint, reason,
        subject_kind, identity_value, session_id, violations, expires_at
      ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
      ON CONFLICT(device_id) DO UPDATE SET
        last_seen_at = excluded.last_seen_at, source_request_id = excluded.source_request_id,
        fingerprint = excluded.fingerprint, reason = excluded.reason, session_id = excluded.session_id,
        violations = excluded.violations, expires_at = excluded.expires_at";

impl RefusalDeviceBlocksRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    fn changed(&self) {
        self.store
            .cache()
            .on_tables_mutated(&["refusal_device_blocks"]);
    }

    /// The ban on this subject while it still runs; an ended ban is `None`.
    pub async fn get(&self, device_id: &str) -> Result<Option<DeviceBanRecord>> {
        let id = js_trim(device_id);
        let c = self.store.db().hot().await?;
        get_active(&c, id, self.store.now_ms()).await
    }

    /// Raw stored ban record regardless of expiration (used by admin unban/cleanup paths).
    pub async fn get_raw(&self, device_id: &str) -> Result<Option<DeviceBanRecord>> {
        let id = js_trim(device_id);
        if id.is_empty() {
            return Ok(None);
        }
        let c = self.store.db().hot().await?;
        Ok(get_row(&c, id).await?.map(|r| r.to_rec()))
    }

    /// `findBan(identity, now, accepts)`.
    pub async fn find_ban(
        &self,
        identity: &BanIdentity,
        accepts: Accepts<'_>,
    ) -> Result<Option<DeviceBanRecord>> {
        let c = self.store.db().hot().await?;
        find_ban(&c, identity, self.store.now_ms(), accepts).await
    }

    pub async fn device_subjects(&self, identity: &BanIdentity) -> Result<Vec<DeviceSubject>> {
        let c = self.store.db().hot().await?;
        device_subjects(&c, identity).await
    }

    /// `recordViolation(identity, …)`: one serialised transaction (see module docs).
    pub async fn record_violation(
        &self,
        identity: &BanIdentity,
        input: &ViolationInput,
        accepts: Accepts<'_>,
    ) -> Result<Option<DeviceBanRecord>> {
        if nz(&identity.device_id).is_none()
            && nz(&identity.machine_id).is_none()
            && nz(&identity.session_id).is_none()
        {
            return Ok(None);
        }
        let now = self.store.now_ms();
        let out =
            retry_conflicts(|| self.record_violation_tx(identity, input, accepts, now)).await?;
        self.changed();
        Ok(out)
    }

    async fn record_violation_tx(
        &self,
        identity: &BanIdentity,
        input: &ViolationInput,
        accepts: Accepts<'_>,
        now: i64,
    ) -> Result<Option<DeviceBanRecord>> {
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        tx.execute(LOCK_SQL, &[]).await?;
        let skey = session_key(identity);
        let at = iso_from_ms(now);
        let why =
            utf16_prefix(input.reason.as_deref().unwrap_or("refusal_guard"), 160).into_owned();
        let existing = find_ban(&tx, identity, now, accepts).await?;
        let subjects = device_subjects(&tx, identity).await?;
        let mut prior: Option<DeviceRow> = None;
        for s in &subjects {
            if let Some(r) = get_row(&tx, &s.key).await? {
                prior = Some(r);
                break;
            }
        }
        let device_key: Option<String> = match &existing {
            Some(e) if e.subject_kind == "device" && e.identity_value != e.device_id => {
                Some(e.device_id.clone())
            }
            _ => prior
                .as_ref()
                .map(|p| p.device_id.clone())
                .or_else(|| subjects.first().map(|s| s.key.clone())),
        }
        .filter(|k| !k.is_empty());
        let violations: i64 = match existing.as_ref().map(|e| e.violations).filter(|v| *v != 0) {
            Some(v) => v,
            None => prior.as_ref().map(|p| p.violations as i64).unwrap_or(0) + 1,
        };
        let minutes = ban_minutes_for(&input.steps, violations);
        let expires_at = iso_from_ms(now + minutes * 60_000);
        if let (Some(dk), None) = (&device_key, &existing) {
            let identity_value = prior
                .as_ref()
                .and_then(|p| nz(&p.identity_value).map(str::to_string))
                .or_else(|| nz(&identity.device_id).map(str::to_string))
                .or_else(|| nz(&identity.machine_id).map(str::to_string));
            tx.execute(
                VIOLATION_SQL,
                &[
                    dk,
                    &at,
                    &at,
                    &input.request_id,
                    &input.fingerprint,
                    &why,
                    &"device",
                    &identity_value,
                    &nz(&identity.session_id),
                    &(violations as i32),
                    &expires_at,
                ],
            )
            .await?;
        }
        if let Some(dk) = &device_key {
            if existing.as_ref().is_none_or(|e| &e.device_id == dk) {
                for s in &subjects {
                    if &s.alias != dk && get_row(&tx, &s.key).await?.is_none() {
                        tx.execute(
                            "INSERT INTO risk_device_aliases (alias_key, device_key) VALUES ($1, $2) ON CONFLICT DO NOTHING",
                            &[&s.alias, dk],
                        )
                        .await?;
                    }
                }
            }
        }
        if !skey.is_empty() {
            let prior_session = get_row(&tx, &skey).await?;
            let rewrite = match &prior_session {
                None => true,
                Some(p) => !p.active(now) || accepts.is_some_and(|f| !f(&p.to_rec())),
            };
            if rewrite {
                let session_expires =
                    iso_from_ms(now + minutes.max(MAX_TIMED_BAN_MINUTES) * 60_000);
                tx.execute(
                    VIOLATION_SQL,
                    &[
                        &skey,
                        &at,
                        &at,
                        &input.request_id,
                        &input.fingerprint,
                        &why,
                        &"session",
                        &nz(&identity.session_id),
                        &nz(&identity.session_id),
                        &(violations as i32),
                        &session_expires,
                    ],
                )
                .await?;
            }
        }
        let result = match existing {
            Some(e) => Some(e),
            None => {
                let k = device_key.clone().unwrap_or_else(|| skey.clone());
                if k.is_empty() {
                    None
                } else {
                    get_row(&tx, &k).await?.map(|r| r.to_rec())
                }
            }
        };
        tx.commit().await?;
        Ok(result)
    }

    /// `block(...)`: a running ban is reported as is (`created: false`); a new or ended one starts
    /// the next step of `steps`.
    pub async fn block(&self, input: &TimedBlockInput) -> Result<Option<DeviceBanRecord>> {
        let id = js_trim(&input.device_id).to_string();
        if id.is_empty() {
            return Ok(None);
        }
        let now = self.store.now_ms();
        let out = retry_conflicts(|| self.block_tx(&id, input, now)).await?;
        if out.as_ref().is_some_and(|r| r.created == Some(true)) {
            self.changed();
        }
        Ok(out)
    }

    async fn block_tx(
        &self,
        id: &str,
        input: &TimedBlockInput,
        now: i64,
    ) -> Result<Option<DeviceBanRecord>> {
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        tx.execute(LOCK_SQL, &[]).await?;
        let row = get_row(&tx, id).await?;
        if let Some(r) = row.as_ref().filter(|r| r.active(now)) {
            let mut rec = r.to_rec();
            rec.created = Some(false);
            tx.commit().await?;
            return Ok(Some(rec));
        }
        let violations = row.as_ref().map(|r| r.violations as i64).unwrap_or(0) + 1;
        let at = iso_from_ms(now);
        let expires_at = iso_from_ms(now + ban_minutes_for(&input.steps, violations) * 60_000);
        let first_seen = row
            .as_ref()
            .map(|r| r.first_seen_at.clone())
            .unwrap_or_else(|| at.clone());
        let reason = input
            .reason
            .as_deref()
            .or(Some("refusal_guard"))
            .filter(|r| !r.is_empty())
            .map(|r| utf16_prefix(r, 80).into_owned());
        tx.execute(
            "INSERT INTO refusal_device_blocks (
        device_id, first_seen_at, last_seen_at, hit_count,
        source_request_id, fingerprint, reason, violations, expires_at
      ) VALUES ($1, $2, $3, 0, $4, $5, $6, $7, $8)
      ON CONFLICT(device_id) DO UPDATE SET
        last_seen_at = excluded.last_seen_at, source_request_id = excluded.source_request_id,
        fingerprint = excluded.fingerprint, reason = excluded.reason,
        violations = excluded.violations, expires_at = excluded.expires_at",
            &[
                &id,
                &first_seen,
                &at,
                &input.request_id,
                &input.fingerprint,
                &reason,
                &(violations as i32),
                &expires_at,
            ],
        )
        .await?;
        let rec = get_row(&tx, id).await?.map(|r| {
            let mut rec = r.to_rec();
            rec.created = Some(true);
            rec
        });
        tx.commit().await?;
        Ok(rec)
    }

    /// `hit(deviceId)`: atomic counter bump, then the active ban.
    pub async fn hit(&self, device_id: &str) -> Result<Option<DeviceBanRecord>> {
        let now = self.store.now_iso();
        self.hit_at(device_id, now).await
    }

    /// [`Self::hit`] with the hit time taken by the caller: a write queued behind other
    /// writes still records when the hit happened (Node stamps it synchronously).
    pub async fn hit_at(&self, device_id: &str, now: String) -> Result<Option<DeviceBanRecord>> {
        let id = js_trim(device_id);
        if id.is_empty() {
            return Ok(None);
        }
        {
            let c = self.store.db().write().await?;
            c.execute(
                "UPDATE refusal_device_blocks SET hit_count = hit_count + 1, last_seen_at = $1 WHERE device_id = $2",
                &[&now, &id],
            )
            .await?;
        }
        self.get(id).await
    }

    /// Bans still running, latest first.
    pub async fn list(&self, limit: Option<i64>) -> Result<Vec<DeviceBanRecord>> {
        let n = clamp_limit(limit, 200, 500);
        let now = self.store.now_ms();
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                "SELECT * FROM refusal_device_blocks ORDER BY last_seen_at DESC, device_id LIMIT $1",
                &[&n],
            )
            .await?;
        Ok(rows
            .iter()
            .map(DeviceRow::from_row)
            .filter(|r| r.active(now))
            .map(|r| r.to_rec())
            .collect())
    }

    /// All stored bans (active, permanent, and expired), latest first, for the admin panel.
    pub async fn list_all(&self, limit: Option<i64>) -> Result<Vec<DeviceBanRecord>> {
        let n = clamp_limit(limit, 200, 500);
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                "SELECT * FROM refusal_device_blocks ORDER BY last_seen_at DESC, device_id LIMIT $1",
                &[&n],
            )
            .await?;
        Ok(rows
            .iter()
            .map(DeviceRow::from_row)
            .map(|r| r.to_rec())
            .collect())
    }

    pub async fn count(&self) -> Result<i64> {
        let c = self.store.db().hot().await?;
        Ok(
            c.query_one("SELECT COUNT(*) AS n FROM refusal_device_blocks", &[])
                .await?
                .get(0),
        )
    }

    pub async fn remove(&self, device_id: &str) -> Result<bool> {
        let id = js_trim(device_id);
        if id.is_empty() {
            return Ok(false);
        }
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "DELETE FROM refusal_device_blocks WHERE device_id = $1",
                &[&id],
            )
            .await?;
        drop(c);
        self.changed();
        Ok(n > 0)
    }

    pub async fn clear(&self) -> Result<u64> {
        let c = self.store.db().write().await?;
        let n = c.execute("DELETE FROM refusal_device_blocks", &[]).await?;
        drop(c);
        self.changed();
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_row(expires_at: Option<&str>) -> DeviceRow {
        DeviceRow {
            device_id: "risk:abc".into(),
            first_seen_at: "2026-01-01T00:00:00.000Z".into(),
            last_seen_at: "2026-01-01T00:05:00.000Z".into(),
            hit_count: 3,
            source_request_id: Some("req-1".into()),
            fingerprint: None,
            reason: Some("refusal_guard".into()),
            subject_kind: "device".into(),
            identity_value: Some("dev-1".into()),
            session_id: Some("sess-1".into()),
            violations: 3,
            expires_at: expires_at.map(str::to_owned),
        }
    }

    #[test]
    fn permanent_ban_stays_active_and_preserves_null_expires_at() {
        let row = sample_row(None);
        let far_future = parse_date_ms("2027-01-01T00:00:00.000Z").unwrap();
        assert!(row.active(far_future));
        let rec = row.to_rec();
        assert_eq!(rec.expires_at, None);
    }

    #[test]
    fn timed_ban_active_before_expiry_and_inactive_after() {
        let row = sample_row(Some("2026-01-01T01:00:00.000Z"));
        let before = parse_date_ms("2026-01-01T00:30:00.000Z").unwrap();
        let after = parse_date_ms("2026-01-01T01:00:01.000Z").unwrap();
        assert!(row.active(before));
        assert!(!row.active(after));
        assert_eq!(
            row.to_rec().expires_at.as_deref(),
            Some("2026-01-01T01:00:00.000Z")
        );
    }
}
