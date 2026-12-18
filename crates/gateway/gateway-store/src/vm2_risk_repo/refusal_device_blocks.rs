//! `refusal_device_blocks` + `risk_device_aliases` adapter over `GatewayStore`'s PG pool.

use super::js_compat::{iso_from_ms, js_trim, parse_date_ms, utf16_prefix};
use super::{
    RISK_BANS_DEVICE_PREFIX, Vm2Result, Vm2RiskStore, clamp_limit, map_pg_err, retry_conflicts,
};
use deadpool_postgres::GenericClient;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_postgres::Row;

pub const DEFAULT_BAN_STEPS: &[i64] = &[10, 30, 1440, 0];
pub const MAX_TIMED_BAN_MINUTES: i64 = 60;
const LOCK_SQL: &str =
    "SELECT pg_advisory_xact_lock(hashtext('vm2store:refusal_device_blocks'), 0)";

pub fn timed_ban_steps(steps: &[f64]) -> Vec<i64> {
    let list: Vec<f64> = if steps.is_empty() {
        DEFAULT_BAN_STEPS.iter().map(|&n| n as f64).collect()
    } else {
        steps.to_vec()
    };
    let last_idx = list.len().saturating_sub(1);
    let mut longest = 0i64;
    list.iter()
        .enumerate()
        .map(|(i, &m)| {
            if m.is_finite() && m.fract() == 0.0 && m > 0.0 {
                let mins = (m as i64).min(525_600);
                longest = longest.max(mins);
                mins
            } else if m == 0.0 && i == last_idx {
                0
            } else if longest > 0 {
                longest
            } else {
                MAX_TIMED_BAN_MINUTES
            }
        })
        .collect()
}

pub fn ban_minutes_for(steps: &[f64], violations: i64) -> i64 {
    let timed = timed_ban_steps(steps);
    let idx = violations.max(1).min(timed.len() as i64) - 1;
    timed[idx as usize]
}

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

    fn expiry(&self) -> String {
        self.expires_at
            .as_ref()
            .filter(|e| !e.is_empty())
            .cloned()
            .unwrap_or_default()
    }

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
            expires_at: self.expiry(),
            created: None,
        }
    }
}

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
    pub expires_at: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub created: Option<bool>,
}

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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSubject {
    pub alias: String,
    pub key: String,
    pub value: String,
}

#[derive(Clone, Debug, Default)]
pub struct ViolationInput {
    pub request_id: Option<String>,
    pub fingerprint: Option<String>,
    pub reason: Option<String>,
    pub steps: Vec<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TimedBlockInput {
    pub device_id: String,
    pub request_id: Option<String>,
    pub fingerprint: Option<String>,
    pub reason: Option<String>,
    #[serde(default)]
    pub steps: Vec<f64>,
}

type Accepts<'a> = Option<&'a (dyn Fn(&DeviceBanRecord) -> bool + Sync)>;

fn accepts_ok(accepts: Accepts<'_>, rec: &DeviceBanRecord) -> bool {
    accepts.is_none_or(|f| f(rec))
}

async fn get_row<C: GenericClient>(c: &C, id: &str) -> Vm2Result<Option<DeviceRow>> {
    Ok(c.query_opt(
        "SELECT * FROM refusal_device_blocks WHERE device_id = $1",
        &[&id],
    )
    .await
    .map_err(map_pg_err)?
    .as_ref()
    .map(DeviceRow::from_row))
}

async fn get_active<C: GenericClient>(
    c: &C,
    id: &str,
    now: i64,
) -> Vm2Result<Option<DeviceBanRecord>> {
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
) -> Vm2Result<Vec<DeviceSubject>> {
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
            .await
            .map_err(map_pg_err)?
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
) -> Vm2Result<Option<DeviceBanRecord>> {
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

pub struct RefusalDeviceBlocksRepo {
    store: Vm2RiskStore,
}

impl RefusalDeviceBlocksRepo {
    pub fn new(store: Vm2RiskStore) -> Self {
        Self { store }
    }

    fn changed(&self) {
        self.store.notify_risk_prefixes(&[RISK_BANS_DEVICE_PREFIX]);
    }

    pub async fn get(&self, device_id: &str) -> Vm2Result<Option<DeviceBanRecord>> {
        let id = js_trim(device_id);
        let c = self.store.get_conn().await?;
        get_active(&c, id, self.store.now_ms()).await
    }

    pub async fn find_ban(
        &self,
        identity: &BanIdentity,
        accepts: Accepts<'_>,
    ) -> Vm2Result<Option<DeviceBanRecord>> {
        let c = self.store.get_conn().await?;
        find_ban(&c, identity, self.store.now_ms(), accepts).await
    }

    pub async fn device_subjects(&self, identity: &BanIdentity) -> Vm2Result<Vec<DeviceSubject>> {
        let c = self.store.get_conn().await?;
        device_subjects(&c, identity).await
    }

    pub async fn record_violation(
        &self,
        identity: &BanIdentity,
        input: &ViolationInput,
        accepts: Accepts<'_>,
    ) -> Vm2Result<Option<DeviceBanRecord>> {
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
    ) -> Vm2Result<Option<DeviceBanRecord>> {
        let mut conn = self.store.get_conn().await?;
        let tx = conn.transaction().await.map_err(map_pg_err)?;
        tx.execute(LOCK_SQL, &[]).await.map_err(map_pg_err)?;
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
        let expires_at: Option<String> = (minutes > 0).then(|| iso_from_ms(now + minutes * 60_000));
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
            .await
            .map_err(map_pg_err)?;
        }
        if let Some(dk) = &device_key {
            if existing.as_ref().is_none_or(|e| &e.device_id == dk) {
                for s in &subjects {
                    if &s.alias != dk && get_row(&tx, &s.key).await?.is_none() {
                        tx.execute(
                            "INSERT INTO risk_device_aliases (alias_key, device_key) VALUES ($1, $2) ON CONFLICT DO NOTHING",
                            &[&s.alias, dk],
                        )
                        .await
                        .map_err(map_pg_err)?;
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
                let sess_violations = prior_session
                    .as_ref()
                    .map(|p| p.violations as i64)
                    .unwrap_or(0)
                    + 1;
                let sess_minutes = ban_minutes_for(&input.steps, sess_violations);
                let session_expires: Option<String> =
                    (sess_minutes > 0).then(|| iso_from_ms(now + sess_minutes * 60_000));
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
                        &(sess_violations as i32),
                        &session_expires,
                    ],
                )
                .await
                .map_err(map_pg_err)?;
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
        tx.commit().await.map_err(map_pg_err)?;
        Ok(result)
    }

    pub async fn block(&self, input: &TimedBlockInput) -> Vm2Result<Option<DeviceBanRecord>> {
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
    ) -> Vm2Result<Option<DeviceBanRecord>> {
        let mut conn = self.store.get_conn().await?;
        let tx = conn.transaction().await.map_err(map_pg_err)?;
        tx.execute(LOCK_SQL, &[]).await.map_err(map_pg_err)?;
        let row = get_row(&tx, id).await?;
        if let Some(r) = row.as_ref().filter(|r| r.active(now)) {
            let mut rec = r.to_rec();
            rec.created = Some(false);
            tx.commit().await.map_err(map_pg_err)?;
            return Ok(Some(rec));
        }
        let violations = row.as_ref().map(|r| r.violations as i64).unwrap_or(0) + 1;
        let at = iso_from_ms(now);
        let minutes = ban_minutes_for(&input.steps, violations);
        let expires_at: Option<String> = (minutes > 0).then(|| iso_from_ms(now + minutes * 60_000));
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
        .await
        .map_err(map_pg_err)?;
        let rec = get_row(&tx, id).await?.map(|r| {
            let mut rec = r.to_rec();
            rec.created = Some(true);
            rec
        });
        tx.commit().await.map_err(map_pg_err)?;
        Ok(rec)
    }

    pub async fn hit_at(&self, device_id: &str, now: String) -> Vm2Result<Option<DeviceBanRecord>> {
        let id = js_trim(device_id);
        if id.is_empty() {
            return Ok(None);
        }
        {
            let c = self.store.get_conn().await?;
            c.execute(
                "UPDATE refusal_device_blocks SET hit_count = hit_count + 1, last_seen_at = $1 WHERE device_id = $2",
                &[&now, &id],
            )
            .await
            .map_err(map_pg_err)?;
        }
        self.get(id).await
    }

    pub async fn list(&self, limit: Option<i64>) -> Vm2Result<Vec<DeviceBanRecord>> {
        let n = clamp_limit(limit, 200, 500);
        let now = self.store.now_ms();
        let c = self.store.get_conn().await?;
        let rows = c
            .query(
                "SELECT * FROM refusal_device_blocks ORDER BY last_seen_at DESC, device_id LIMIT $1",
                &[&n],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(rows
            .iter()
            .map(DeviceRow::from_row)
            .filter(|r| r.active(now))
            .map(|r| r.to_rec())
            .collect())
    }

    pub async fn remove(&self, device_id: &str) -> Vm2Result<bool> {
        let id = js_trim(device_id);
        if id.is_empty() {
            return Ok(false);
        }
        let c = self.store.get_conn().await?;
        let n = c
            .execute(
                "DELETE FROM refusal_device_blocks WHERE device_id = $1",
                &[&id],
            )
            .await
            .map_err(map_pg_err)?;
        drop(c);
        self.changed();
        Ok(n > 0)
    }

    pub async fn clear(&self) -> Vm2Result<u64> {
        let c = self.store.get_conn().await?;
        let n = c
            .execute("DELETE FROM refusal_device_blocks", &[])
            .await
            .map_err(map_pg_err)?;
        drop(c);
        self.changed();
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_ban_steps_and_active_support_four_tier_and_permanent() {
        assert_eq!(timed_ban_steps(&[]), vec![10, 30, 1440, 0]);
        assert_eq!(
            timed_ban_steps(&[10.0, 30.0, 1440.0, 0.0]),
            vec![10, 30, 1440, 0]
        );
        assert_eq!(ban_minutes_for(&[], 1), 10);
        assert_eq!(ban_minutes_for(&[], 2), 30);
        assert_eq!(ban_minutes_for(&[], 3), 1440);
        assert_eq!(ban_minutes_for(&[], 4), 0);
        assert_eq!(ban_minutes_for(&[], 10), 0);

        let base_row = DeviceRow {
            device_id: "d1".into(),
            first_seen_at: "2026-01-01T00:00:00.000Z".into(),
            last_seen_at: "2026-01-01T00:00:00.000Z".into(),
            hit_count: 0,
            source_request_id: None,
            fingerprint: None,
            reason: None,
            subject_kind: "device".into(),
            identity_value: Some("dev-1".into()),
            session_id: None,
            violations: 4,
            expires_at: None,
        };
        let far_future = parse_date_ms("2099-01-01T00:00:00.000Z").unwrap();
        assert!(base_row.active(far_future));
        assert_eq!(base_row.expiry(), "");

        let empty_exp = DeviceRow {
            expires_at: Some(String::new()),
            ..base_row.clone()
        };
        assert!(empty_exp.active(far_future));
        assert_eq!(empty_exp.expiry(), "");

        let expired = DeviceRow {
            expires_at: Some("2026-01-01T00:10:00.000Z".into()),
            ..base_row
        };
        let after = parse_date_ms("2026-01-01T00:10:01.000Z").unwrap();
        let before = parse_date_ms("2026-01-01T00:09:59.000Z").unwrap();
        assert!(expired.active(before));
        assert!(!expired.active(after));
    }
}
