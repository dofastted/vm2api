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
}

/// In-memory active index + write-behind buffers (flushed by the owner's periodic task).
pub struct LifecycleTracker {
    state: Mutex<State>,
    now_iso: Arc<dyn Fn() -> String + Send + Sync>,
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
        }
    }

    pub fn with_clock(clock: Arc<dyn Fn() -> String + Send + Sync>) -> Self {
        Self {
            state: Mutex::new(State::default()),
            now_iso: clock,
        }
    }

    /// Seed the index from the store (startup).
    pub fn hydrate(&self, rows: Vec<LifecycleRow>) {
        let mut st = self.state.lock();
        for r in rows {
            st.active.insert(r.slot_id.clone(), r);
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

    /// Takes the buffered rows and events for the store.
    pub fn drain(&self) -> (Vec<LifecycleRow>, Vec<Value>) {
        let mut st = self.state.lock();
        (
            std::mem::take(&mut st.dirty),
            std::mem::take(&mut st.events),
        )
    }

    pub async fn flush(&self, store: &dyn LifecycleStore) -> Result<(), String> {
        let (rows, events) = self.drain();
        if !rows.is_empty() {
            if let Err(err) = store.upsert_lifecycles(rows.clone()).await {
                let mut st = self.state.lock();
                let newer = std::mem::take(&mut st.dirty);
                st.dirty = rows;
                st.dirty.extend(newer);
                let newer = std::mem::take(&mut st.events);
                st.events = events;
                st.events.extend(newer);
                return Err(err);
            }
        }
        if !events.is_empty() {
            if let Err(err) = store.insert_events(events.clone()).await {
                let mut st = self.state.lock();
                let newer = std::mem::take(&mut st.events);
                st.events = events;
                st.events.extend(newer);
                return Err(err);
            }
        }
        Ok(())
    }

    fn loaded(&self, c: CredentialLoaded) {
        let at = (self.now_iso)();
        let mut st = self.state.lock();
        if let Some(existing) = st.active.get_mut(&c.slot_id)
            && existing.credential_key == c.credential_key
            && existing.provider == c.provider
            && existing.owner_user_id == c.owner_user_id
        {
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
            owner_user_id: c.owner_user_id.clone(),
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

#[cfg(test)]
mod accounting_tests {
    use super::*;

    fn loaded(owner: Option<&str>) -> CredentialLoaded {
        CredentialLoaded {
            slot_id: "slot".into(),
            provider: "openai".into(),
            credential_key: "openai:a".into(),
            auth_method: "oauth".into(),
            external_account_id: None,
            email: None,
            owner_user_id: owner.map(str::to_owned),
            load_source: Some("json".into()),
            actor: None,
            slot_code: None,
            healthy: true,
        }
    }

    #[test]
    fn hydrated_reimport_keeps_generation_but_owner_change_does_not() {
        let first = LifecycleTracker::new();
        first.call(TrackerCall::CredentialLoaded(loaded(Some("tenant"))));
        let original = first.active("slot").unwrap();
        let restarted = LifecycleTracker::new();
        restarted.hydrate(vec![original.clone()]);
        restarted.call(TrackerCall::CredentialLoaded(loaded(Some("tenant"))));
        assert_eq!(
            restarted.active("slot").unwrap().lifecycle_id,
            original.lifecycle_id
        );
        restarted.call(TrackerCall::CredentialLoaded(loaded(None)));
        let next = restarted.active("slot").unwrap();
        assert_ne!(next.lifecycle_id, original.lifecycle_id);
        assert_eq!(
            next.owner_user_id, None,
            "unassigned credentials must not inherit a previous tenant"
        );
    }

    struct FailingStore;
    #[async_trait::async_trait]
    impl LifecycleStore for FailingStore {
        async fn upsert_lifecycles(&self, _: Vec<LifecycleRow>) -> Result<(), String> {
            Err("offline".into())
        }
        async fn insert_events(&self, _: Vec<Value>) -> Result<(), String> {
            panic!("must preserve events until structural write succeeds")
        }
        async fn active_by_slot(&self, _: &str) -> Result<Option<LifecycleRow>, String> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn failed_flush_retains_structural_rows_and_events_for_retry() {
        let tracker = LifecycleTracker::new();
        tracker.call(TrackerCall::CredentialLoaded(loaded(None)));
        assert!(tracker.flush(&FailingStore).await.is_err());
        let (rows, events) = tracker.drain();
        assert_eq!(rows.len(), 1);
        assert_eq!(events.len(), 1);
        assert_eq!(
            rows[0].lifecycle_id,
            tracker.active("slot").unwrap().lifecycle_id
        );
    }
}
