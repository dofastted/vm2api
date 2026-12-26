//! A slot that goes to another tenant with its account unchanged starts billing from zero: the
//! current credential lifecycle ends under the previous tenant, a new one opens for the next.

use super::slots::{FlusherLifecycleStore, flush_lifecycles};
use gateway_store::{ClosedLifecycle, GatewayObservabilityStore};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use vm2_oauth::lifecycle::{LifecycleTracker, OwnerChanged};
use vm2_panel::handlers::slots::summary::normalize_owner;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::to_serde;

pub struct OwnerChanges {
    pub store: vm2_store::Store,
    pub tracker: Arc<LifecycleTracker>,
    pub flusher: FlusherLifecycleStore,
    pub costs: Arc<GatewayObservabilityStore>,
}

fn blank_to_none(owner: Option<&str>) -> Option<String> {
    owner
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// A lifecycle that names an owner other than the slot's. One that names none may be anybody's
/// (rows of slots that never changed tenants exist without an owner).
pub fn owned_by_another(row_owner: Option<&str>, slot_owner: Option<&str>) -> bool {
    let row = blank_to_none(row_owner);
    row.is_some() && row != blank_to_none(slot_owner)
}

/// A Codex row the gateway auto-opened, named after the account `vm` (its record) holds: see
/// `name_auto_opened_codex`.
pub async fn name_auto_opened(store: &vm2_store::Store, vm: &Value) {
    let text = |path: &str| {
        let v = vm.pointer(path).and_then(Value::as_str).map(str::trim);
        v.filter(|s| !s.is_empty())
    };
    let (slot, email) = (text("/id").unwrap_or_default(), text("/codex/email"));
    if let Some(account) = text("/codex/chatgpt_account_id").or(email) {
        let key = gateway_store::canonical_openai_usage_account_id(slot, account);
        if let Err(error) = store
            .credential_lifecycles()
            .name_auto_opened_codex(slot, &key, email)
            .await
        {
            tracing::warn!(%error, slot, "[lifecycle] auto-opened row not named");
        }
    }
}

impl OwnerChanges {
    /// The listener of [`vm2_slot::vm_file::VmStore::on_owner_change`].
    pub fn vm_changed(&self, before: &JsObject, after: &JsObject) {
        let (prev, vm) = (
            to_serde(&JsValue::Object(before.clone())),
            to_serde(&JsValue::Object(after.clone())),
        );
        self.vm_moved(
            &vm,
            normalize_owner(prev.get("owner_user_id")),
            normalize_owner(vm.get("owner_user_id")),
            "admin",
        );
    }

    fn vm_moved(&self, vm: &Value, prev: Option<String>, next: Option<String>, actor: &str) {
        let Some(slot_id) = vm.get("id").and_then(Value::as_str) else {
            return;
        };
        let codex = vm2_schedcfg::codex::is_codex_vm(vm);
        if codex {
            // The next lifecycle copies the name, so that a later import still recognizes it.
            super::hot::block(name_auto_opened(&self.store, vm));
        }
        self.apply(&OwnerChanged {
            slot_id: slot_id.to_owned(),
            provider: if codex { "openai" } else { "anthropic" }.into(),
            prev,
            next,
            actor: actor.into(),
        });
    }

    /// End the slot's lifecycle and open the next tenant's. Written before this returns; if the
    /// database refuses, the periodic lifecycle flush writes it later.
    pub fn apply(&self, change: &OwnerChanged) {
        let _paused = super::hot::block(self.costs.pause_flush());
        let (at, ended) = self.tracker.owner_changed(change);
        self.costs.close_lifecycle(ClosedLifecycle {
            slot_id: change.slot_id.clone(),
            lifecycle_id: ended.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            at_ms: vm2_oauth::js::date_parse(&at).unwrap_or_default().max(0) as u64,
            prev_owner: change.prev.clone(),
            next_owner: change.next.clone(),
        });
        if let Some(Err(error)) = super::hot::block(flush_lifecycles(&self.tracker, &self.flusher))
        {
            tracing::warn!(%error, slot = %change.slot_id, "[lifecycle] owner change not written yet");
        }
    }

    /// Leader start: slots whose current lifecycle still names another owner changed tenants
    /// without ending it (before this was tracked, or the process died in between).
    pub async fn reconcile(&self, records: &[JsObject]) {
        let owners = self.store.gemini_owners().owner_map().await;
        let active = self.store.credential_lifecycles().list_active(None).await;
        let (Ok(owners), Ok(active)) = (owners, active) else {
            tracing::warn!("[lifecycle] owner check skipped: database unavailable");
            return;
        };
        let vms: HashMap<String, Value> = records
            .iter()
            .map(|vm| to_serde(&JsValue::Object(vm.clone())))
            .filter_map(|vm| Some((vm.get("id")?.as_str()?.to_owned(), vm)))
            .collect();
        let mut seen = HashSet::new();
        for row in active {
            if !seen.insert(row.slot_id.clone()) {
                continue;
            }
            if row.provider == "gemini" {
                let env = row.slot_id.strip_prefix("gemini:").unwrap_or(&row.slot_id);
                let next = blank_to_none(owners.get(env).map(String::as_str));
                if owned_by_another(row.owner_user_id.as_deref(), next.as_deref()) {
                    self.apply(&OwnerChanged {
                        slot_id: row.slot_id,
                        provider: row.provider,
                        prev: row.owner_user_id,
                        next,
                        actor: "system".into(),
                    });
                }
            } else if let Some(vm) = vms.get(&row.slot_id) {
                let next = normalize_owner(vm.get("owner_user_id"));
                if owned_by_another(row.owner_user_id.as_deref(), next.as_deref()) {
                    self.vm_moved(vm, row.owner_user_id, next, "system");
                }
            }
        }
    }
}
