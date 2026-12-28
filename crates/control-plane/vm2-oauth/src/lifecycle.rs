//! Credential lifecycle tracking: data structures and the write interface.
//!
//! Ports the credential half of stats/credential-lifecycle-tracker.mjs: `deriveCredentialKey` (:139),
//! `eventTypeForTerminalStatus` (:108), and the state transitions `onCredentialLoaded` (:856),
//! `onCredentialRefresh` (:1133), `onCredentialEnded` (:1152), `recordEvent` (:807). Request accounting,
//! the panel overlays and the PG aggregation stay with the stats/store packages; rows and events go out
//! through [`LifecycleStore`] (implemented by vm2-store once it lands; same tables `credential_lifecycles`,
//! `credential_lifecycle_events`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use parking_lot_like::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::js;

/// Std mutex with a poison-free `lock()` (no extra dependency).
mod parking_lot_like {
    #[derive(Default)]
    pub struct Mutex<T>(std::sync::Mutex<T>);
    impl<T> Mutex<T> {
        pub fn new(v: T) -> Self {
            Self(std::sync::Mutex::new(v))
        }
        pub fn lock(&self) -> std::sync::MutexGuard<'_, T> {
            self.0.lock().unwrap_or_else(|p| p.into_inner())
        }
    }
}

pub const TERMINAL_STATUSES: [&str; 7] = [
    "swapped", "revoked", "banned", "unloaded", "disabled", "deleted", "migrated",
];

/// `end_reason` / `event_type` of a lifecycle that ended because the slot went to another tenant.
pub const OWNER_CHANGED: &str = "owner_changed";

fn clean(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn hash_secret16(secret: Option<&str>) -> Option<String> {
    let s = clean(secret)?;
    Some(hex::encode(Sha256::digest(s.as_bytes()))[..16].to_string())
}

/// `deriveCredentialKey` (Claude and Gemini; Codex/OpenAI is not part of vm2d).
pub fn derive_credential_key(
    provider: &str,
    account_uuid: Option<&str>,
    google_sub: Option<&str>,
    email: Option<&str>,
    secret_material: Option<&str>,
    auth_method: Option<&str>,
) -> Option<String> {
    let method = auth_method.unwrap_or("").trim().to_lowercase();
    let email = clean(email).map(|e| e.to_lowercase());
    let is_api_key = method == "apikey" || method == "api_key";
    match provider {
        "anthropic" | "claude" => {
            if let Some(uuid) = clean(account_uuid) {
                return Some(format!("claude:{uuid}"));
            }
            let digest = hash_secret16(secret_material);
            if is_api_key && let Some(d) = &digest {
                return Some(format!("claude:key:{d}"));
            }
            if let Some(e) = email {
                return Some(format!("claude:email:{e}"));
            }
            digest.map(|d| format!("claude:tok:{d}"))
        }
        "gemini" | "google" | "antigravity" => {
            let digest = hash_secret16(secret_material);
            if is_api_key {
                return digest
                    .map(|d| format!("gemini:key:{d}"))
                    .or(email.map(|e| format!("gemini:email:{e}")));
            }
            if let Some(sub) = clean(google_sub) {
                return Some(format!("gemini:sub:{sub}"));
            }
            if let Some(e) = email {
                return Some(format!("gemini:email:{e}"));
            }
            digest.map(|d| format!("gemini:tok:{d}"))
        }
        _ => None,
    }
}

/// `eventTypeForTerminalStatus`.
pub fn event_type_for_terminal_status(status: &str, reason: &str) -> &'static str {
    match status.to_lowercase().as_str() {
        "revoked" => "revoked",
        "banned" => "banned",
        "deleted" => "deleted",
        "disabled" => "disabled",
        "migrated" => "migrated",
        "swapped" => "swapped",
        "unloaded" if reason.to_lowercase() == "vm_reset" => "slot_reset",
        _ => "cleared",
    }
}

/// `credential_lifecycles` row (credential columns; request counters are owned by the stats writer).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LifecycleRow {
    pub lifecycle_id: String,
    pub credential_key: String,
    pub provider: String,
    pub auth_method: String,
    pub slot_id: String,
    pub slot_code: Option<String>,
    pub external_account_id: Option<String>,
    pub email: Option<String>,
    pub owner_user_id: Option<String>,
    pub load_source: Option<String>,
    pub end_detail: Option<String>,
    pub actor: Option<String>,
    pub status: String,
    pub loaded_at: String,
    pub ended_at: Option<String>,
    pub end_reason: Option<String>,
    pub active_since: Option<String>,
    pub active_ms: i64,
    pub last_state: String,
    pub refresh_count: i64,
    pub refresh_fail_count: i64,
    pub last_refreshed_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// `credential_lifecycle_events` row input (`recordEvent`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LifecycleEvent {
    pub slot_id: String,
    pub provider: String,
    pub slot_code: Option<Value>,
    pub email: Option<Value>,
    pub owner_user_id: Option<Value>,
    pub event_type: String,
    pub reason: Option<String>,
    pub detail: Option<String>,
    pub actor: String,
    pub meta: Value,
    pub idempotency_key: String,
}

/// `onCredentialEnded` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CredentialEnded {
    pub slot_id: String,
    pub provider: String,
    pub status: String,
    pub reason: String,
    pub end_detail: Option<String>,
    pub actor: String,
}

/// `onCredentialLoaded` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CredentialLoaded {
    pub slot_id: String,
    pub provider: String,
    pub credential_key: String,
    pub auth_method: String,
    pub external_account_id: Option<String>,
    pub email: Option<String>,
    pub owner_user_id: Option<String>,
    pub load_source: Option<String>,
    pub actor: Option<String>,
    pub slot_code: Option<String>,
    pub healthy: bool,
}

/// [`LifecycleTracker::owner_changed`] input: the slot moved from `prev` to `next` (`None` = the
/// platform pool). The caller compared the two; `provider` is only used while no row is known.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnerChanged {
    pub slot_id: String,
    pub provider: String,
    pub prev: Option<String>,
    pub next: Option<String>,
    pub actor: String,
}

/// One call into the tracker, as the OAuth code asks for it.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TrackerCall {
    CredentialLoaded(CredentialLoaded),
    CredentialRefresh {
        slot_id: String,
        provider: String,
        ok: bool,
    },
    CredentialEnded(CredentialEnded),
    RecordEvent(LifecycleEvent),
}

/// Where the tracker's writes go (vm2-store implements it over the existing tables).
#[async_trait::async_trait]
pub trait LifecycleStore: Send + Sync {
    async fn upsert_lifecycles(&self, rows: Vec<LifecycleRow>) -> Result<(), String>;
    async fn insert_events(&self, events: Vec<Value>) -> Result<(), String>;
    /// The active row of a slot, for a cold start without the in-memory index.
    async fn active_by_slot(&self, slot_id: &str) -> Result<Option<LifecycleRow>, String>;
}

/// The OAuth side's view of the tracker.
pub trait LifecycleSink: Send + Sync {
    fn call(&self, call: TrackerCall);
}

#[derive(Default)]
struct State {
    active: HashMap<String, LifecycleRow>,
    dirty: Vec<LifecycleRow>,
    events: Vec<Value>,
    idem: HashSet<String>,
    /// Lifecycle ids that ended in this process: the end may still be on its way to the store,
    /// so a load must not take that row back. Another row of the same slot stays readable.
    ended: HashSet<String>,
}

/// A batch on its way to the store. Whatever was not handed over when the flush fails or is
/// cancelled goes back in front of the buffer, so the next flush writes it.
struct Unsent<'a> {
    state: &'a Mutex<State>,
    rows: Vec<LifecycleRow>,
    events: Vec<Value>,
}

impl Drop for Unsent<'_> {
    fn drop(&mut self) {
        if self.rows.is_empty() && self.events.is_empty() {
            return;
        }
        let mut st = self.state.lock();
        st.dirty.splice(0..0, self.rows.drain(..));
        st.events.splice(0..0, self.events.drain(..));
    }
}

/// The stored active row of the slot a credential is loaded into.
pub type ColdLookup = Arc<dyn Fn(&CredentialLoaded) -> Option<LifecycleRow> + Send + Sync>;

/// In-memory active index + write-behind buffers (flushed by the owner's periodic task).
pub struct LifecycleTracker {
    state: Mutex<State>,
    now_iso: Arc<dyn Fn() -> String + Send + Sync>,
    cold: Option<ColdLookup>,
    /// One hand-over to the store at a time: two of them could deliver a row's end before its
    /// older, still active version.
    flushing: tokio::sync::Mutex<()>,
}

impl Default for LifecycleTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl LifecycleTracker {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
            now_iso: Arc::new(|| js::iso_from_ms(js::now_ms())),
            cold: None,
            flushing: Default::default(),
        }
    }

    /// Rows this process never saw (written before a restart, or auto-opened by the gateway) are
    /// read through `cold` before a load decides between continuing and swapping.
    pub fn with_cold_lookup(mut self, cold: ColdLookup) -> Self {
        self.cold = Some(cold);
        self
    }

    pub fn with_clock(clock: Arc<dyn Fn() -> String + Send + Sync>) -> Self {
        Self {
            state: Mutex::new(State::default()),
            now_iso: clock,
            cold: None,
            flushing: Default::default(),
        }
    }

    pub fn active(&self, slot_id: &str) -> Option<LifecycleRow> {
        self.state.lock().active.get(slot_id).cloned()
    }

    fn push_event(
        st: &mut State,
        ev: &LifecycleEvent,
        lifecycle_id: Option<&str>,
        credential_key: Option<&str>,
        at: &str,
    ) {
        if !ev.idempotency_key.is_empty() && !st.idem.insert(ev.idempotency_key.clone()) {
            return;
        }
        st.events.push(json!({
            "event_id": uuid::Uuid::new_v4().to_string(),
            "idempotency_key": if ev.idempotency_key.is_empty() { Value::Null } else { json!(ev.idempotency_key) },
            "lifecycle_id": lifecycle_id,
            "credential_key": credential_key,
            "provider": ev.provider,
            "slot_id": ev.slot_id,
            "slot_code": ev.slot_code,
            "email": ev.email,
            "owner_user_id": ev.owner_user_id,
            "event_type": ev.event_type,
            "reason": ev.reason,
            "detail": ev.detail,
            "actor": ev.actor,
            "meta": ev.meta,
            "created_at": at,
        }));
    }

    fn settle(row: &mut LifecycleRow, at: &str) {
        if let (Some(since), Some(end)) = (
            row.active_since.as_deref().and_then(js::date_parse),
            js::date_parse(at),
        ) && end > since
        {
            row.active_ms += end - since;
        }
        row.active_since = None;
    }

    /// Hands the buffered rows and events to the store. Cancel safe: see [`Unsent`].
    pub async fn flush(&self, store: &dyn LifecycleStore) -> Result<(), String> {
        let _flushing = self.flushing.lock().await;
        let mut unsent = {
            let mut st = self.state.lock();
            Unsent {
                state: &self.state,
                rows: std::mem::take(&mut st.dirty),
                events: std::mem::take(&mut st.events),
            }
        };
        if !unsent.rows.is_empty() {
            store.upsert_lifecycles(unsent.rows.clone()).await?;
            unsent.rows.clear();
        }
        if !unsent.events.is_empty() {
            store.insert_events(unsent.events.clone()).await?;
            unsent.events.clear();
        }
        Ok(())
    }

    /// The account part of a lifecycle key. The gateway auto-opens rows under the usage account id
    /// (bare for Claude, `gemini:sub:` / `gemini:email:` for Gemini), a load reports
    /// `claude:<uuid>` and the bare Gemini id.
    fn bare_credential_key(key: &str) -> &str {
        ["claude:", "gemini:sub:", "gemini:email:"]
            .iter()
            .find_map(|p| key.strip_prefix(p))
            .unwrap_or(key)
    }

    /// Same account: the lifecycle continues. A Business organization's members share one Codex
    /// `chatgpt_account_id`, so two different known emails are two accounts.
    fn same_account(row: &LifecycleRow, c: &CredentialLoaded) -> bool {
        let other_member = c.provider == "openai"
            && matches!((&row.email, &c.email), (Some(a), Some(b)) if !a.eq_ignore_ascii_case(b));
        let same_key = row.credential_key == c.credential_key
            || (row.provider == c.provider
                && Self::bare_credential_key(&row.credential_key)
                    .eq_ignore_ascii_case(Self::bare_credential_key(&c.credential_key)));
        same_key && !other_member
    }

    /// The state with the slot's stored active row taken in, when this process never saw it.
    fn state_with_stored(&self, c: &CredentialLoaded) -> std::sync::MutexGuard<'_, State> {
        let unseen = !self.state.lock().active.contains_key(&c.slot_id);
        let stored = self
            .cold
            .as_ref()
            .filter(|_| unseen)
            .and_then(|cold| cold(c));
        let mut st = self.state.lock();
        // The read ran without the lock: another load may have filled the slot meanwhile, and the
        // row itself may have ended here with the end not stored yet.
        if let Some(row) = stored
            && !st.active.contains_key(&c.slot_id)
            && !st.ended.contains(&row.lifecycle_id)
        {
            st.active.insert(c.slot_id.clone(), row);
        }
        st
    }

    /// The slot went to another tenant with its account unchanged: the current lifecycle ends
    /// under `prev`, a new one starts from zero under `next`. Returns the ended row's id.
    fn hand_over(st: &mut State, c: &OwnerChanged, at: &str) -> Option<String> {
        let ended = st.active.remove(&c.slot_id).map(|mut prev| {
            let healthy = prev.active_since.is_some();
            Self::settle(&mut prev, at);
            prev.owner_user_id = prev.owner_user_id.or_else(|| c.prev.clone());
            let next = LifecycleRow {
                lifecycle_id: uuid::Uuid::new_v4().to_string(),
                owner_user_id: c.next.clone(),
                load_source: Some(OWNER_CHANGED.into()),
                end_detail: None,
                actor: Some(c.actor.clone()),
                loaded_at: at.to_owned(),
                active_since: healthy.then(|| at.to_owned()),
                active_ms: 0,
                refresh_count: 0,
                refresh_fail_count: 0,
                created_at: at.to_owned(),
                updated_at: at.to_owned(),
                ..prev.clone()
            };
            prev.status = "swapped".into();
            prev.last_state = "swapped".into();
            prev.ended_at = Some(at.to_owned());
            prev.end_reason = Some(OWNER_CHANGED.into());
            prev.actor = Some(c.actor.clone());
            prev.updated_at = at.to_owned();
            st.ended.insert(prev.lifecycle_id.clone());
            st.dirty.push(prev.clone());
            st.dirty.push(next.clone());
            st.active.insert(c.slot_id.clone(), next);
            prev
        });
        // Written without a row too: the account may have older, already ended spend that the new
        // tenant must not be shown. It belongs to the previous tenant and names nobody else.
        let ev = LifecycleEvent {
            slot_id: c.slot_id.clone(),
            provider: ended
                .as_ref()
                .map_or_else(|| c.provider.clone(), |r| r.provider.clone()),
            slot_code: ended
                .as_ref()
                .and_then(|r| r.slot_code.clone())
                .map(Value::String),
            email: ended
                .as_ref()
                .and_then(|r| r.email.clone())
                .map(Value::String),
            owner_user_id: c.prev.clone().map(Value::String),
            event_type: OWNER_CHANGED.into(),
            reason: Some(OWNER_CHANGED.into()),
            detail: None,
            actor: c.actor.clone(),
            meta: Value::Null,
            idempotency_key: String::new(),
        };
        Self::push_event(
            st,
            &ev,
            ended.as_ref().map(|r| r.lifecycle_id.as_str()),
            ended.as_ref().map(|r| r.credential_key.as_str()),
            at,
        );
        ended.map(|r| r.lifecycle_id)
    }

    /// See [`OwnerChanged`]. Returns when it happened and the lifecycle it ended, if there was one.
    pub fn owner_changed(&self, c: &OwnerChanged) -> (String, Option<String>) {
        let mut st = self.state_with_stored(&CredentialLoaded {
            slot_id: c.slot_id.clone(),
            provider: c.provider.clone(),
            credential_key: String::new(),
            auth_method: String::new(),
            external_account_id: None,
            email: None,
            owner_user_id: None,
            load_source: None,
            actor: None,
            slot_code: None,
            healthy: false,
        });
        let at = (self.now_iso)();
        let ended = Self::hand_over(&mut st, c, &at);
        (at, ended)
    }

    fn loaded(&self, c: CredentialLoaded) {
        let mut st = self.state_with_stored(&c);
        let at = (self.now_iso)();
        // The slot changed tenants without this tracker hearing of it. A row that never had an
        // owner is only filled in below, and a load that names none says nothing about it.
        let missed = st
            .active
            .get(&c.slot_id)
            .filter(|row| Self::same_account(row, &c))
            .and_then(|row| row.owner_user_id.clone())
            .filter(|prev| c.owner_user_id.as_ref().is_some_and(|next| next != prev));
        if let Some(prev) = missed {
            let change = OwnerChanged {
                slot_id: c.slot_id.clone(),
                provider: c.provider.clone(),
                prev: Some(prev),
                next: c.owner_user_id.clone(),
                actor: c.actor.clone().unwrap_or_else(|| "system".into()),
            };
            Self::hand_over(&mut st, &change, &at);
        }
        if let Some(existing) = st.active.get_mut(&c.slot_id)
            && Self::same_account(existing, &c)
        {
            existing.credential_key = c.credential_key.clone();
            let mut changed = false;
            let mut set = |field: &mut Option<String>, v: &Option<String>| {
                if let Some(v) = v
                    && field.as_ref() != Some(v)
                {
                    *field = Some(v.clone());
                    changed = true;
                }
            };
            set(&mut existing.slot_code, &c.slot_code);
            set(&mut existing.email, &c.email);
            set(&mut existing.external_account_id, &c.external_account_id);
            set(&mut existing.owner_user_id, &c.owner_user_id);
            set(&mut existing.load_source, &c.load_source);
            set(&mut existing.actor, &c.actor);
            if existing.auth_method != c.auth_method {
                existing.auth_method = c.auth_method.clone();
                changed = true;
            }
            if c.healthy && existing.active_since.is_none() {
                existing.active_since = Some(at.clone());
                changed = true;
            }
            if changed {
                existing.updated_at = at.clone();
                let row = existing.clone();
                st.dirty.push(row);
            }
            return;
        }
        let swapped = st.active.remove(&c.slot_id).map(|mut prev| {
            Self::settle(&mut prev, &at);
            prev.status = "swapped".into();
            prev.ended_at = Some(at.clone());
            prev.end_reason = Some("account_swapped".into());
            prev.last_state = "swapped".into();
            if c.actor.is_some() {
                prev.actor = c.actor.clone();
            }
            prev.updated_at = at.clone();
            prev
        });
        let row = LifecycleRow {
            lifecycle_id: uuid::Uuid::new_v4().to_string(),
            credential_key: c.credential_key.clone(),
            provider: c.provider.clone(),
            auth_method: c.auth_method.clone(),
            slot_id: c.slot_id.clone(),
            slot_code: c.slot_code.clone(),
            external_account_id: c.external_account_id.clone(),
            email: c.email.clone(),
            owner_user_id: c
                .owner_user_id
                .clone()
                .or_else(|| swapped.as_ref().and_then(|s| s.owner_user_id.clone())),
            load_source: c.load_source.clone(),
            end_detail: None,
            actor: c.actor.clone(),
            status: "active".into(),
            loaded_at: at.clone(),
            ended_at: None,
            end_reason: None,
            active_since: c.healthy.then(|| at.clone()),
            active_ms: 0,
            last_state: "ok".into(),
            refresh_count: 0,
            refresh_fail_count: 0,
            last_refreshed_at: None,
            created_at: at.clone(),
            updated_at: at.clone(),
        };
        let actor = c.actor.clone().unwrap_or_else(|| "system".into());
        if let Some(prev) = &swapped {
            st.ended.insert(prev.lifecycle_id.clone());
            st.dirty.push(prev.clone());
            let ev = LifecycleEvent {
                slot_id: c.slot_id.clone(),
                provider: c.provider.clone(),
                slot_code: prev
                    .slot_code
                    .clone()
                    .or(c.slot_code.clone())
                    .map(Value::String),
                email: prev.email.clone().map(Value::String),
                owner_user_id: prev.owner_user_id.clone().map(Value::String),
                event_type: "swapped".into(),
                reason: Some("account_swapped".into()),
                detail: None,
                actor: actor.clone(),
                meta: json!({ "next_lifecycle_id": row.lifecycle_id, "next_credential_key": row.credential_key }),
                idempotency_key: format!("{}:ended:swapped", prev.lifecycle_id),
            };
            Self::push_event(
                &mut st,
                &ev,
                Some(&prev.lifecycle_id),
                Some(&prev.credential_key),
                &at,
            );
        }
        let mut meta = serde_json::Map::new();
        if let Some(s) = &c.load_source {
            meta.insert("load_source".into(), json!(s));
        }
        if let Some(prev) = &swapped {
            meta.insert("prev_lifecycle_id".into(), json!(prev.lifecycle_id));
            meta.insert("prev_credential_key".into(), json!(prev.credential_key));
        }
        let ev = LifecycleEvent {
            slot_id: c.slot_id.clone(),
            provider: c.provider.clone(),
            slot_code: c.slot_code.clone().map(Value::String),
            email: c.email.clone().map(Value::String),
            owner_user_id: row.owner_user_id.clone().map(Value::String),
            event_type: "imported".into(),
            reason: Some(c.load_source.clone().unwrap_or_else(|| "imported".into())),
            detail: None,
            actor,
            meta: if meta.is_empty() {
                Value::Null
            } else {
                Value::Object(meta)
            },
            idempotency_key: format!("{}:imported", row.lifecycle_id),
        };
        Self::push_event(
            &mut st,
            &ev,
            Some(&row.lifecycle_id),
            Some(&row.credential_key),
            &at,
        );
        st.dirty.push(row.clone());
        st.active.insert(c.slot_id, row);
    }

    fn refreshed(&self, slot_id: &str, ok: bool) {
        let at = (self.now_iso)();
        let mut st = self.state.lock();
        let Some(row) = st.active.get_mut(slot_id) else {
            return;
        };
        if ok {
            row.refresh_count += 1;
            row.last_refreshed_at = Some(at.clone());
        } else {
            row.refresh_fail_count += 1;
        }
        row.updated_at = at;
        let row = row.clone();
        st.dirty.push(row);
    }

    fn ended(&self, e: CredentialEnded) {
        let at = (self.now_iso)();
        let mut st = self.state.lock();
        let Some(mut row) = st.active.remove(&e.slot_id) else {
            return;
        };
        st.ended.insert(row.lifecycle_id.clone());
        let status = if TERMINAL_STATUSES.contains(&e.status.to_lowercase().as_str()) {
            e.status.to_lowercase()
        } else {
            "unloaded".into()
        };
        let reason = clean(Some(&e.reason)).unwrap_or_else(|| status.clone());
        Self::settle(&mut row, &at);
        row.status = status.clone();
        row.ended_at = Some(at.clone());
        row.end_reason = Some(reason.clone());
        if let Some(d) = &e.end_detail {
            row.end_detail = Some(js::slice_utf16(d, 300));
        }
        if !e.actor.is_empty() {
            row.actor = Some(e.actor.clone());
        }
        row.last_state = status.clone();
        row.updated_at = at.clone();
        let event_type = event_type_for_terminal_status(&status, &reason);
        let ev = LifecycleEvent {
            slot_id: e.slot_id.clone(),
            provider: row.provider.clone(),
            slot_code: row.slot_code.clone().map(Value::String),
            email: row.email.clone().map(Value::String),
            owner_user_id: row.owner_user_id.clone().map(Value::String),
            event_type: event_type.into(),
            reason: Some(reason),
            detail: row.end_detail.clone(),
            actor: row.actor.clone().unwrap_or_else(|| "system".into()),
            meta: Value::Null,
            idempotency_key: format!("{}:ended:{event_type}", row.lifecycle_id),
        };
        Self::push_event(
            &mut st,
            &ev,
            Some(&row.lifecycle_id),
            Some(&row.credential_key),
            &at,
        );
        st.dirty.push(row);
    }

    fn record(&self, ev: LifecycleEvent) {
        let at = (self.now_iso)();
        let mut st = self.state.lock();
        let (lid, key) = match st.active.get(&ev.slot_id) {
            Some(r) => (Some(r.lifecycle_id.clone()), Some(r.credential_key.clone())),
            None => (None, None),
        };
        Self::push_event(&mut st, &ev, lid.as_deref(), key.as_deref(), &at);
    }
}

impl LifecycleSink for LifecycleTracker {
    fn call(&self, call: TrackerCall) {
        match call {
            TrackerCall::CredentialLoaded(c) => self.loaded(c),
            TrackerCall::CredentialRefresh { slot_id, ok, .. } => self.refreshed(&slot_id, ok),
            TrackerCall::CredentialEnded(e) => self.ended(e),
            TrackerCall::RecordEvent(ev) => self.record(ev),
        }
    }
}

/// Sink that drops every call (tests, or before the tracker is wired).
pub struct NoLifecycle;

impl LifecycleSink for NoLifecycle {
    fn call(&self, _call: TrackerCall) {}
}

/// Sink that records calls (tests).
#[derive(Default)]
pub struct RecordingSink(pub Mutex<Vec<TrackerCall>>);

impl LifecycleSink for RecordingSink {
    fn call(&self, call: TrackerCall) {
        self.0.lock().push(call);
    }
}
