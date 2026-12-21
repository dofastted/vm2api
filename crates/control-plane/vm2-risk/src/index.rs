//! `RiskIndex`: every risk table in memory, so the request path never queries PostgreSQL
//! (architecture.md §7.3). Loaded in full at start; after each committed write the
//! [`crate::writer::RiskWriter`] re-reads the touched rows and applies them here, so a write is
//! visible to the next request at once (Node: device bans and cooldowns were read from PG per
//! request — same answers; refusal fingerprints came from a 60 s per-process snapshot that its
//! own writes patched — also the same in one process, fresher across processes).
//!
//! Reads mirror the Node repositories exactly:
//! - devices: `RefusalDeviceBlocksRepo.get` / `findBan` / `deviceSubjects` (refusal-device-blocks-repo.mjs:94-120);
//! - cooldowns: `PolicyDeviceCooldownsRepo.get` (policy-device-cooldowns-repo.mjs:99), string compare
//!   of ISO times;
//! - fingerprints: `RefusalGuardsRepo.get` / `nearest` (refusal-guards-repo.mjs:200, :345), the
//!   signature list in load order, re-remembered rows keeping their place.

use gateway_store::StoreError;
use gateway_store::vm2_risk_repo::js_compat::{iso_from_ms, js_trim, parse_date_ms};
use gateway_store::vm2_risk_repo::policy_device_cooldowns::{
    CooldownRecord, DISTINCT_FINGERPRINTS_THRESHOLD,
};
use gateway_store::vm2_risk_repo::refusal_device_blocks::{
    BanIdentity, DeviceBanRecord, DeviceSubject, MAX_TIMED_BAN_MINUTES, subject_key,
};
use gateway_store::vm2_risk_repo::refusal_guards::GuardRecord;
use gateway_store::vm2_risk_repo::refusal_session_blocks::SessionBlockRecord;
use gateway_store::vm2_risk_repo::similarity::signature_similarity;
use gateway_store::vm2_risk_repo::{Vm2Result, Vm2RiskStore};
use parking_lot::RwLock;
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use tokio_postgres::Row;

use crate::fingerprint::decode_signature;
use crate::js::{Obj, vs, vs_opt};
use vm2_jscompat::json::Value;

/// A raw `refusal_device_blocks` row (the index keeps raw `identity_value` / `expires_at`).
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceRow {
    pub device_id: String,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub hit_count: i64,
    pub source_request_id: Option<String>,
    pub fingerprint: Option<String>,
    pub reason: Option<String>,
    pub subject_kind: String,
    pub identity_value: Option<String>,
    pub session_id: Option<String>,
    pub violations: i64,
    pub expires_at: Option<String>,
}

impl DeviceRow {
    pub fn from_row(r: &Row) -> Self {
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
            violations: i64::from(r.get::<_, i32>("violations")),
            expires_at: r.get("expires_at"),
        }
    }

    /// The raw row behind a record a write returned (the index re-read failed). `rowToRec` filled
    /// `identity_value` with the device id and `expires_at` with the computed end; the raw columns
    /// of `prev` (the row the index already had) are kept where the record can not tell them.
    pub fn from_record(r: &DeviceBanRecord, prev: Option<&DeviceRow>) -> Self {
        DeviceRow {
            device_id: r.device_id.clone(),
            first_seen_at: r.first_seen_at.clone(),
            last_seen_at: r.last_seen_at.clone(),
            hit_count: r.hit_count,
            source_request_id: r.source_request_id.clone(),
            fingerprint: r.fingerprint.clone(),
            reason: r.reason.clone(),
            subject_kind: r.subject_kind.clone(),
            identity_value: prev.map(|p| p.identity_value.clone()).unwrap_or_else(|| {
                (r.identity_value != r.device_id).then(|| r.identity_value.clone())
            }),
            session_id: r.session_id.clone(),
            violations: r.violations,
            expires_at: Some(r.expires_at.clone()).filter(|e| !e.is_empty()),
        }
    }

    /// `banExpiry(row)`: stored end, or first_seen + 60 min for rows saved without one.
    pub fn expiry(&self) -> String {
        if let Some(e) = self.expires_at.as_ref().filter(|e| !e.is_empty()) {
            return e.clone();
        }
        let since = parse_date_ms(&self.first_seen_at).unwrap_or(0);
        iso_from_ms(since + MAX_TIMED_BAN_MINUTES * 60_000)
    }

    /// `banActive(row, now)`.
    pub fn active(&self, now_ms: i64) -> bool {
        parse_date_ms(&self.expiry()).is_some_and(|t| t > now_ms)
    }

    /// `rowToRec(row)` as the store record.
    pub fn to_record(&self) -> DeviceBanRecord {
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
            violations: self.violations,
            expires_at: self.expiry(),
            created: None,
        }
    }
}

/// `rowToRec` of a device ban as the Node object (`match.row`).
pub fn device_record_value(r: &DeviceBanRecord) -> Value {
    Obj::new()
        .str("device_id", &r.device_id)
        .str("first_seen_at", &r.first_seen_at)
        .str("last_seen_at", &r.last_seen_at)
        .num("hit_count", r.hit_count as f64)
        .set("source_request_id", vs_opt(r.source_request_id.as_deref()))
        .set("fingerprint", vs_opt(r.fingerprint.as_deref()))
        .set("reason", vs_opt(r.reason.as_deref()))
        .str("subject_kind", &r.subject_kind)
        .str("identity_value", &r.identity_value)
        .set("session_id", vs_opt(r.session_id.as_deref()))
        .num("violations", r.violations as f64)
        .str("expires_at", &r.expires_at)
        .done()
}

/// `rowToRec` of a refusal fingerprint as the Node object.
pub fn guard_record_value(r: &GuardRecord) -> Value {
    Obj::new()
        .str("fingerprint", &r.fingerprint)
        .str("model", &r.model)
        .str("first_seen_at", &r.first_seen_at)
        .str("last_seen_at", &r.last_seen_at)
        .num("hit_count", r.hit_count as f64)
        .set("source_request_id", vs_opt(r.source_request_id.as_deref()))
        .set("error_message", vs_opt(r.error_message.as_deref()))
        .set("preview", vs_opt(r.preview.as_deref()))
        .set("expires_at", vs_opt(r.expires_at.as_deref()))
        .done()
}

/// serde_json → JS value model (cooldown entries are stored as JSON text).
pub fn from_json(v: &JsonValue) -> Value {
    vm2_jscompat::json::parse(&v.to_string()).unwrap_or(Value::Null)
}

/// `rowToRec` of a cooldown as the Node object.
pub fn cooldown_record_value(r: &CooldownRecord) -> Value {
    Obj::new()
        .str("device_id", &r.device_id)
        .str("first_seen_at", &r.first_seen_at)
        .str("last_seen_at", &r.last_seen_at)
        .str("cooldown_expires_at", &r.cooldown_expires_at)
        .num("hit_count", r.hit_count as f64)
        .num("strike_count", r.strike_count as f64)
        .set("distinct_fingerprints", from_json(&r.distinct_fingerprints))
        .set("last_category", vs_opt(r.last_category.as_deref()))
        .set("last_reason", vs_opt(r.last_reason.as_deref()))
        .done()
}

fn cooldown_from_row(r: &Row) -> CooldownRecord {
    let raw: Option<String> = r.get("distinct_fingerprints");
    let fps =
        serde_json::from_str::<JsonValue>(raw.as_deref().filter(|s| !s.is_empty()).unwrap_or("[]"))
            .unwrap_or_else(|_| JsonValue::Array(Vec::new()));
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

fn session_from_row(r: &Row) -> SessionBlockRecord {
    SessionBlockRecord {
        session_id: r.get("session_id"),
        first_seen_at: r.get("first_seen_at"),
        last_seen_at: r.get("last_seen_at"),
        hit_count: r.get("hit_count"),
        source_request_id: r.get("source_request_id"),
        account_id: r.get("account_id"),
        model: r.get("model"),
        preview: r.get("preview"),
        reason: r.get("reason"),
    }
}

fn guard_from_row(r: &Row) -> (GuardRecord, Option<Vec<u32>>) {
    let rec = GuardRecord {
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
        chunk_signatures: r
            .try_get::<_, Option<String>>("chunk_signatures")
            .ok()
            .flatten()
            .filter(|s| !s.is_empty()),
    };
    let sig = decode_signature(r.get::<_, Option<&str>>("signature"));
    (rec, sig)
}

/// End of a stored guard. Rows older gateways wrote without one get the default TTL.
fn guard_expiry(rec: &GuardRecord) -> Option<i64> {
    rec.expires_at
        .as_deref()
        .and_then(parse_date_ms)
        .or_else(|| Some(parse_date_ms(&rec.first_seen_at)? + gateway_store::REFUSAL_GUARD_TTL_MS))
}

fn expired(exp: Option<i64>, now: i64) -> bool {
    exp.is_some_and(|e| e <= now)
}

/// `cooldown_expires_at` passed / strike threshold not met → not cooling down.
fn cooldown_active(rec: &CooldownRecord, now_iso: &str) -> bool {
    if !rec.cooldown_expires_at.is_empty() && rec.cooldown_expires_at.as_str() <= now_iso {
        return false;
    }
    rec.strike_count >= DISTINCT_FINGERPRINTS_THRESHOLD || rec.has_upstream_marker()
}

#[derive(Default)]
struct Guards {
    by_fp: HashMap<String, (GuardRecord, Option<i64>)>,
    /// `(fingerprint, signature, expires_ms)` in snapshot order.
    signatures: Vec<(String, Vec<u32>, Option<i64>)>,
}

/// `RefusalGuardsRepo.get` outcome.
#[derive(Clone, Debug, PartialEq)]
pub enum GuardLookup {
    Miss,
    /// Found but past `expires_at` (treated as a miss; see `gate::match_stored_refusal`).
    Expired,
    Hit(GuardRecord),
}

/// The in-memory risk state. Cheap reads behind short `RwLock`s; writes only from the writer.
#[derive(Default)]
pub struct RiskIndex {
    devices: RwLock<HashMap<String, DeviceRow>>,
    aliases: RwLock<HashMap<String, String>>,
    sessions: RwLock<HashMap<String, SessionBlockRecord>>,
    cooldowns: RwLock<HashMap<String, CooldownRecord>>,
    guards: RwLock<Guards>,
    /// Every table loaded in full at least once ([`Self::load`]).
    loaded: std::sync::atomic::AtomicBool,
}

/// Schedule of [`load_until_ready`]: wait `first`, doubling up to `max_delay`, at most
/// `max_attempts` loads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadRetry {
    pub first: std::time::Duration,
    pub max_delay: std::time::Duration,
    pub max_attempts: u32,
}

impl Default for LoadRetry {
    /// 1 s, 2 s, 4 s, 8 s, 16 s, then every 30 s; 720 loads (about 6 hours). Each load is four
    /// `SELECT *` on the heavy pool.
    fn default() -> Self {
        LoadRetry {
            first: std::time::Duration::from_secs(1),
            max_delay: std::time::Duration::from_secs(30),
            max_attempts: 720,
        }
    }
}

/// The start-up load (vm2d `review::assemble`): load now; when that fails the index starts empty
/// and [`load_until_ready`] keeps loading in the background (spawned on the current runtime;
/// the handle is returned). `None` = loaded now.
pub async fn load_at_start(
    index: &std::sync::Arc<RiskIndex>,
    store: &Vm2RiskStore,
    retry: LoadRetry,
) -> Option<tokio::task::JoinHandle<std::result::Result<u32, StoreError>>> {
    match index.load(store).await {
        Ok(()) => None,
        Err(e) => {
            tracing::warn!(error = %e, "[review] risk index load failed (starts empty, retrying in the background)");
            Some(tokio::spawn(load_until_ready(
                index.clone(),
                store.clone(),
                retry,
            )))
        }
    }
}

/// Load `index` until it is loaded: the start-up load failed (PostgreSQL down or slow), and until
/// a load succeeds no banned device, cooldown or refusal fingerprint is in memory (Node read
/// device bans and cooldowns from PG per request, so a ban was enforced again as soon as PG
/// answered). Stops early when another path loaded it (a peer / reconnect reload). Answers the
/// number of loads it ran, or the last error once `max_attempts` loads failed.
pub async fn load_until_ready(
    index: std::sync::Arc<RiskIndex>,
    store: Vm2RiskStore,
    retry: LoadRetry,
) -> std::result::Result<u32, StoreError> {
    let mut delay = retry.first;
    let mut attempts = 0;
    loop {
        tokio::time::sleep(delay).await;
        if index.is_loaded() {
            return Ok(attempts);
        }
        attempts += 1;
        match index.load(&store).await {
            Ok(()) => {
                tracing::info!(attempts, "[review] risk index loaded after retry");
                return Ok(attempts);
            }
            Err(e) if attempts >= retry.max_attempts => {
                tracing::error!(error = %e, attempts, "[review] risk index load: giving up");
                return Err(e);
            }
            Err(e) => {
                tracing::warn!(error = %e, attempts, "[review] risk index load failed, retrying");
            }
        }
        delay = (delay * 2).min(retry.max_delay);
    }
}

pub(crate) const GUARD_SELECT: &str =
    "SELECT fingerprint, model, first_seen_at, last_seen_at, hit_count,
              source_request_id, error_message, preview, expires_at, signature
       FROM refusal_guards";

impl RiskIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Load every table (start, backup restore, NOTIFY from a peer). Replaces the whole state.
    pub async fn load(&self, store: &Vm2RiskStore) -> Vm2Result<()> {
        self.reload_devices(store).await?;
        self.reload_sessions(store).await?;
        self.reload_cooldowns(store).await?;
        self.reload_guards(store).await?;
        self.loaded
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    /// Whether a full [`Self::load`] succeeded (start-up, retry, or a peer / reconnect reload).
    pub fn is_loaded(&self) -> bool {
        self.loaded.load(std::sync::atomic::Ordering::Acquire)
    }

    pub async fn reload_devices(&self, store: &Vm2RiskStore) -> Vm2Result<()> {
        let c = store.get_conn().await?;
        let rows = c
            .query("SELECT * FROM refusal_device_blocks", &[])
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let aliases = c
            .query("SELECT alias_key, device_key FROM risk_device_aliases", &[])
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let devices: HashMap<String, DeviceRow> = rows
            .iter()
            .map(|r| {
                let d = DeviceRow::from_row(r);
                (d.device_id.clone(), d)
            })
            .collect();
        let aliases: HashMap<String, String> =
            aliases.iter().map(|r| (r.get(0), r.get(1))).collect();
        *self.devices.write() = devices;
        *self.aliases.write() = aliases;
        Ok(())
    }

    pub async fn reload_sessions(&self, store: &Vm2RiskStore) -> Vm2Result<()> {
        let c = store.get_conn().await?;
        let rows = c
            .query("SELECT * FROM refusal_session_blocks", &[])
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        *self.sessions.write() = rows
            .iter()
            .map(|r| {
                let s = session_from_row(r);
                (s.session_id.clone(), s)
            })
            .collect();
        Ok(())
    }

    pub async fn reload_cooldowns(&self, store: &Vm2RiskStore) -> Vm2Result<()> {
        let c = store.get_conn().await?;
        let rows = c
            .query("SELECT * FROM policy_device_cooldowns", &[])
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        *self.cooldowns.write() = rows
            .iter()
            .map(|r| {
                let s = cooldown_from_row(r);
                (s.device_id.clone(), s)
            })
            .collect();
        Ok(())
    }

    /// The Node snapshot query: rows not yet expired at `now`, in table order.
    pub async fn reload_guards(&self, store: &Vm2RiskStore) -> Vm2Result<()> {
        let now = store.now_ms();
        let c = store.get_conn().await?;
        let rows = c
            .query(
                &format!("{GUARD_SELECT} WHERE expires_at IS NULL OR expires_at > $1"),
                &[&iso_from_ms(now)],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        let mut g = Guards::default();
        for r in &rows {
            let (rec, sig) = guard_from_row(r);
            let exp = guard_expiry(&rec);
            if expired(exp, now) {
                continue;
            }
            if let Some(sig) = sig {
                g.signatures.push((rec.fingerprint.clone(), sig, exp));
            }
            g.by_fp.insert(rec.fingerprint.clone(), (rec, exp));
        }
        *self.guards.write() = g;
        Ok(())
    }

    // ------------------------------------------------------------------ device bans

    /// `RefusalDeviceBlocksRepo.get(id, now)`: the ban while it runs.
    pub fn device_get(&self, device_id: &str, now_ms: i64) -> Option<DeviceBanRecord> {
        let id = js_trim(device_id);
        if id.is_empty() {
            return None;
        }
        self.devices
            .read()
            .get(id)
            .filter(|r| r.active(now_ms))
            .map(DeviceRow::to_record)
    }

    /// The raw row (ended bans included).
    pub fn device_row(&self, device_id: &str) -> Option<DeviceRow> {
        self.devices.read().get(device_id).cloned()
    }

    /// `deviceSubjects(identity)`.
    pub fn device_subjects(&self, identity: &BanIdentity) -> Vec<DeviceSubject> {
        let nz = |v: &Option<String>| v.clone().filter(|s| !s.is_empty());
        let mut values: Vec<String> = Vec::new();
        for v in [nz(&identity.device_id), nz(&identity.machine_id)]
            .into_iter()
            .flatten()
        {
            if !values.contains(&v) {
                values.push(v);
            }
        }
        let aliases = self.aliases.read();
        values
            .into_iter()
            .map(|value| {
                let alias = subject_key(identity, "device", Some(&value));
                let key = aliases
                    .get(&alias)
                    .filter(|k| !k.is_empty())
                    .cloned()
                    .unwrap_or_else(|| alias.clone());
                DeviceSubject { alias, key, value }
            })
            .collect()
    }

    /// `findBan(identity, now, accepts)` (session subject first, then device subjects and legacy rows).
    pub fn find_ban(
        &self,
        identity: &BanIdentity,
        now_ms: i64,
        accepts: Option<&dyn Fn(&DeviceBanRecord) -> bool>,
    ) -> Option<DeviceBanRecord> {
        let ok = |r: &DeviceBanRecord| accepts.is_none_or(|f| f(r));
        let session = identity.session_id.as_deref().filter(|s| !s.is_empty());
        let skey = subject_key(identity, "session", session);
        if !skey.is_empty() {
            if let Some(s) = self.device_get(&skey, now_ms) {
                if s.subject_kind == "session" && ok(&s) {
                    return Some(s);
                }
            }
        }
        for sub in self.device_subjects(identity) {
            if let Some(d) = self.device_get(&sub.key, now_ms) {
                if d.subject_kind == "device" && ok(&d) {
                    return Some(d);
                }
            }
            if let Some(legacy) = self.device_row(&sub.value) {
                if legacy.identity_value.as_deref().is_none_or(str::is_empty)
                    && legacy.active(now_ms)
                {
                    let rec = legacy.to_record();
                    if ok(&rec) {
                        return Some(rec);
                    }
                }
            }
        }
        None
    }

    pub fn device_count(&self) -> usize {
        self.devices.read().len()
    }

    /// Running bans, latest first (`list`).
    pub fn device_list(&self, limit: usize, now_ms: i64) -> Vec<DeviceBanRecord> {
        let g = self.devices.read();
        let mut rows: Vec<&DeviceRow> = g.values().collect();
        rows.sort_by(|a, b| {
            b.last_seen_at
                .cmp(&a.last_seen_at)
                .then_with(|| a.device_id.cmp(&b.device_id))
        });
        rows.into_iter()
            .take(limit)
            .filter(|r| r.active(now_ms))
            .map(DeviceRow::to_record)
            .collect()
    }

    pub(crate) fn apply_device(&self, id: &str, row: Option<DeviceRow>) {
        let mut g = self.devices.write();
        match row {
            Some(r) => {
                g.insert(id.to_string(), r);
            }
            None => {
                g.remove(id);
            }
        }
    }

    pub(crate) fn apply_alias(&self, alias: &str, key: Option<String>) {
        let mut g = self.aliases.write();
        match key {
            Some(k) => {
                g.insert(alias.to_string(), k);
            }
            None => {
                g.remove(alias);
            }
        }
    }

    pub(crate) fn clear_devices(&self) {
        self.devices.write().clear();
    }

    // ------------------------------------------------------------------ sessions

    pub fn session_get(&self, session_id: &str) -> Option<SessionBlockRecord> {
        let id = js_trim(session_id);
        if id.is_empty() {
            return None;
        }
        self.sessions.read().get(id).cloned()
    }

    pub fn session_count(&self) -> usize {
        self.sessions.read().len()
    }

    pub(crate) fn apply_session(&self, id: &str, row: Option<SessionBlockRecord>) {
        let mut g = self.sessions.write();
        match row {
            Some(r) => {
                g.insert(id.to_string(), r);
            }
            None => {
                g.remove(id);
            }
        }
    }

    pub(crate) fn clear_sessions(&self) {
        self.sessions.write().clear();
    }

    // ------------------------------------------------------------------ cooldowns

    /// `PolicyDeviceCooldownsRepo.get(id, nowIso)`: the record only while cooling down.
    pub fn cooldown_get(&self, device_id: &str, now_iso: &str) -> Option<CooldownRecord> {
        let id = js_trim(device_id);
        if id.is_empty() {
            return None;
        }
        self.cooldowns
            .read()
            .get(id)
            .filter(|r| cooldown_active(r, now_iso))
            .cloned()
    }

    /// The raw row (`getRaw`).
    pub fn cooldown_raw(&self, device_id: &str) -> Option<CooldownRecord> {
        self.cooldowns.read().get(js_trim(device_id)).cloned()
    }

    pub fn cooldown_count(&self) -> usize {
        self.cooldowns.read().len()
    }

    /// Devices cooling down right now, latest expiry first (`listActive`).
    pub fn cooldown_list_active(&self, limit: usize, now_iso: &str) -> Vec<CooldownRecord> {
        let g = self.cooldowns.read();
        let mut rows: Vec<&CooldownRecord> = g
            .values()
            .filter(|r| r.cooldown_expires_at.as_str() > now_iso)
            .collect();
        rows.sort_by(|a, b| {
            b.cooldown_expires_at
                .cmp(&a.cooldown_expires_at)
                .then_with(|| a.device_id.cmp(&b.device_id))
        });
        rows.into_iter()
            .take(limit)
            .filter(|r| {
                r.strike_count >= DISTINCT_FINGERPRINTS_THRESHOLD || r.has_upstream_marker()
            })
            .cloned()
            .collect()
    }

    pub(crate) fn apply_cooldown(&self, id: &str, row: Option<CooldownRecord>) {
        let mut g = self.cooldowns.write();
        match row {
            Some(r) => {
                g.insert(id.to_string(), r);
            }
            None => {
                g.remove(id);
            }
        }
    }

    /// Drop the rows `prune(nowIso, windowMs)` deletes by its first predicate (ended and idle).
    pub(crate) fn prune_cooldowns(&self, now_iso: &str, window_ms: i64) {
        let cutoff = iso_from_ms(parse_date_ms(now_iso).unwrap_or(0) - window_ms);
        self.cooldowns.write().retain(|_, r| {
            !(r.cooldown_expires_at.as_str() <= now_iso
                && r.last_seen_at.as_str() <= cutoff.as_str())
        });
    }

    pub(crate) fn clear_cooldowns(&self) {
        self.cooldowns.write().clear();
    }

    // ------------------------------------------------------------------ refusal fingerprints

    // A read under the same lock as reload and incremental changes. Do not
    // memoize an empty index across requests or scan expiration times here.
    pub(crate) fn has_guard_records(&self) -> bool {
        !self.guards.read().by_fp.is_empty()
    }

    pub(crate) fn has_guard_signatures(&self) -> bool {
        !self.guards.read().signatures.is_empty()
    }

    /// `RefusalGuardsRepo.get(fp)`.
    pub fn guard_get(&self, fingerprint: &str, now_ms: i64) -> GuardLookup {
        if fingerprint.is_empty() {
            return GuardLookup::Miss;
        }
        match self.guards.read().by_fp.get(fingerprint) {
            None => GuardLookup::Miss,
            Some((_, exp)) if expired(*exp, now_ms) => GuardLookup::Expired,
            Some((rec, _)) => GuardLookup::Hit(rec.clone()),
        }
    }

    /// `RefusalGuardsRepo.nearest(signature, threshold)`: the highest stored signature at or above
    /// the threshold (first one wins a tie, an exact 1 stops the scan).
    pub fn guard_nearest(
        &self,
        signature: &[u32],
        threshold: f64,
        now_ms: i64,
    ) -> Option<(GuardRecord, f64)> {
        if signature.is_empty() {
            return None;
        }
        let g = self.guards.read();
        let mut best: Option<(&str, f64)> = None;
        for (fp, sig, exp) in &g.signatures {
            if expired(*exp, now_ms) {
                continue;
            }
            let score = signature_similarity(Some(signature), Some(sig));
            if score < threshold {
                continue;
            }
            if best.is_none_or(|(_, b)| score > b) {
                best = Some((fp, score));
            }
            if score == 1.0 {
                break;
            }
        }
        let (fp, score) = best?;
        match g.by_fp.get(fp) {
            Some((rec, exp)) if !expired(*exp, now_ms) => Some((rec.clone(), score)),
            _ => None,
        }
    }

    pub fn guard_count(&self, now_ms: i64) -> usize {
        self.guards
            .read()
            .by_fp
            .values()
            .filter(|(_, e)| !expired(*e, now_ms))
            .count()
    }

    /// Patch after a committed write: `row = None` drops it. A re-remembered fingerprint keeps
    /// its place in the signature list (refusal-guards-repo.mjs:277-288).
    pub(crate) fn apply_guard(
        &self,
        fp: &str,
        row: Option<(GuardRecord, Option<Vec<u32>>)>,
        now_ms: i64,
    ) {
        let mut g = self.guards.write();
        let Some((rec, sig)) = row else {
            g.by_fp.remove(fp);
            g.signatures.retain(|(f, _, _)| f != fp);
            return;
        };
        let exp = guard_expiry(&rec);
        if expired(exp, now_ms) {
            g.by_fp.remove(fp);
            g.signatures.retain(|(f, _, _)| f != fp);
            return;
        }
        g.by_fp.insert(fp.to_string(), (rec, exp));
        let at = g.signatures.iter().position(|(f, _, _)| f == fp);
        match (sig, at) {
            (Some(s), Some(i)) => g.signatures[i] = (fp.to_string(), s, exp),
            (Some(s), None) => g.signatures.push((fp.to_string(), s, exp)),
            (None, Some(i)) => g.signatures[i].2 = exp,
            (None, None) => {}
        }
    }

    /// Patch only the counters (`hit`) when the record is warm.
    pub(crate) fn apply_guard_hit(&self, rec: &GuardRecord) {
        if let Some(entry) = self.guards.write().by_fp.get_mut(&rec.fingerprint) {
            entry.0.hit_count = rec.hit_count;
            entry.0.last_seen_at = rec.last_seen_at.clone();
        }
    }

    pub(crate) fn clear_guards(&self) {
        *self.guards.write() = Guards::default();
    }

    /// Everything the index holds, keys sorted (consistency checks: an incrementally patched
    /// index must equal a fresh load). The signature list is reported as a sorted set because a
    /// reload takes PostgreSQL's row order.
    pub fn snapshot_value(&self) -> Value {
        fn sorted<T>(m: &HashMap<String, T>, f: impl Fn(&T) -> Value) -> Value {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let mut o = vm2_jscompat::json::Object::new();
            for k in keys {
                o.set(k, f(&m[k]));
            }
            Value::Object(o)
        }
        let devices = sorted(&self.devices.read(), |r| {
            Obj::new()
                .set("rec", device_record_value(&r.to_record()))
                .set("identity_value", vs_opt(r.identity_value.as_deref()))
                .set("expires_at", vs_opt(r.expires_at.as_deref()))
                .done()
        });
        let aliases = sorted(&self.aliases.read(), |k| vs(k));
        let sessions = sorted(&self.sessions.read(), |r| {
            Obj::new()
                .str("first_seen_at", &r.first_seen_at)
                .str("last_seen_at", &r.last_seen_at)
                .num("hit_count", r.hit_count as f64)
                .set("reason", vs_opt(r.reason.as_deref()))
                .done()
        });
        let cooldowns = sorted(&self.cooldowns.read(), cooldown_record_value);
        let g = self.guards.read();
        let guards = sorted(&g.by_fp, |(r, _)| guard_record_value(r));
        let mut sigs: Vec<String> = g
            .signatures
            .iter()
            .map(|(f, s, e)| format!("{f}:{}:{e:?}", s.len()))
            .collect();
        sigs.sort();
        Obj::new()
            .set("devices", devices)
            .set("aliases", aliases)
            .set("sessions", sessions)
            .set("cooldowns", cooldowns)
            .set("guards", guards)
            .set(
                "signatures",
                Value::Array(sigs.iter().map(|s| vs(s)).collect()),
            )
            .done()
    }
}

/// `"risk:"`-style subject (re-export for callers building identities).
pub fn session_subject_key(identity: &BanIdentity) -> String {
    subject_key(
        identity,
        "session",
        identity.session_id.as_deref().filter(|s| !s.is_empty()),
    )
}
