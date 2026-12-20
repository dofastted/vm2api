//! Panel sessions with PG `panel_sessions` as the source of truth.
//!
//! Port of the PG write-through path of `src/lib/core/security.mjs` (Node's default
//! `VM2API_SESSION_STORE=redis` with no Redis configured, which is what production runs):
//! `buildNewSession` :978, `createPanelSessionAsync` :1018, `verifyPanelSessionAsync` :1086,
//! `revokePanelSessionAsync` :1201, `revokeUserSessionsAsync` :1251, `resolveSessionRole` :266,
//! `extractUserId` :277, `pruneExpiredPanelSessionsAsync` :885 (10-minute throttle, batches of 500),
//! the 3-second negative cache (:110) and sliding renewal (renew to 7 days once less than half is left).
//!
//! Not ported: the Redis tier (`session:panel:*`, `panel:user_sess:*`) and the legacy
//! `data/panel-sessions.json` file. A session whose PG write fails is kept in an in-process
//! fallback map (Node writes it to that file instead) and promoted to PG on its next successful use.

use crate::jscompat_local::{random_bytes, truthy};
use crate::security::{
    PANEL_TOKEN_PREFIX, READ_ONLY_PANEL_TOKEN_PREFIX, STATELESS_PANEL_TOKEN_PREFIX,
    is_read_only_panel_role, panel_session_key,
};
use crate::store::{
    SessionBackend, SessionRow, SessionUserLookup, SettingsStore, StoreError, UserStore,
};
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

pub const SESSION_TTL_MS: i64 = 7 * 24 * 3600 * 1000;
const NEG_CACHE_TTL_MS: i64 = 3_000;
const PRUNE_INTERVAL_MS: i64 = 10 * 60_000;
const PRUNE_BATCH: i64 = 500;
const MAX_CACHE_ENTRIES: usize = 10_000;

/// A verified session (`{ user, role, buyer, exp, user_id? }`).
#[derive(Clone, Debug, PartialEq)]
pub struct SessionEntry {
    pub user: String,
    pub role: Option<String>,
    pub buyer: Option<Value>,
    pub exp: i64,
    pub user_id: Option<String>,
}

/// Verified session paired with the optional joined user subject from the backend read.
#[derive(Clone, Debug, PartialEq)]
pub struct VerifiedSession {
    pub session: SessionEntry,
    pub subject: SessionUserLookup,
}

impl SessionEntry {
    /// `session.user_id ?? session.buyer?.id` (non-empty).
    pub fn bound_user_id(&self) -> Option<String> {
        if let Some(id) = self.user_id.as_ref() {
            return Some(id.clone());
        }
        let id = self.buyer.as_ref()?.as_object()?.get("id")?;
        match id {
            Value::Null => None,
            other => {
                let s = crate::jscompat_local::js_string(Some(other));
                (!s.is_empty()).then_some(s)
            }
        }
    }
}

/// Fields accepted by `createPanelSessionAsync(username, { role, buyer, userId | user_id })`.
#[derive(Clone, Debug, Default)]
pub struct NewSession {
    pub role: Option<String>,
    pub buyer: Option<Value>,
    pub user_id: Option<Value>,
}

/// `extractUserId(extra)`.
fn extract_user_id(extra: &NewSession) -> Option<String> {
    if let Some(explicit) = extra.user_id.as_ref().filter(|v| !v.is_null()) {
        let s = crate::jscompat_local::js_string(Some(explicit));
        if !s.is_empty() {
            return Some(s);
        }
    }
    let id = extra.buyer.as_ref()?.as_object()?.get("id")?;
    if id.is_null() {
        return None;
    }
    let s = crate::jscompat_local::js_string(Some(id));
    (!s.is_empty()).then_some(s)
}

fn to_row(entry: &SessionEntry) -> SessionRow {
    SessionRow {
        username: entry.user.clone(),
        role: entry
            .role
            .clone()
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| "user".to_owned()),
        user_id: entry.user_id.clone(),
        buyer_json: entry
            .buyer
            .as_ref()
            .map(|b| serde_json::to_string(b).unwrap_or_else(|_| "null".to_owned())),
        exp_ms: entry.exp,
    }
}

fn from_row(row: SessionRow) -> SessionEntry {
    SessionEntry {
        user: row.username,
        role: Some(row.role).filter(|r| !r.is_empty()),
        buyer: row
            .buyer_json
            .filter(|s| !s.is_empty())
            .and_then(|s| serde_json::from_str(&s).ok()),
        exp: row.exp_ms,
        user_id: row.user_id.filter(|s| !s.is_empty()),
    }
}

/// Session service used by the auth layer and the login/logout/2FA handlers.
pub struct SessionService {
    backend: Arc<dyn SessionBackend>,
    users: Arc<dyn UserStore>,
    settings: Option<Arc<dyn SettingsStore>>,
    /// Env admin username (`getPanelAdmin().username`) for role fallback.
    admin_username: String,
    neg_cache: Mutex<HashMap<String, i64>>,
    fallback: Mutex<HashMap<String, SessionEntry>>,
    last_prune: AtomicI64,
    pool_share_not_before: AtomicI64,
}

impl SessionService {
    pub fn new(
        backend: Arc<dyn SessionBackend>,
        users: Arc<dyn UserStore>,
        admin_username: impl Into<String>,
    ) -> Self {
        Self::new_with_settings(backend, users, None, admin_username)
    }

    pub fn new_with_settings(
        backend: Arc<dyn SessionBackend>,
        users: Arc<dyn UserStore>,
        settings: Option<Arc<dyn SettingsStore>>,
        admin_username: impl Into<String>,
    ) -> Self {
        Self {
            backend,
            users,
            settings,
            admin_username: admin_username.into(),
            neg_cache: Mutex::new(HashMap::new()),
            fallback: Mutex::new(HashMap::new()),
            last_prune: AtomicI64::new(0),
            pool_share_not_before: AtomicI64::new(0),
        }
    }

    /// Advance the committed in-process `pool_share.not_before` watermark ONLY after durable PG
    /// persistence succeeds, ensuring stateless `kin-panel-pv.` verification sees it immediately.
    pub fn advance_pool_share_not_before(&self, at_ms: i64) {
        self.pool_share_not_before
            .fetch_max(at_ms, Ordering::AcqRel);
    }

    async fn lookup_role(&self, username: &str) -> Option<String> {
        match self.users.get_by_username(username).await {
            Ok(Some(rec)) if !rec.role.is_empty() => Some(rec.role),
            _ => None,
        }
    }

    async fn maybe_prune(&self, now: i64) {
        let last = self.last_prune.load(Ordering::Relaxed);
        if now - last < PRUNE_INTERVAL_MS {
            return;
        }
        if self
            .last_prune
            .compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        if let Err(e) = self.backend.prune(now, PRUNE_BATCH).await {
            tracing::warn!(error = %e, "panel session prune degraded");
        }
    }

    /// `createPanelSessionAsync(username, ttlMs, extra)` -> token.
    pub async fn create(
        &self,
        username: &str,
        ttl_ms: Option<i64>,
        extra: NewSession,
        now: i64,
    ) -> String {
        let role = match extra.role.clone().filter(|r| !r.is_empty()) {
            Some(r) => r,
            None => self
                .lookup_role(username)
                .await
                .unwrap_or_else(|| "admin".to_owned()),
        };
        let prefix = if is_read_only_panel_role(&role) {
            READ_ONLY_PANEL_TOKEN_PREFIX
        } else {
            PANEL_TOKEN_PREFIX
        };
        let token = format!("{prefix}{}", hex::encode(random_bytes::<24>()));
        let extra = NewSession {
            role: Some(role),
            ..extra
        };
        self.create_with_token(&token, username, ttl_ms, extra, now)
            .await;
        token
    }

    /// Deterministic core of [`Self::create`] (golden replays pass Node's token).
    #[doc(hidden)]
    pub async fn create_with_token(
        &self,
        token: &str,
        username: &str,
        ttl_ms: Option<i64>,
        extra: NewSession,
        now: i64,
    ) {
        let ttl = ttl_ms.filter(|t| *t > 0).unwrap_or(SESSION_TTL_MS);
        let hash = panel_session_key(token);
        let role = match extra.role.clone().filter(|r| !r.is_empty()) {
            Some(r) => r,
            None => self
                .lookup_role(username)
                .await
                .unwrap_or_else(|| "admin".to_owned()),
        };
        let entry = SessionEntry {
            user: username.to_owned(),
            role: Some(role),
            buyer: extra.buyer.clone(),
            exp: now + ttl,
            user_id: extract_user_id(&extra),
        };
        self.neg_cache.lock().remove(&hash);
        if let Err(e) = self.backend.upsert(&hash, &to_row(&entry)).await {
            tracing::warn!(error = %e, "panel session pg upsert degraded; keeping in-process fallback");
            let mut fb = self.fallback.lock();
            if fb.len() >= MAX_CACHE_ENTRIES {
                if let Some(k) = fb.keys().next().cloned() {
                    fb.remove(&k);
                }
            }
            fb.insert(hash.clone(), entry);
        }
        self.maybe_prune(now).await;
    }

    async fn resolve_role(&self, entry: &mut SessionEntry, subject: &SessionUserLookup) {
        if entry.role.is_none() {
            entry.role = match subject {
                SessionUserLookup::Loaded(Some(rec)) if !rec.role.is_empty() => {
                    Some(rec.role.clone())
                }
                SessionUserLookup::Loaded(_) => None,
                SessionUserLookup::NotLoaded => self.lookup_role(&entry.user).await,
            };
        }
        if entry.role.is_none() {
            let admin = !self.admin_username.is_empty() && entry.user == self.admin_username;
            entry.role = Some(if admin { "admin" } else { "user" }.to_owned());
        }
    }

    /// `verifyPanelSessionAsync(token)`.
    pub async fn verify(&self, token: &str, now: i64) -> Option<SessionEntry> {
        self.verify_with_subject(token, now)
            .await
            .ok()
            .flatten()
            .map(|v| v.session)
    }

    /// `verifyPanelSessionAsync(token)` returning any joined user subject from the same PG read
    /// and surfacing backend outages (`Err`) distinctly from missing sessions (`Ok(None)`).
    pub async fn verify_with_subject(
        &self,
        token: &str,
        now: i64,
    ) -> Result<Option<VerifiedSession>, StoreError> {
        if !token.starts_with(PANEL_TOKEN_PREFIX) {
            return Ok(None);
        }
        if token.starts_with(STATELESS_PANEL_TOKEN_PREFIX) {
            // A signed pool-viewer token has no `panel_sessions` row: its role is in the token, so
            // there is no joined user subject. Every failure below answers "no session" (fail
            // closed), never a backend outage.
            let Some(settings) = self.settings.as_ref() else {
                return Ok(None);
            };
            let secret = match settings.get(crate::pool_share::POOL_SHARE_SECRET_KEY).await {
                Ok(Some(Value::String(s))) if s.len() >= 32 => s,
                _ => return Ok(None),
            };
            let db_not_before = match settings
                .get(crate::pool_share::POOL_SHARE_NOT_BEFORE_KEY)
                .await
            {
                Ok(Some(Value::Number(n))) => n.as_i64().unwrap_or(0),
                Ok(Some(Value::String(s))) => s.trim().parse::<i64>().unwrap_or(0),
                Ok(_) => 0,
                // P1-J: Fail closed if revocation cutoff cannot be read from DB.
                Err(e) => {
                    tracing::warn!(error = %e, "[session] pool_share.not_before read failed; failing closed");
                    return Ok(None);
                }
            };
            let not_before = db_not_before.max(self.pool_share_not_before.load(Ordering::Acquire));
            let key = crate::pool_viewer::derive_pool_viewer_key(&secret);
            return Ok(
                crate::pool_viewer::verify_pool_viewer_token(token, &key, now, not_before).map(
                    |session| VerifiedSession {
                        session,
                        subject: SessionUserLookup::NotLoaded,
                    },
                ),
            );
        }
        let hash = panel_session_key(token);
        {
            let mut neg = self.neg_cache.lock();
            match neg.get(&hash).copied() {
                Some(exp) if now < exp => return Ok(None),
                Some(_) => {
                    neg.remove(&hash);
                }
                None => {}
            }
        }
        let mut from_fallback = false;
        let read = self.backend.read_with_subject(&hash).await;
        let (mut entry, mut subject, read_err) = match read {
            Ok(Some(sws)) => {
                if now > sws.session.exp_ms {
                    let user = sws.session.username.clone();
                    self.revoke_hash(&hash, Some(&user)).await;
                    return Ok(None);
                }
                (Some(from_row(sws.session)), sws.subject, None)
            }
            Ok(None) => (None, SessionUserLookup::NotLoaded, None),
            Err(e) => {
                tracing::warn!(error = %e, "panel session pg read degraded");
                (None, SessionUserLookup::NotLoaded, Some(e))
            }
        };
        if entry.is_none() {
            let fb = self.fallback.lock().get(&hash).cloned();
            match fb {
                Some(e) if now <= e.exp => {
                    entry = Some(e);
                    subject = SessionUserLookup::NotLoaded;
                    from_fallback = true;
                }
                Some(_) => {
                    self.fallback.lock().remove(&hash);
                }
                None => {}
            }
        }
        let Some(mut entry) = entry else {
            if let Some(err) = read_err {
                return Err(err);
            }
            let mut neg = self.neg_cache.lock();
            if neg.len() >= MAX_CACHE_ENTRIES {
                neg.retain(|_, exp| *exp > now);
                if neg.len() >= MAX_CACHE_ENTRIES {
                    if let Some(k) = neg.keys().next().cloned() {
                        neg.remove(&k);
                    }
                }
            }
            neg.insert(hash, now + NEG_CACHE_TTL_MS);
            return Ok(None);
        };
        self.neg_cache.lock().remove(&hash);
        self.resolve_role(&mut entry, &subject).await;
        let remaining = entry.exp - now;
        let renewed = remaining > 0 && remaining < SESSION_TTL_MS / 2;
        if renewed {
            entry.exp = now + SESSION_TTL_MS;
        }
        if from_fallback {
            if self.backend.upsert(&hash, &to_row(&entry)).await.is_ok() {
                self.fallback.lock().remove(&hash);
            } else {
                self.fallback.lock().insert(hash.clone(), entry.clone());
            }
        } else if renewed {
            if let Err(e) = self.backend.upsert(&hash, &to_row(&entry)).await {
                tracing::warn!(error = %e, "panel session renewal degraded");
            }
        }
        self.maybe_prune(now).await;
        Ok(Some(VerifiedSession {
            session: entry,
            subject,
        }))
    }

    /// Read-only session verification for background/long-lived streams (e.g. SSE re-checks).
    /// Unlike [`Self::verify`], this NEVER performs sliding renewal, NEVER writes/prunes PG, and
    /// NEVER mutates `neg_cache` or `fallback`.
    pub async fn verify_readonly(&self, token: &str, now: i64) -> Option<SessionEntry> {
        self.verify_readonly_with_subject(token, now)
            .await
            .map(|v| v.session)
    }

    /// Read-only counterpart of [`Self::verify_with_subject`]: reuses the backend's single-query
    /// `read_with_subject` LEFT JOIN to return both [`SessionEntry`] and [`SessionUserLookup`]
    /// without sliding renewal, PG writes/prunes, or cache mutation.
    pub async fn verify_readonly_with_subject(
        &self,
        token: &str,
        now: i64,
    ) -> Option<VerifiedSession> {
        if !token.starts_with(PANEL_TOKEN_PREFIX) {
            return None;
        }
        if token.starts_with(STATELESS_PANEL_TOKEN_PREFIX) {
            // Stateless verification only reads the sharing secret and revocation cutoff.
            return self.verify_with_subject(token, now).await.ok().flatten();
        }
        let hash = panel_session_key(token);
        if self
            .neg_cache
            .lock()
            .get(&hash)
            .copied()
            .is_some_and(|exp| now < exp)
        {
            return None;
        }
        let (mut entry, mut subject) = match self.backend.read_with_subject(&hash).await {
            Ok(Some(sws)) => {
                if now > sws.session.exp_ms {
                    return None;
                }
                (Some(from_row(sws.session)), sws.subject)
            }
            Ok(None) => (None, SessionUserLookup::NotLoaded),
            Err(e) => {
                tracing::warn!(error = %e, "panel session pg read degraded (readonly)");
                (None, SessionUserLookup::NotLoaded)
            }
        };
        if entry.is_none() {
            entry = self
                .fallback
                .lock()
                .get(&hash)
                .cloned()
                .filter(|e| now <= e.exp);
            subject = SessionUserLookup::NotLoaded;
        }
        let mut entry = entry?;
        self.resolve_role(&mut entry, &subject).await;
        Some(VerifiedSession {
            session: entry,
            subject,
        })
    }

    async fn revoke_hash(&self, hash: &str, _known_user: Option<&str>) -> bool {
        match self.backend.delete(hash).await {
            Ok(user) => user.is_some(),
            Err(e) => {
                tracing::warn!(error = %e, "panel session pg delete degraded");
                false
            }
        }
    }

    /// `revokePanelSessionAsync(token)`.
    pub async fn revoke(&self, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        let hash = panel_session_key(token);
        let existing = self.fallback.lock().remove(&hash).is_some();
        self.neg_cache.lock().remove(&hash);
        let removed = self.revoke_hash(&hash, None).await;
        removed || existing
    }

    /// `revokeUserSessionsAsync(username, { exceptToken })` -> number revoked.
    pub async fn revoke_user(&self, username: &str, except_token: Option<&str>) -> usize {
        if username.is_empty() {
            return 0;
        }
        let except_hash = except_token
            .filter(|t| !t.is_empty())
            .map(panel_session_key);
        let mut revoked: Vec<String> = Vec::new();
        {
            let mut fb = self.fallback.lock();
            let doomed: Vec<String> = fb
                .iter()
                .filter(|(h, e)| e.user == username && Some(h.as_str()) != except_hash.as_deref())
                .map(|(h, _)| h.clone())
                .collect();
            for h in doomed {
                fb.remove(&h);
                revoked.push(h);
            }
        }
        match self
            .backend
            .delete_user(username, except_hash.as_deref())
            .await
        {
            Ok(hashes) => {
                for h in hashes {
                    if !revoked.contains(&h) {
                        revoked.push(h);
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "panel session pg revoke-user degraded"),
        }
        let mut neg = self.neg_cache.lock();
        for h in &revoked {
            neg.remove(h);
        }
        revoked.len()
    }

    /// Whether any truthy buyer id is present (helper for `sessionBuyerOwner`).
    pub fn buyer_id(entry: &SessionEntry) -> Option<&Value> {
        entry
            .buyer
            .as_ref()
            .and_then(|b| b.as_object())
            .and_then(|o| o.get("id"))
            .filter(|v| truthy(Some(v)))
    }
}

/// Convert a backend error into a log-only degradation (callers never surface PG errors as 401).
pub fn degraded(e: &StoreError) -> String {
    e.to_string()
}
