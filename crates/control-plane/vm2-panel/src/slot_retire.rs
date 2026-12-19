//! Six-step idempotent slot retirement pipeline (`lock -> drain -> archive -> destroy_and_release
//! -> proxy -> records`), including:
//! - Per-slot serialization lock across explicit calls and leader `sweep_in_flight`
//! - Persisted `opts` (`force`, `skip_drain`, `drain_timeout_sec`) reused on retry/sweep
//! - Package export archival (`archive_slot_from_package`) requiring verified credentials when expected
//! - Fail-closed teardown (`teardown_slot`) and file removal (`remove_slot_files`) before any 7-table
//!   PG record deletion (`delete_vm_db`)
//! - `2.0.214-retire-recheck` egress release verification (`only_if_lost: true`) before erasing records.

use crate::slot_archive::{
    archive_slot_from_package, is_retiring, lifecycle_view, slot_disk_credential_presence,
    slot_expects_credential, update_slot_archive_record,
};
use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::SlotLifecycle;
use vm2_slot::schedule_state::{apply_schedule_off, apply_unschedulable};
use vm2_slot::vm_file::Patch;

pub const DEFAULT_DRAIN_TIMEOUT_SEC: u64 = 15;

/// Runtime hooks implemented by `kin-gateway` (`cp_wire`) for retiring a slot.
#[async_trait]
pub trait SlotRetireRuntime: Send + Sync {
    fn project_root(&self) -> PathBuf;
    fn data_dir(&self) -> PathBuf;
    /// Active slot pointer read via the canonical `active_vm` field in `vms/active.json`.
    fn active_vm_id(&self) -> Option<String>;
    fn proxy_row(&self, proxy_id: &str) -> Option<Value>;
    /// Check / wait for in-flight requests on `vm_id` to drain (`timeout_ms == 0` is a single check).
    async fn wait_drain(&self, vm_id: &str, timeout_ms: u64) -> (bool, u64);
    /// Export the portable slot package (`vm2_slot::package::export_vm_package`) before archiving.
    async fn export_package(&self, vm_id: &str) -> Result<Value, String>;
    /// Teardown the slot's runtime (local docker/kvm/codex/crag or remote node; `force` is only
    /// valid for unreachable remote nodes). Must return `Err` if teardown did not succeed.
    async fn teardown_slot(&self, vm_id: &str, vm: &Value, force: bool) -> Result<Value, String>;
    /// Release the slot's exit binding and reserve `retired_for` for the retired account,
    /// persisting to PG *before* committing in-memory mutations and stopping the proxy egress
    /// when no other slot remains bound.
    ///
    /// When `only_if_lost` is true (`2.0.214-retire-recheck`), verifies BOTH that `vm_id` is not
    /// bound to any proxy AND that `retired_for` still retains this slot's reservation (when the
    /// slot has an account on a non-local proxy). If either was lost (e.g. across a blue/green
    /// colour switch), repairs both idempotently, persists to PG, and stops egress if empty.
    async fn release_proxy(
        &self,
        vm_id: &str,
        vm: &Value,
        only_if_lost: bool,
    ) -> Result<Value, String>;
    /// Atomically move/remove `vms/<id>.json` and `vms/<id>/` from the active slot directory
    /// (e.g. into the recycle bin). Must fail if files cannot be removed so PG rows are never
    /// deleted while the slot record file still exists.
    async fn remove_slot_files(&self, vm_id: &str, actor: &str) -> Result<Value, String>;
    /// Atomically remove the slot across all PG tables (7-table CTE).
    async fn delete_vm_db(&self, vm_id: &str) -> Result<(), String>;
    /// Remove supplier tags, test schedules, active pointer (if pointing to `vm_id`), quota/runtime
    /// state and refresh scheduler caches.
    async fn cleanup_after_retire(&self, vm_id: &str, vm_snapshot: &Value);
    /// Persist lifecycle audit event (PG `credential_lifecycle_events` + structured log).
    async fn record_event(&self, event: Value);
}

#[derive(Clone, Debug)]
pub struct RetireOptions {
    pub actor: String,
    pub source: String,
    pub force: bool,
    pub skip_drain: bool,
    pub drain_timeout_sec: u64,
}

impl Default for RetireOptions {
    fn default() -> Self {
        Self {
            actor: "operator".into(),
            source: "api".into(),
            force: false,
            skip_drain: false,
            drain_timeout_sec: DEFAULT_DRAIN_TIMEOUT_SEC,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RetireOutcome {
    pub ok: bool,
    pub finished: bool,
    pub archived: bool,
    pub status: u16,
    pub code: Option<String>,
    pub error: Option<String>,
    pub retire: Option<Value>,
}

impl RetireOutcome {
    pub fn err(status: u16, code: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            ok: false,
            finished: false,
            archived: false,
            status,
            code: Some(code.into()),
            error: Some(error.into()),
            retire: None,
        }
    }
}

fn is_remote_slot(vm: &Value) -> bool {
    vm.get("node_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
}

fn slot_provider(vm: &Value) -> &'static str {
    if vm.get("platform").and_then(Value::as_str) == Some("openai")
        || vm.get("codex_kernel").and_then(Value::as_bool) == Some(true)
    {
        "openai"
    } else {
        "anthropic"
    }
}

fn slot_email(vm: &Value) -> Option<String> {
    vm.pointer("/claude/email")
        .or_else(|| vm.pointer("/codex/email"))
        .or_else(|| vm.get("email"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
}

fn slot_account_uuid(vm: &Value) -> Option<String> {
    vm.pointer("/claude/account_uuid")
        .or_else(|| vm.pointer("/codex/account_id"))
        .or_else(|| vm.get("account_uuid"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn retire_token_of(vm: &Value, fallback_ms: i64) -> String {
    vm.pointer("/lifecycle/retire/run_id")
        .or_else(|| vm.pointer("/lifecycle/retire/started_at"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("retire-{fallback_ms}"))
}

fn build_retired_event(
    id: &str,
    vm: &Value,
    actor: &str,
    source: &str,
    retire_token: &str,
) -> Value {
    let mut ev = json!({
        "slotId": id,
        "eventType": "slot_retired",
        "provider": slot_provider(vm),
        "actor": actor,
        "reason": source,
        "idempotencyKey": format!("lifecycle:{id}:archived:{retire_token}"),
        "meta": {
            "run_id": retire_token,
        },
    });
    if let Some(obj) = ev.as_object_mut() {
        if let Some(em) = slot_email(vm) {
            obj.insert("email".into(), json!(em));
        }
        if let Some(sc) = vm
            .get("slot_code")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            obj.insert("slot_code".into(), json!(sc));
        }
        if let Some(uuid) = slot_account_uuid(vm) {
            obj.insert("account_uuid".into(), json!(uuid));
        }
    }
    ev
}

/// Check whether a retire step is complete in EITHER Rust (`lifecycle.retire.steps.<name>.ok`)
/// OR mounted Node (`lifecycle.retire.done[]` array, including `"destroy"` <-> `"destroy_and_release"`).
fn step_is_done(vm: &Value, name: &str) -> bool {
    let single = [name];
    let aliases: &[&str] = match name {
        "destroy_and_release" | "destroy" => &["destroy_and_release", "destroy"],
        _ => &single,
    };
    for &alias in aliases {
        if vm
            .pointer(&format!("/lifecycle/retire/steps/{alias}/ok"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return true;
        }
    }
    if let Some(done_arr) = vm
        .pointer("/lifecycle/retire/done")
        .and_then(Value::as_array)
    {
        for item in done_arr {
            if let Some(s) = item.as_str()
                && aliases.contains(&s)
            {
                return true;
            }
        }
    }
    false
}

/// Detect an active Node/external retire lease (`lease_until` / `lease_expires_at` / `lease.until`)
/// so Rust never replays or cancels an in-flight leased Node retirement.
fn active_external_lease(vm: &Value, now_ms: i64) -> Option<(String, i64)> {
    let r = vm.pointer("/lifecycle/retire")?;
    let until_val = r
        .get("lease_until")
        .or_else(|| r.get("lease_expires_at"))
        .or_else(|| r.pointer("/lease/until"))
        .or_else(|| r.pointer("/lease/expires_at"))?;
    let until_ms = until_val
        .as_i64()
        .or_else(|| until_val.as_f64().map(|f| f as i64))
        .or_else(|| {
            until_val
                .as_str()
                .and_then(crate::jscompat_local::parse_iso_ms)
        })?;
    if until_ms <= now_ms {
        return None;
    }
    let owner = r
        .get("lease_owner")
        .or_else(|| r.pointer("/lease/owner"))
        .and_then(Value::as_str)
        .unwrap_or("external")
        .to_owned();
    Some((owner, until_ms))
}

fn nonempty_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn first_nonempty_str<'a>(candidates: &[Option<&'a Value>]) -> Option<&'a str> {
    candidates.iter().copied().find_map(nonempty_str)
}

/// Shared B4 `deferred_remote` marker builder for BOTH fresh forced teardown (`:1218`) AND
/// resumed legacy teardown reconstruction (`:1359`) (`P1-7 / N3`).
/// Never writes explicit JSON `null` over missing candidates so nested fallbacks remain visible.
fn build_deferred_remote_marker(
    vm: &Value,
    node_obj: &serde_json::Map<String, Value>,
    expected_node_id: Option<&str>,
    now_ms: i64,
) -> Option<Value> {
    let nid = first_nonempty_str(&[
        node_obj.get("id"),
        node_obj.get("node_id"),
        vm.get("node_id"),
    ])
    .or_else(|| expected_node_id.map(str::trim).filter(|s| !s.is_empty()))?;
    if let Some(exp_node) = expected_node_id.map(str::trim).filter(|s| !s.is_empty())
        && nid != exp_node
    {
        return None;
    }
    let mut marker = serde_json::Map::new();
    marker.insert("node_id".into(), json!(nid));
    if let Some(state) = node_obj.get("state").filter(|v| !v.is_null()) {
        marker.insert("state".into(), state.clone());
    }
    marker.insert(
        "at".into(),
        json!(crate::jscompat_local::iso_from_ms(now_ms)),
    );
    if let Some(cid) =
        first_nonempty_str(&[vm.pointer("/runtime/container_id"), vm.get("container_id")])
    {
        marker.insert("container_id".into(), json!(cid));
    }
    if let Some(slot_gen) = first_nonempty_str(&[vm.get("slot_generation"), vm.get("created_at")]) {
        marker.insert("slot_generation".into(), json!(slot_gen));
    }
    if let Some(created_at) = nonempty_str(vm.get("created_at")) {
        marker.insert("slot_created_at".into(), json!(created_at));
    }
    marker.insert("run_id".into(), json!(retire_token_of(vm, now_ms)));
    Some(Value::Object(marker))
}

/// Verify that the slot retirement record references an existing archive directory that belongs
/// to THIS exact slot (`id`), contains a valid non-empty portable package matching the persisted
/// archive step digest, and carries affirmative retirement identity (`run_id` / `started_at` /
/// archive timestamp) (P1-1 / P1-A).
fn verified_archive_dir(id: &str, vm: &Value) -> Result<(PathBuf, Value), String> {
    let dir_str = first_nonempty_str(&[
        vm.pointer("/lifecycle/retire/steps/archive/dir"),
        vm.pointer("/lifecycle/retire/archive/dir"),
    ])
    .ok_or_else(|| "missing archive directory in retire state".to_owned())?;
    let dir = PathBuf::from(dir_str);
    let rec_path = dir.join("record.json");
    let rec_meta = std::fs::symlink_metadata(&rec_path)
        .map_err(|e| format!("unreadable archive record {}: {e}", rec_path.display()))?;
    if rec_meta.file_type().is_symlink() || !rec_meta.is_file() {
        return Err(format!(
            "archive record {} is not a regular file",
            rec_path.display()
        ));
    }
    let raw = std::fs::read_to_string(&rec_path)
        .map_err(|e| format!("unreadable archive record {}: {e}", rec_path.display()))?;
    let doc: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid archive record {}: {e}", rec_path.display()))?;
    if !doc.is_object() {
        return Err(format!(
            "archive record {} is not a JSON object",
            rec_path.display()
        ));
    }
    let doc_slot_id = first_nonempty_str(&[doc.get("slot_id"), doc.pointer("/vm/id")]);
    if doc_slot_id != Some(id) {
        return Err(format!(
            "archive_slot_id_mismatch: archive {} belongs to {:?}, expected {id}",
            rec_path.display(),
            doc_slot_id
        ));
    }
    // Require a valid non-empty portable package file (`credential.pkg.json` or declared
    // `package_file`) that is a real file inside `dir` (no path traversal / symlink).
    let pkg_file_name = nonempty_str(doc.get("package_file")).unwrap_or("credential.pkg.json");
    if pkg_file_name.contains('/') || pkg_file_name.contains('\\') || pkg_file_name.contains("..") {
        return Err(format!(
            "archive_invalid_package_file: unsafe package_file {pkg_file_name}"
        ));
    }
    let pkg_path = dir.join(pkg_file_name);
    let pkg_meta = std::fs::symlink_metadata(&pkg_path)
        .map_err(|e| format!("archive_missing_package {}: {e}", pkg_path.display()))?;
    if pkg_meta.file_type().is_symlink() || !pkg_meta.is_file() {
        return Err(format!(
            "archive_invalid_package: {} is not a regular file",
            pkg_path.display()
        ));
    }
    let pkg_bytes = std::fs::read(&pkg_path)
        .map_err(|e| format!("archive_unreadable_package {}: {e}", pkg_path.display()))?;
    let pkg_doc: Value = serde_json::from_slice(&pkg_bytes)
        .map_err(|e| format!("archive_corrupt_package {}: {e}", pkg_path.display()))?;
    let pkg_obj = pkg_doc.as_object().ok_or_else(|| {
        format!(
            "archive_corrupt_package: {} must be a non-empty JSON object",
            pkg_path.display()
        )
    })?;
    if pkg_obj.is_empty() {
        return Err(format!(
            "archive_corrupt_package: {} must be a non-empty JSON object",
            pkg_path.display()
        ));
    }
    // P1-1: Match `package_import.rs:1238-1243` structural requirements:
    // - exact `type == "vm2api-vm-package"` (no trimming!) AND `version` in {1, 2};
    // - non-null JSON object `vm` field;
    // - if `vm` contains key `"id"`, it MUST be a JSON string equal to `id` (reject non-string,
    //   null, blank, or whitespace values; ONLY allow key `"id"` to be completely absent).
    let pkg_type_ok = pkg_obj.get("type").and_then(Value::as_str) == Some("vm2api-vm-package");
    let pkg_ver_ok = matches!(pkg_obj.get("version").and_then(Value::as_u64), Some(1 | 2));
    let Some(pkg_vm_obj) = pkg_obj.get("vm").and_then(Value::as_object) else {
        return Err(format!(
            "archive_unverified_package: {} missing JSON object `vm`",
            pkg_path.display()
        ));
    };
    if !pkg_type_ok || !pkg_ver_ok {
        return Err(format!(
            "archive_unverified_package: {} lacks supported type/version for {id}",
            pkg_path.display()
        ));
    }
    if let Some(raw_vm_id) = pkg_vm_obj.get("id") {
        let Some(pkg_vm_id) = raw_vm_id.as_str() else {
            return Err(format!(
                "archive_package_vm_id_invalid: package vm.id must be a string equal to {id}"
            ));
        };
        if pkg_vm_id != id {
            return Err(format!(
                "archive_package_vm_id_mismatch: package vm.id={pkg_vm_id:?} != retiring slot {id}"
            ));
        }
    }
    let actual_sha = {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(&pkg_bytes))
    };
    let Some(doc_sha) = nonempty_str(doc.get("package_sha256")) else {
        return Err(format!(
            "archive_missing_package_sha256: {} lacks package_sha256 digest",
            rec_path.display()
        ));
    };
    if actual_sha != doc_sha {
        return Err(format!(
            "archive_package_sha_mismatch: expected {doc_sha}, got {actual_sha}"
        ));
    }
    let mut matched_retire_identity = false;
    // P1-1: Validate package against persisted archive step digest whenever the VM recorded one!
    if let Some(step_sha) = first_nonempty_str(&[
        vm.pointer("/lifecycle/retire/steps/archive/sha256"),
        vm.pointer("/lifecycle/retire/archive/sha256"),
    ]) {
        if actual_sha != step_sha {
            return Err(format!(
                "archive_step_sha_mismatch: step sha256={step_sha} != actual {actual_sha}"
            ));
        }
        if doc_sha != step_sha {
            return Err(format!(
                "archive_record_missing_or_mismatched_sha: expected {step_sha}, got {doc_sha}"
            ));
        }
        matched_retire_identity = true;
    }
    // Validate affirmative retirement identity: require archive timestamp AND require AT LEAST ONE
    // positive retirement-identity binding (`run_id`, `started_at`, or persisted step `sha256`) so
    // a sparse legacy retiring row (`only archive.dir`, no expected run/start/digest) cannot sweep
    // an unrelated older archive!
    let archive_ts_ms = doc
        .get("retired_at_ms")
        .and_then(Value::as_i64)
        .or_else(|| {
            nonempty_str(doc.get("retired_at")).and_then(crate::jscompat_local::parse_iso_ms)
        });
    let Some(archive_ts_ms) = archive_ts_ms else {
        return Err(format!(
            "archive_missing_timestamp: {} lacks valid retired_at/retired_at_ms",
            rec_path.display()
        ));
    };
    let vm_run_id = nonempty_str(vm.pointer("/lifecycle/retire/run_id"));
    let doc_run_id = nonempty_str(doc.pointer("/retire/run_id"));
    if let Some(vr) = vm_run_id {
        if doc_run_id != Some(vr) {
            return Err(format!(
                "archive_retire_run_id_mismatch: archive run_id={doc_run_id:?} != current run_id={vr}"
            ));
        }
        matched_retire_identity = true;
    }
    let vm_started = nonempty_str(vm.pointer("/lifecycle/retire/started_at"));
    let doc_started = nonempty_str(doc.pointer("/retire/started_at"));
    if let Some(vs) = vm_started {
        if doc_started != Some(vs) {
            return Err(format!(
                "archive_retire_started_at_mismatch: archive started_at={doc_started:?} != current started_at={vs}"
            ));
        }
        if let Some(vs_ms) = crate::jscompat_local::parse_iso_ms(vs)
            && archive_ts_ms + 5_000 < vs_ms
        {
            return Err(format!(
                "archive_timestamp_predates_retire: archive_ts_ms={archive_ts_ms} < started_at={vs}"
            ));
        }
        matched_retire_identity = true;
    }
    if !matched_retire_identity {
        return Err(format!(
            "archive_missing_affirmative_retire_identity: retiring slot {id} lacks run_id, started_at, or archive sha256 to prove archive {} belongs to this retirement",
            rec_path.display()
        ));
    }
    Ok((dir, doc))
}

/// Validate that `v` is a **pending** (not cleared!) B4 `deferred_remote` marker matching the
/// current remote `expected_node_id` and `expected_run_id` (consistent with `slot_archive.rs:687`).
fn valid_pending_deferred_remote_marker(
    v: &Value,
    expected_node_id: Option<&str>,
    expected_run_id: Option<&str>,
) -> Option<Value> {
    let obj = v.as_object()?;
    if nonempty_str(obj.get("cleared_at")).is_some() {
        return None;
    }
    let nid = nonempty_str(obj.get("node_id"))?;
    if let Some(exp_node) = expected_node_id.map(str::trim).filter(|s| !s.is_empty())
        && nid != exp_node
    {
        return None;
    }
    // P1-1: When the current retirement run specifies a `run_id`, require the marker to carry
    // that exact `run_id` (never accept a node-only marker lacking expected run identity!).
    if let Some(exp_run) = expected_run_id.map(str::trim).filter(|s| !s.is_empty()) {
        let actual_run = nonempty_str(obj.get("run_id"))?;
        if actual_run != exp_run {
            return None;
        }
    }
    Some(v.clone())
}

fn archive_doc_pending_deferred_remote(
    doc: &Value,
    expected_node_id: Option<&str>,
    expected_run_id: Option<&str>,
) -> Option<Value> {
    doc.pointer("/retire/deferred_remote")
        .and_then(|v| valid_pending_deferred_remote_marker(v, expected_node_id, expected_run_id))
        .or_else(|| {
            doc.get("deferred_remote").and_then(|v| {
                valid_pending_deferred_remote_marker(v, expected_node_id, expected_run_id)
            })
        })
}

/// Require explicit **positive** teardown confirmation to skip B4 (`P1-1`):
/// - Explicit negative `teardownConfirmed: false` ALWAYS has strict precedence over `ok`/`action`!
/// - NEVER accept `steps.destroy_and_release = { "ok": true, "teardown": {} }` or missing action!
fn teardown_confirmed_non_deferred(vm: &Value) -> bool {
    if vm.pointer("/lifecycle/retire/steps/destroy_and_release/ok") != Some(&json!(true)) {
        return false;
    }
    if vm
        .pointer("/lifecycle/retire/deferred_remote")
        .is_some_and(Value::is_object)
    {
        return false;
    }
    let Some(td) = vm
        .pointer("/lifecycle/retire/steps/destroy_and_release/teardown")
        .and_then(Value::as_object)
    else {
        return false;
    };
    if td.contains_key("node") && !td["node"].is_null() {
        return false;
    }
    if td.get("reclaim_pending").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    match td.get("teardownConfirmed").and_then(Value::as_bool) {
        Some(false) => return false,
        Some(true) => return true,
        None => {}
    }
    let ok_true = td.get("ok").and_then(Value::as_bool) == Some(true);
    let action_confirmed = matches!(
        td.get("action").and_then(Value::as_str),
        Some("removed" | "absent" | "deleted" | "destroyed")
    );
    ok_true && action_confirmed
}

fn pending_retire_dir(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("slot-retire-pending")
}

fn pending_retire_path(data_dir: &std::path::Path, id: &str) -> PathBuf {
    pending_retire_dir(data_dir).join(format!("{id}.json"))
}

fn save_pending_post_trash(
    data_dir: &std::path::Path,
    id: &str,
    vm_snapshot: &Value,
    actor: &str,
    source: &str,
    retire_token: &str,
    now_ms: i64,
) -> Result<(), String> {
    let dir = pending_retire_dir(data_dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("create pending retire dir failed: {e}"))?;
    let path = pending_retire_path(data_dir, id);
    let tmp = dir.join(format!(".{id}.json.tmp.{}", std::process::id()));
    let doc = json!({
        "slot_id": id,
        "retire_token": retire_token,
        "actor": actor,
        "source": source,
        "created_at_ms": now_ms,
        "vm_snapshot": vm_snapshot,
    });
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, &bytes).map_err(|e| format!("write pending retire temp failed: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("rename pending retire file failed: {e}"))?;
    Ok(())
}

fn remove_pending_post_trash(data_dir: &std::path::Path, id: &str) {
    let _ = std::fs::remove_file(pending_retire_path(data_dir, id));
}

pub struct SlotRetirer {
    lifecycle: Arc<SlotLifecycle>,
    runtime: Arc<dyn SlotRetireRuntime>,
    #[cfg(test)]
    fail_next_patch: AtomicBool,
}

impl SlotRetirer {
    pub fn new(lifecycle: Arc<SlotLifecycle>, runtime: Arc<dyn SlotRetireRuntime>) -> Self {
        Self {
            lifecycle,
            runtime,
            #[cfg(test)]
            fail_next_patch: AtomicBool::new(false),
        }
    }

    fn patch_vm_record<F>(&self, id: &str, f: F) -> Result<Option<JsObject>, String>
    where
        F: FnOnce(&mut JsObject) -> Patch,
    {
        #[cfg(test)]
        if self.fail_next_patch.swap(false, Ordering::AcqRel) {
            return Err("injected_storage_write_failure".to_owned());
        }
        self.lifecycle
            .deps
            .store
            .patch(id, f)
            .map_err(|e| e.to_string())
    }

    fn now_ms(&self) -> i64 {
        self.lifecycle.deps.clock.now_ms()
    }

    fn read_vm_checked(&self, id: &str) -> Result<Option<Value>, String> {
        self.lifecycle
            .deps
            .store
            .read(id)
            .map(|opt| opt.map(|o| to_serde(&JsValue::Object(o))))
            .map_err(|e| e.to_string())
    }

    fn read_vm(&self, id: &str) -> Option<Value> {
        self.read_vm_checked(id).ok().flatten()
    }

    fn other_slot_exists(&self, id: &str) -> bool {
        vm2_slot::vm_file::list_vm_record_files(&self.lifecycle.deps.store.vms_dir())
            .iter()
            .any(|f| f.trim_end_matches(".json") != id)
    }

    fn set_step(&self, id: &str, step: &str, info: Value) {
        let now_iso = crate::jscompat_local::iso_from_ms(self.now_ms());
        let _ = self.lifecycle.deps.store.patch(id, |vm| {
            let mut cur = to_serde(&JsValue::Object(vm.clone()));
            let lc = cur
                .as_object_mut()
                .unwrap()
                .entry("lifecycle")
                .or_insert_with(|| json!({ "state": "retiring", "since": now_iso }));
            if let Some(lc_obj) = lc.as_object_mut() {
                let retire = lc_obj
                    .entry("retire")
                    .or_insert_with(|| json!({ "steps": {} }));
                if let Some(r_obj) = retire.as_object_mut() {
                    let steps = r_obj.entry("steps").or_insert_with(|| json!({}));
                    if let Some(s_obj) = steps.as_object_mut() {
                        s_obj.insert(step.to_owned(), info.clone());
                    }
                    if info.get("ok").and_then(Value::as_bool) == Some(true) {
                        let done = r_obj.entry("done").or_insert_with(|| json!([]));
                        if let Some(arr) = done.as_array_mut()
                            && !arr.iter().any(|x| x.as_str() == Some(step))
                        {
                            arr.push(json!(step));
                        }
                    }
                    r_obj.insert("updated_at".into(), json!(now_iso));
                }
            }
            if let JsValue::Object(updated) = from_serde(&cur) {
                if let Some(lc_js) = updated.get("lifecycle").cloned() {
                    vm.set("lifecycle", lc_js);
                }
            }
            Patch::Mutated
        });
    }

    fn effective_opts(&self, vm: &Value, fallback: Option<&RetireOptions>) -> RetireOptions {
        let r = vm.pointer("/lifecycle/retire");
        let persisted_opts = r.and_then(|x| x.get("opts"));
        let actor = r
            .and_then(|x| x.get("actor"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| fallback.map(|o| o.actor.clone()))
            .unwrap_or_else(|| "operator".into());
        let source = r
            .and_then(|x| x.get("source"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| fallback.map(|o| o.source.clone()))
            .unwrap_or_else(|| "api".into());
        let force = persisted_opts
            .and_then(|o| o.get("force"))
            .or_else(|| r.and_then(|x| x.get("force")))
            .and_then(Value::as_bool)
            .or_else(|| fallback.map(|o| o.force))
            .unwrap_or(false);
        let skip_drain = persisted_opts
            .and_then(|o| o.get("skip_drain"))
            .and_then(Value::as_bool)
            .or_else(|| fallback.map(|o| o.skip_drain))
            .unwrap_or(false);
        let drain_timeout_sec = persisted_opts
            .and_then(|o| o.get("drain_timeout_sec"))
            .and_then(Value::as_u64)
            .or_else(|| fallback.map(|o| o.drain_timeout_sec))
            .unwrap_or(DEFAULT_DRAIN_TIMEOUT_SEC);
        RetireOptions {
            actor,
            source,
            force,
            skip_drain,
            drain_timeout_sec,
        }
    }

    fn pending_outcome(
        &self,
        id: &str,
        archived: bool,
        code: Option<&str>,
        error: String,
    ) -> RetireOutcome {
        RetireOutcome {
            ok: true,
            finished: false,
            archived,
            status: 202,
            code: code.map(str::to_owned),
            error: Some(error),
            retire: self
                .read_vm(id)
                .and_then(|v| lifecycle_view(&v))
                .and_then(|l| l.get("retire").cloned()),
        }
    }

    async fn begin_locked(&self, id: &str, opts: RetireOptions) -> RetireOutcome {
        let Some(vm) = self.read_vm(id) else {
            return RetireOutcome::err(404, "vm_not_found", "vm not found");
        };
        if opts.force && !is_remote_slot(&vm) {
            return RetireOutcome::err(400, "force_delete_local_slot", "本机槽位不能强制删除");
        }
        // P1-1: Enforce active_vm / multi-slot guard unconditionally (including forced remote
        // retirement, matching `vm2-slot/src/lifecycle/remove.rs:803`).
        if self.runtime.active_vm_id().as_deref() == Some(id) && self.other_slot_exists(id) {
            return RetireOutcome::err(
                409,
                "active_vm",
                "cannot delete active VM, switch active first",
            );
        }
        let now = self.now_ms();
        let now_iso = crate::jscompat_local::iso_from_ms(now);
        if !is_retiring(&vm) {
            let prev_schedule_off = vm
                .get("schedule_off")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let prev_schedule_off_reason = vm
                .get("schedule_off_reason")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let run_id = format!(
                "retire-{now}-{}",
                hex::encode(crate::jscompat_local::random_bytes::<8>())
            );
            let retire_meta = json!({
                "run_id": run_id,
                "started_at": now_iso,
                "updated_at": now_iso,
                "actor": opts.actor,
                "source": opts.source,
                "force": opts.force,
                "opts": {
                    "force": opts.force,
                    "skip_drain": opts.skip_drain,
                    "drain_timeout_sec": opts.drain_timeout_sec,
                },
                "prev_schedule": {
                    "schedule_off": prev_schedule_off,
                    "schedule_off_reason": prev_schedule_off_reason,
                },
                "done": ["lock"],
                "steps": {
                    "lock": { "ok": true, "at": now_iso }
                }
            });
            let lc_val = json!({
                "state": "retiring",
                "since": now_iso,
                "reason": format!("retire:{}", opts.source),
                "retire": retire_meta,
            });
            let lc_js = from_serde(&lc_val);
            let reason = format!("retire:{}", opts.source);
            match self.patch_vm_record(id, |rec| {
                rec.set("lifecycle", lc_js.clone());
                apply_schedule_off(rec, true, Some("retiring"), now, true);
                let _ =
                    apply_unschedulable(rec, "retiring", Some(JsValue::from(reason.as_str())), now);
                Patch::Mutated
            }) {
                Ok(Some(_)) => {}
                Ok(None) => return RetireOutcome::err(404, "vm_not_found", "vm not found"),
                Err(e) => {
                    return RetireOutcome::err(
                        500,
                        "retire_begin_persist_failed",
                        format!("failed to persist retiring state: {e}"),
                    );
                }
            }
            self.runtime
                .record_event(json!({
                    "slotId": id,
                    "eventType": "lifecycle_retiring",
                    "provider": slot_provider(&vm),
                    "actor": opts.actor,
                    "reason": opts.source,
                    "meta": {
                        "force": opts.force,
                        "skip_drain": opts.skip_drain,
                        "drain_timeout_sec": opts.drain_timeout_sec,
                    }
                }))
                .await;
        }
        let updated = self.read_vm(id);
        RetireOutcome {
            ok: true,
            finished: false,
            archived: false,
            status: 202,
            code: None,
            error: None,
            retire: updated
                .as_ref()
                .and_then(lifecycle_view)
                .and_then(|l| l.get("retire").cloned()),
        }
    }

    /// Begin retirement ONLY after revalidating inside the shared slot executor (`P1-6 / N3`)
    /// that the slot is STILL quarantined at the exact `expected_since` generation, has NOT been
    /// switched to manual quarantine or review during the pre-retire probe, and still holds
    /// `recheck.death_level == "account"`.
    pub async fn begin_if_auto_retire_eligible(
        &self,
        id: &str,
        expected_since: &str,
        opts: RetireOptions,
    ) -> RetireOutcome {
        self.lifecycle
            .run_exclusive_op(id, || async {
                let Some(vm) = self.read_vm(id) else {
                    return RetireOutcome::err(404, "vm_not_found", "vm not found");
                };
                if is_retiring(&vm) {
                    return RetireOutcome::err(409, "slot_retiring", "slot is already retiring");
                }
                if !crate::slot_archive::is_quarantined(&vm) {
                    return RetireOutcome::err(
                        409,
                        "auto_retire_not_quarantined",
                        "slot is no longer quarantined after pre-retire probe",
                    );
                }
                if vm.pointer("/lifecycle/since").and_then(Value::as_str) != Some(expected_since) {
                    return RetireOutcome::err(
                        409,
                        "auto_retire_generation_changed",
                        "quarantine generation changed during pre-retire probe",
                    );
                }
                let is_manual = match vm.pointer("/lifecycle/manual") {
                    Some(Value::Bool(b)) => *b,
                    Some(Value::Object(_)) | Some(Value::Array(_)) => true,
                    Some(Value::String(s)) => !s.is_empty(),
                    Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
                    None | Some(Value::Null) => false,
                };
                let has_review = match vm.pointer("/lifecycle/review") {
                    Some(Value::Bool(b)) => *b,
                    Some(Value::String(s)) => !s.is_empty(),
                    Some(Value::Object(_)) | Some(Value::Array(_)) => true,
                    Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
                    None | Some(Value::Null) => false,
                };
                if is_manual || has_review {
                    return RetireOutcome::err(
                        409,
                        "auto_retire_manual_or_review",
                        "slot switched to manual quarantine or review during pre-retire probe",
                    );
                }
                if vm
                    .pointer("/lifecycle/recheck/death_level")
                    .and_then(Value::as_str)
                    != Some("account")
                {
                    return RetireOutcome::err(
                        409,
                        "auto_retire_not_account_level",
                        "slot is no longer account-level dead",
                    );
                }
                self.begin_locked(id, opts).await
            })
            .await
            .unwrap_or_else(|e| RetireOutcome::err(409, "slot_busy", e.to_string()))
    }

    /// Step 1: mark the slot `retiring` and lock scheduling (serialized via shared slot executor).
    pub async fn begin(&self, id: &str, opts: RetireOptions) -> RetireOutcome {
        match self
            .lifecycle
            .run_exclusive_op(id, || self.begin_locked(id, opts))
            .await
        {
            Ok(out) => out,
            Err(e) => RetireOutcome::err(409, "slot_busy", format!("slot executor busy: {e}")),
        }
    }

    /// Cancel an in-flight retirement if neither `archive` nor `destroy` has completed and no
    /// active external lease holds the retirement. Restores the slot's prior `schedule_off` state.
    pub async fn cancel(&self, id: &str, actor: &str) -> RetireOutcome {
        match self
            .lifecycle
            .run_exclusive_op(id, || self.cancel_locked(id, actor))
            .await
        {
            Ok(out) => out,
            Err(e) => RetireOutcome::err(409, "slot_busy", format!("slot executor busy: {e}")),
        }
    }

    async fn cancel_locked(&self, id: &str, actor: &str) -> RetireOutcome {
        let Some(vm) = self.read_vm(id) else {
            return RetireOutcome::err(404, "vm_not_found", "vm not found");
        };
        if !is_retiring(&vm) {
            return RetireOutcome::err(409, "not_retiring", "slot is not retiring");
        }
        let now = self.now_ms();
        if let Some((owner, until_ms)) = active_external_lease(&vm, now) {
            return RetireOutcome::err(
                409,
                "retire_leased",
                format!("slot retirement is leased by {owner} until {until_ms}"),
            );
        }
        if step_is_done(&vm, "archive")
            || step_is_done(&vm, "destroy_and_release")
            || step_is_done(&vm, "proxy")
            || step_is_done(&vm, "records")
        {
            return RetireOutcome::err(
                409,
                "retire_past_point_of_no_return",
                "slot retirement already archived or past destruction; cannot cancel",
            );
        }
        let prev_schedule_off = vm
            .pointer("/lifecycle/retire/prev_schedule/schedule_off")
            .and_then(Value::as_bool);
        let prev_schedule_reason = vm
            .pointer("/lifecycle/retire/prev_schedule/schedule_off_reason")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let now_iso = crate::jscompat_local::iso_from_ms(now);
        let lc_js = from_serde(&json!({
            "state": "active",
            "since": now_iso,
            "reason": "retire_cancelled",
            "note": format!("cancelled by {actor}"),
        }));
        match self.patch_vm_record(id, |rec| {
            rec.set("lifecycle", lc_js.clone());
            if rec
                .get("unschedulable")
                .and_then(|u| u.get("reason"))
                .and_then(JsValue::as_str)
                == Some("retiring")
            {
                rec.remove("unschedulable");
            }
            match prev_schedule_off {
                Some(true) => {
                    apply_schedule_off(rec, true, prev_schedule_reason.as_deref(), now, true);
                }
                Some(false) => {
                    apply_schedule_off(rec, false, None, now, true);
                }
                None => {
                    // Legacy Node record without `prev_schedule`: clear `schedule_off` when it
                    // was set by retirement (`schedule_off_reason == "retiring"`).
                    if rec.get("schedule_off_reason").and_then(JsValue::as_str) == Some("retiring")
                    {
                        apply_schedule_off(rec, false, None, now, true);
                    }
                }
            }
            Patch::Mutated
        }) {
            Ok(Some(_)) => {}
            Ok(None) => return RetireOutcome::err(404, "vm_not_found", "vm not found"),
            Err(e) => {
                return RetireOutcome::err(
                    500,
                    "cancel_persist_failed",
                    format!("failed to persist retire cancel: {e}"),
                );
            }
        }
        RetireOutcome {
            ok: true,
            finished: true,
            archived: false,
            status: 200,
            code: None,
            error: None,
            retire: None,
        }
    }

    /// Execute the full 6-step idempotent retirement pipeline for `id` on the shared slot executor.
    pub async fn retire_now(&self, id: &str, opts: RetireOptions) -> RetireOutcome {
        match self
            .lifecycle
            .run_exclusive_op(id, || async {
                let begin = self.begin_locked(id, opts.clone()).await;
                if !begin.ok {
                    return begin;
                }
                self.advance_locked(id, Some(&opts)).await
            })
            .await
        {
            Ok(out) => out,
            Err(e) => RetireOutcome::err(409, "slot_busy", format!("slot executor busy: {e}")),
        }
    }

    /// Advance a slot already in `retiring` state through remaining steps, using persisted
    /// `lifecycle.retire.opts` (with optional fallback when a legacy record lacks `opts`).
    pub async fn advance(&self, id: &str, fallback_opts: &RetireOptions) -> RetireOutcome {
        match self
            .lifecycle
            .run_exclusive_op(id, || self.advance_locked(id, Some(fallback_opts)))
            .await
        {
            Ok(out) => out,
            Err(e) => RetireOutcome::err(409, "slot_busy", format!("slot executor busy: {e}")),
        }
    }

    async fn advance_locked(&self, id: &str, fallback: Option<&RetireOptions>) -> RetireOutcome {
        let Some(mut vm) = self.read_vm(id) else {
            return RetireOutcome {
                ok: true,
                finished: true,
                archived: true,
                status: 200,
                code: None,
                error: None,
                retire: None,
            };
        };
        if !is_retiring(&vm) {
            return RetireOutcome::err(409, "not_retiring", "slot is not retiring");
        }
        // P1-A: Respect active external/Node retire lease so we never concurrently replay a
        // leased retirement.
        if let Some((owner, until_ms)) = active_external_lease(&vm, self.now_ms()) {
            return self.pending_outcome(
                id,
                step_is_done(&vm, "archive"),
                Some("retire_leased"),
                format!("slot retirement leased by {owner} until {until_ms}"),
            );
        }
        let opts = self.effective_opts(&vm, fallback);
        let proxy_id = vm
            .pointer("/proxy/id")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        // Step 2: drain (never overrides persisted skip_drain / drain_timeout_sec).
        if !step_is_done(&vm, "drain") {
            if opts.skip_drain {
                self.set_step(
                    id,
                    "drain",
                    json!({ "ok": true, "drained": true, "inflight": 0, "skipped": true }),
                );
            } else {
                let started_ms = vm
                    .pointer("/lifecycle/retire/started_at")
                    .and_then(Value::as_str)
                    .and_then(crate::jscompat_local::parse_iso_ms)
                    .unwrap_or_else(|| self.now_ms());
                let timeout_ms = opts.drain_timeout_sec.saturating_mul(1000);
                let elapsed_ms = (self.now_ms() - started_ms).max(0) as u64;
                let remaining_ms = timeout_ms.saturating_sub(elapsed_ms);
                let (drained, inflight) = self.runtime.wait_drain(id, remaining_ms).await;
                let elapsed_after = (self.now_ms() - started_ms).max(0) as u64;
                if !drained && elapsed_after < timeout_ms {
                    self.set_step(
                        id,
                        "drain",
                        json!({ "ok": false, "pending": true, "inflight": inflight }),
                    );
                    return self.pending_outcome(
                        id,
                        false,
                        Some("slot_draining"),
                        format!("在途请求未结束（{inflight}）"),
                    );
                }
                self.set_step(
                    id,
                    "drain",
                    json!({
                        "ok": true,
                        "drained": drained,
                        "inflight": inflight,
                        "timed_out": !drained,
                    }),
                );
            }
            if let Some(fresh) = self.read_vm(id) {
                vm = fresh;
            }
        }

        // Step 3: archive — verify disk credential readability (P1-D), export via package export
        // service, and write complete `credential.pkg.json` before any destructive teardown.
        let mut archived = step_is_done(&vm, "archive");
        if !archived {
            let disk_has_cred = match slot_disk_credential_presence(
                &self.runtime.project_root(),
                &vm,
            ) {
                Ok(present) => present,
                Err(err) => {
                    self.set_step(
                        id,
                        "archive",
                        json!({ "ok": false, "code": "archive_credential_unreadable", "error": err }),
                    );
                    return self.pending_outcome(
                        id,
                        false,
                        Some("archive_credential_unreadable"),
                        err,
                    );
                }
            };
            let pkg = match self.runtime.export_package(id).await {
                Ok(p) => p,
                Err(err) => {
                    self.set_step(
                        id,
                        "archive",
                        json!({ "ok": false, "code": "archive_export_failed", "error": err }),
                    );
                    return self.pending_outcome(id, false, Some("archive_export_failed"), err);
                }
            };
            let proxy_row = proxy_id
                .as_deref()
                .and_then(|pid| self.runtime.proxy_row(pid));
            let retire_meta = vm
                .pointer("/lifecycle/retire")
                .cloned()
                .unwrap_or_else(|| json!({ "actor": opts.actor, "source": opts.source }));
            let expect_cred = slot_expects_credential(&vm) || disk_has_cred;
            match archive_slot_from_package(
                &self.runtime.data_dir(),
                &vm,
                &pkg,
                proxy_row.as_ref().or_else(|| vm.get("proxy")),
                &retire_meta,
                expect_cred,
                self.now_ms(),
            ) {
                Ok(res) => {
                    archived = true;
                    self.set_step(
                        id,
                        "archive",
                        json!({
                            "ok": true,
                            "dir": res.dir.display().to_string(),
                            "sha256": res.package_sha256,
                            "record_sha256": res.record_sha256,
                            "credential_sha256": res.credential_sha256,
                            "bytes": res.bytes,
                            "missing": res.missing,
                        }),
                    );
                }
                Err(err) => {
                    self.set_step(
                        id,
                        "archive",
                        json!({ "ok": false, "code": "archive_failed", "error": err }),
                    );
                    return self.pending_outcome(id, false, Some("archive_failed"), err);
                }
            }
            if let Some(fresh) = self.read_vm(id) {
                vm = fresh;
            }
        }

        // Pre-Step-4 guards: enforce local-force & active-VM checks before teardown, and validate
        // that a readable archive directory with `record.json` exists on disk BEFORE teardown,
        // proxy release, or trash (P1-1 / P1-A).
        if !step_is_done(&vm, "destroy_and_release") {
            if opts.force && !is_remote_slot(&vm) {
                return RetireOutcome::err(400, "force_delete_local_slot", "本机槽位不能强制删除");
            }
            if self.runtime.active_vm_id().as_deref() == Some(id) && self.other_slot_exists(id) {
                return RetireOutcome::err(
                    409,
                    "active_vm",
                    "cannot delete active VM, switch active first",
                );
            }
        }
        let (verified_archive, mut archive_doc) = match verified_archive_dir(id, &vm) {
            Ok(pair) => pair,
            Err(err) => {
                // P1-1: Preserve existing archive location/digest metadata on verification failure
                // instead of overwriting `steps.archive` and losing `dir` while `done` retains `"archive"`.
                let mut preserved = vm
                    .pointer("/lifecycle/retire/steps/archive")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                preserved.insert("ok".into(), json!(false));
                preserved.insert("code".into(), json!("archive_missing_before_teardown"));
                preserved.insert("error".into(), json!(err));
                self.set_step(id, "archive", Value::Object(preserved));
                return self.pending_outcome(
                    id,
                    false,
                    Some("archive_missing_before_teardown"),
                    err,
                );
            }
        };

        // Step 4: destroy_and_release — teardown remote/local slot and persist any deferred_remote
        // B4 marker atomically (fail-closed on BOTH `Err(_)` AND `Ok(None)`!).
        if !step_is_done(&vm, "destroy_and_release") {
            let effective_force = opts.force && is_remote_slot(&vm);
            match self.runtime.teardown_slot(id, &vm, effective_force).await {
                Ok(info) => {
                    // P1-A / P1-1 / P1-7: Persist `lifecycle.retire.deferred_remote` AND
                    // `steps.destroy_and_release` atomically in ONE patch and FAIL CLOSED on BOTH
                    // `Err(_)` AND `Ok(None)` so we NEVER mark teardown complete or trash the live
                    // slot record without a durable B4 marker!
                    let deferred_remote =
                        info.get("node")
                            .and_then(Value::as_object)
                            .and_then(|node_obj| {
                                build_deferred_remote_marker(&vm, node_obj, None, self.now_ms())
                            });
                    if let Some(ref dr) = deferred_remote
                        && let Err(err) =
                            update_slot_archive_record(&verified_archive, None, Some(dr))
                    {
                        return self.pending_outcome(
                            id,
                            archived,
                            Some("archive_b4_marker_failed"),
                            format!("failed to persist deferred_remote marker in archive: {err}"),
                        );
                    }
                    let step_val = json!({ "ok": true, "teardown": info });
                    match self.patch_vm_record(id, |rec| {
                        let mut cur = to_serde(&JsValue::Object(rec.clone()));
                        if let Some(r_obj) = cur
                            .pointer_mut("/lifecycle/retire")
                            .and_then(Value::as_object_mut)
                        {
                            if let Some(ref dr) = deferred_remote {
                                r_obj.insert("deferred_remote".into(), dr.clone());
                            }
                            let steps =
                                r_obj.entry("steps".to_owned()).or_insert_with(|| json!({}));
                            if let Some(s_obj) = steps.as_object_mut() {
                                s_obj.insert("destroy_and_release".into(), step_val.clone());
                            }
                            let done = r_obj.entry("done".to_owned()).or_insert_with(|| json!([]));
                            if let Some(arr) = done.as_array_mut()
                                && !arr
                                    .iter()
                                    .any(|x| x.as_str() == Some("destroy_and_release"))
                            {
                                arr.push(json!("destroy_and_release"));
                            }
                        }
                        if let JsValue::Object(updated) = from_serde(&cur)
                            && let Some(lc_js) = updated.get("lifecycle").cloned()
                        {
                            rec.set("lifecycle", lc_js);
                        }
                        Patch::Mutated
                    }) {
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            return self.pending_outcome(
                                id,
                                archived,
                                Some("deferred_remote_persist_failed"),
                                "failed to persist teardown/deferred_remote marker: vm_not_found"
                                    .to_owned(),
                            );
                        }
                        Err(err) => {
                            return self.pending_outcome(
                                id,
                                archived,
                                Some("deferred_remote_persist_failed"),
                                format!("failed to persist teardown/deferred_remote marker: {err}"),
                            );
                        }
                    }
                }
                Err(err) => {
                    self.set_step(
                        id,
                        "destroy_and_release",
                        json!({ "ok": false, "code": "vm_destroy_failed", "error": err }),
                    );
                    return self.pending_outcome(id, archived, Some("vm_destroy_failed"), err);
                }
            }
            if let Some(fresh) = self.read_vm(id) {
                vm = fresh;
            }
            if let Ok((_, fresh_doc)) = verified_archive_dir(id, &vm) {
                archive_doc = fresh_doc;
            }
        }

        // P1-1 (P1-A): Before proxy release OR trash, validate forced remote B4 marker invariants!
        // On forced remote resume (including Node `done: ["lock","drain","archive","destroy"]`),
        // NEVER proceed to proxy release or trash unless teardown explicitly confirmed non-deferred
        // remote destruction OR a durable **pending** `deferred_remote` B4 marker matching the
        // current remote node & run_id is persisted in this slot's archive.
        let is_forced_remote = is_remote_slot(&vm)
            && (opts.force || vm.pointer("/lifecycle/retire/force") == Some(&json!(true)));
        let expected_node_id = vm
            .get("node_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let expected_run_id = vm
            .pointer("/lifecycle/retire/run_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let deferred_remote = vm
            .pointer("/lifecycle/retire/deferred_remote")
            .and_then(|v| {
                valid_pending_deferred_remote_marker(v, expected_node_id, expected_run_id)
            })
            .or_else(|| {
                let node_obj = vm
                    .pointer("/lifecycle/retire/steps/destroy_and_release/teardown/node")
                    .and_then(Value::as_object)?;
                build_deferred_remote_marker(&vm, node_obj, expected_node_id, self.now_ms())
            })
            .or_else(|| {
                archive_doc_pending_deferred_remote(&archive_doc, expected_node_id, expected_run_id)
            });

        if is_forced_remote && !teardown_confirmed_non_deferred(&vm) {
            let Some(ref dr) = deferred_remote else {
                let err = "forced remote retirement marked destroyed without positive teardown confirmation or pending durable B4 marker".to_owned();
                self.set_step(
                    id,
                    "records",
                    json!({ "ok": false, "code": "forced_remote_b4_marker_unverified", "error": err }),
                );
                return self.pending_outcome(
                    id,
                    archived,
                    Some("forced_remote_b4_marker_unverified"),
                    err,
                );
            };
            if let Err(err) = update_slot_archive_record(&verified_archive, None, Some(dr)) {
                self.set_step(
                    id,
                    "records",
                    json!({ "ok": false, "code": "archive_b4_marker_failed", "error": err }),
                );
                return self.pending_outcome(id, archived, Some("archive_b4_marker_failed"), err);
            }
            // Verify durable PENDING B4 marker readback matching current node & run_id before proxy release / trash.
            match verified_archive_dir(id, &vm) {
                Ok((_, fresh_doc))
                    if archive_doc_pending_deferred_remote(
                        &fresh_doc,
                        expected_node_id,
                        expected_run_id,
                    )
                    .is_some() => {}
                Ok(_) => {
                    let err = "archive record missing verified pending deferred_remote marker after write"
                        .to_owned();
                    return self.pending_outcome(
                        id,
                        archived,
                        Some("archive_b4_marker_failed"),
                        err,
                    );
                }
                Err(err) => {
                    return self.pending_outcome(
                        id,
                        archived,
                        Some("archive_b4_marker_failed"),
                        err,
                    );
                }
            }
        }

        // Step 5: proxy — reserve `retired_for` + unbind + PG persist + stop egress if empty.
        if !step_is_done(&vm, "proxy") {
            match self.runtime.release_proxy(id, &vm, false).await {
                Ok(info) => {
                    self.set_step(id, "proxy", json!({ "ok": true, "release": info }));
                }
                Err(err) => {
                    self.set_step(
                        id,
                        "proxy",
                        json!({ "ok": false, "code": "proxy_release_failed", "error": err }),
                    );
                    return self.pending_outcome(id, archived, Some("proxy_release_failed"), err);
                }
            }
            if let Some(fresh) = self.read_vm(id) {
                vm = fresh;
            }
        }

        // Step 6: records — CRUCIAL `2.0.214-retire-recheck` delta: re-check egress binding &
        // `retired_for` reservation (`only_if_lost: true`), repair & persist to PG + stop egress
        // if lost, persist durable post-trash cleanup intent (P1-I), atomically remove slot files
        // and confirm they are gone BEFORE deleting 7-table PG records.
        if let Err(err) = self.runtime.release_proxy(id, &vm, true).await {
            self.set_step(
                id,
                "records",
                json!({ "ok": false, "code": "proxy_recheck_failed", "error": err }),
            );
            return self.pending_outcome(id, archived, Some("proxy_recheck_failed"), err);
        }

        // P1-A / P1-1: Finalize archive `record.json` with `final` metadata and any
        // `deferred_remote` B4 marker BEFORE removing slot files, failing closed on ANY error.
        let final_meta = json!({
            "state": "archived",
            "finished_at": crate::jscompat_local::iso_from_ms(self.now_ms()),
        });
        if let Err(err) = update_slot_archive_record(
            &verified_archive,
            Some(&final_meta),
            deferred_remote.as_ref(),
        ) {
            let code = if deferred_remote.is_some() {
                "archive_b4_marker_failed"
            } else {
                "archive_finalize_failed"
            };
            self.set_step(
                id,
                "records",
                json!({ "ok": false, "code": code, "error": err }),
            );
            return self.pending_outcome(id, archived, Some(code), err);
        }

        // Persist durable post-trash cleanup intent BEFORE removing `vms/<id>.json` so a crash or
        // PG outage after trash commit is always retried by `sweep_in_flight()` with the retained
        // pre-trash VM snapshot and retirement identity token (P1-9 / P1-H + P2-2).
        let data_dir = self.runtime.data_dir();
        let retire_token = retire_token_of(&vm, self.now_ms());
        if let Err(err) = save_pending_post_trash(
            &data_dir,
            id,
            &vm,
            &opts.actor,
            &opts.source,
            &retire_token,
            self.now_ms(),
        ) {
            self.set_step(
                id,
                "records",
                json!({ "ok": false, "code": "pending_retire_persist_failed", "error": err }),
            );
            return self.pending_outcome(id, archived, Some("pending_retire_persist_failed"), err);
        }

        if let Err(err) = self.runtime.remove_slot_files(id, &opts.actor).await {
            // P1-H: Only remove the durable pending intent on a PROVEN pre-commit failure where
            // `vms/<id>.json` is still intact on disk! On ambiguous post-commit failures (e.g.
            // trash commit succeeded then read failed), PRESERVE the durable intent so sweep can
            // recover full 7-table PG cleanup!
            let definitely_not_trashed = err.starts_with("trash_prepare_failed:")
                && matches!(self.read_vm_checked(id), Ok(Some(_)));
            if definitely_not_trashed {
                remove_pending_post_trash(&data_dir, id);
            }
            self.set_step(
                id,
                "records",
                json!({ "ok": false, "code": "slot_files_remove_failed", "error": err }),
            );
            return self.pending_outcome(id, archived, Some("slot_files_remove_failed"), err);
        }

        // Confirm the slot record file is actually gone (not merely unreadable!) before erasing
        // 7-table PG state.
        match self.read_vm_checked(id) {
            Ok(None) => {}
            Ok(Some(_)) => {
                remove_pending_post_trash(&data_dir, id);
                let err =
                    format!("slot record file for {id} still present after remove_slot_files");
                self.set_step(
                    id,
                    "records",
                    json!({ "ok": false, "code": "slot_file_still_present", "error": err }),
                );
                return self.pending_outcome(id, archived, Some("slot_file_still_present"), err);
            }
            Err(read_err) => {
                // P1-H: Ambiguous unreadable state after `remove_slot_files` — preserve durable
                // intent rather than discarding it!
                let err = format!(
                    "slot record file for {id} unreadable after remove_slot_files: {read_err}"
                );
                self.set_step(
                    id,
                    "records",
                    json!({ "ok": false, "code": "slot_file_unreadable", "error": err }),
                );
                return self.pending_outcome(id, archived, Some("slot_file_unreadable"), err);
            }
        }

        // Confirm atomic 7-table DB delete (coordinated with pg_mirror flush interlock).
        if let Err(err) = self.runtime.delete_vm_db(id).await {
            return RetireOutcome {
                ok: true,
                finished: false,
                archived,
                status: 202,
                code: Some("pg_delete_failed".into()),
                error: Some(err),
                retire: lifecycle_view(&vm).and_then(|l| l.get("retire").cloned()),
            };
        }

        self.runtime.cleanup_after_retire(id, &vm).await;
        // P2-2 + P1-9: Include retained pre-trash attribution + idempotencyKey.
        self.runtime
            .record_event(build_retired_event(
                id,
                &vm,
                &opts.actor,
                &opts.source,
                &retire_token,
            ))
            .await;
        remove_pending_post_trash(&data_dir, id);

        RetireOutcome {
            ok: true,
            finished: true,
            archived,
            status: 200,
            code: None,
            error: None,
            retire: lifecycle_view(&vm).and_then(|l| l.get("retire").cloned()),
        }
    }

    /// Retry a durable post-trash pending cleanup entry after `vms/<id>.json` was already trashed
    /// but the subsequent 7-table PG delete failed (P1-I / P1-9).
    ///
    /// Acquires the per-slot lock FIRST, reloads the intent inside the lock (so an overlapping
    /// retire that already completed and deleted the intent is skipped cleanly), verifies
    /// `read_vm_checked(id)` is `Ok(None)` AND the on-disk JSON file is genuinely `NotFound` (so a
    /// malformed/unreadable replacement record aborts fail-closed), and validates the retirement
    /// identity token before touching PG or computer data.
    async fn finish_pending_post_trash(&self, path: &std::path::Path) -> bool {
        let Some(stem_id) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty() && !s.starts_with('.'))
            .map(str::to_owned)
        else {
            return false;
        };
        // P1-H: Serialize pending post-trash cleanup on the SHARED `SlotLifecycle` executor so
        // create/restore can NEVER race in between `read_vm_checked(id) == Ok(None)` and PG/OpenAI
        // deletion!
        self.lifecycle
            .run_exclusive_op(&stem_id, || {
                self.finish_pending_post_trash_locked(&stem_id, path)
            })
            .await
            .unwrap_or(false)
    }

    async fn finish_pending_post_trash_locked(
        &self,
        stem_id: &str,
        path: &std::path::Path,
    ) -> bool {
        // Reload durable intent INSIDE the shared slot executor: if an overlapping retire finished
        // and removed the intent while we waited, skip cleanly instead of running cleanup twice.
        let raw = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(_) => return false,
        };
        let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
            tracing::warn!(
                path = %path.display(),
                "[slot-retire] pending post-trash intent malformed; aborting cleanup fail-closed"
            );
            return false;
        };
        let Some(id) = doc
            .get("slot_id")
            .and_then(Value::as_str)
            .filter(|s| *s == stem_id)
        else {
            return false;
        };
        let Some(retire_token) = doc
            .get("retire_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                doc.get("vm_snapshot")
                    .and_then(|v| v.pointer("/lifecycle/retire/run_id"))
                    .or_else(|| {
                        doc.get("vm_snapshot")
                            .and_then(|v| v.pointer("/lifecycle/retire/started_at"))
                    })
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
        else {
            tracing::warn!(
                slot_id = id,
                "[slot-retire] pending post-trash intent missing retire_token; aborting fail-closed"
            );
            return false;
        };
        // Fail closed if the VM record file exists OR is malformed/unreadable on disk!
        match self.read_vm_checked(id) {
            Ok(None) => {}
            Ok(Some(_)) => {
                // Replacement (or still-present) slot exists on disk: never delete its PG/computer
                // state with a stale pending intent.
                return false;
            }
            Err(err) => {
                tracing::warn!(
                    slot_id = id,
                    error = %err,
                    "[slot-retire] replacement VM record unreadable/malformed; aborting stale post-trash cleanup fail-closed"
                );
                return false;
            }
        }
        let vm_file =
            std::path::Path::new(&self.lifecycle.deps.store.vms_dir()).join(format!("{id}.json"));
        match std::fs::symlink_metadata(&vm_file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => {
                tracing::warn!(
                    slot_id = id,
                    path = %vm_file.display(),
                    "[slot-retire] VM record path still present on disk; aborting post-trash cleanup"
                );
                return false;
            }
        }
        let vm = doc.get("vm_snapshot").cloned().unwrap_or_else(|| json!({}));
        // Confirm the snapshot's retirement identity matches the intent token if present.
        if let Some(snap_run_id) = vm
            .pointer("/lifecycle/retire/run_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            && snap_run_id != retire_token
        {
            tracing::warn!(
                slot_id = id,
                "[slot-retire] pending post-trash retire_token mismatch; aborting fail-closed"
            );
            return false;
        }
        let actor = doc
            .get("actor")
            .and_then(Value::as_str)
            .unwrap_or("operator");
        let source = doc.get("source").and_then(Value::as_str).unwrap_or("sweep");
        if self.runtime.delete_vm_db(id).await.is_err() {
            return false;
        }
        self.runtime.cleanup_after_retire(id, &vm).await;
        self.runtime
            .record_event(build_retired_event(id, &vm, actor, source, &retire_token))
            .await;
        let _ = std::fs::remove_file(path);
        true
    }

    /// Background sweep for any slots left in `retiring` state AND any durable post-trash
    /// pending PG-delete entries (`data/slot-retire-pending/*.json`). Always reuses each slot's
    /// persisted `lifecycle.retire.opts` (never forces `force: true` or `drain_timeout_sec: 0`).
    pub async fn sweep_in_flight(&self) -> usize {
        let ids: Vec<String> =
            vm2_slot::vm_file::scan_vm_records(&self.lifecycle.deps.store.vms_dir())
                .0
                .into_iter()
                .filter_map(|(id, o)| {
                    let v = to_serde(&JsValue::Object(o));
                    is_retiring(&v).then_some(id)
                })
                .collect();
        let mut advanced = 0;
        for id in ids {
            let _ = self
                .lifecycle
                .run_exclusive_op(&id, || self.advance_locked(&id, None))
                .await;
            advanced += 1;
        }
        let pending_dir = pending_retire_dir(&self.runtime.data_dir());
        if let Ok(entries) = std::fs::read_dir(&pending_dir) {
            let mut files: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|x| x.path()))
                .filter(|p| {
                    p.extension().and_then(|s| s.to_str()) == Some("json")
                        && !p
                            .file_name()
                            .and_then(|s| s.to_str())
                            .is_some_and(|n| n.starts_with('.'))
                })
                .collect();
            files.sort();
            for path in files {
                if self.finish_pending_post_trash(&path).await {
                    advanced += 1;
                }
            }
        }
        advanced
    }
}

/// Convert `JsObject` to `serde_json::Value` helper.
pub fn js_obj_to_value(o: &JsObject) -> Value {
    let mut m = Map::new();
    for (k, v) in o.iter() {
        m.insert(k.to_owned(), to_serde(v));
    }
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex as SyncMutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct StubRetireRuntime {
        project_root: PathBuf,
        data_dir: PathBuf,
        active_vm: Option<String>,
        fail_teardown: AtomicBool,
        fail_recheck_proxy: AtomicBool,
        fail_remove_files: AtomicBool,
        ambiguous_trash_err: AtomicBool,
        fail_delete_db: AtomicBool,
        deferred_remote_node: SyncMutex<Option<String>>,
        inflight: AtomicUsize,
        teardown_force_seen: SyncMutex<Vec<bool>>,
        release_calls: SyncMutex<Vec<String>>,
        remove_files_calls: AtomicUsize,
        delete_db_calls: AtomicUsize,
        cleanup_calls: AtomicUsize,
        events: SyncMutex<Vec<Value>>,
    }

    impl StubRetireRuntime {
        fn new(project_root: PathBuf, data_dir: PathBuf, active_vm: Option<String>) -> Self {
            Self {
                project_root,
                data_dir,
                active_vm,
                fail_teardown: AtomicBool::new(false),
                fail_recheck_proxy: AtomicBool::new(false),
                fail_remove_files: AtomicBool::new(false),
                ambiguous_trash_err: AtomicBool::new(false),
                fail_delete_db: AtomicBool::new(false),
                deferred_remote_node: SyncMutex::new(None),
                inflight: AtomicUsize::new(0),
                teardown_force_seen: SyncMutex::new(Vec::new()),
                release_calls: SyncMutex::new(Vec::new()),
                remove_files_calls: AtomicUsize::new(0),
                delete_db_calls: AtomicUsize::new(0),
                cleanup_calls: AtomicUsize::new(0),
                events: SyncMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl SlotRetireRuntime for StubRetireRuntime {
        fn project_root(&self) -> PathBuf {
            self.project_root.clone()
        }
        fn data_dir(&self) -> PathBuf {
            self.data_dir.clone()
        }
        fn active_vm_id(&self) -> Option<String> {
            self.active_vm.clone()
        }
        fn proxy_row(&self, _proxy_id: &str) -> Option<Value> {
            None
        }
        async fn wait_drain(&self, _vm_id: &str, _timeout_ms: u64) -> (bool, u64) {
            let n = self.inflight.load(Ordering::Acquire) as u64;
            (n == 0, n)
        }
        async fn export_package(&self, vm_id: &str) -> Result<Value, String> {
            Ok(json!({
                "type": "vm2api-vm-package",
                "version": 2,
                "vm": { "id": vm_id },
                "credential": { "access_token": "tok" },
            }))
        }
        async fn teardown_slot(
            &self,
            _vm_id: &str,
            _vm: &Value,
            force: bool,
        ) -> Result<Value, String> {
            self.teardown_force_seen.lock().push(force);
            if self.fail_teardown.load(Ordering::Acquire) {
                return Err("docker stop failed".into());
            }
            if let Some(node_id) = self.deferred_remote_node.lock().clone() {
                return Ok(json!({
                    "ok": true,
                    "node": { "id": node_id, "state": "unreachable_deferred" },
                }));
            }
            Ok(json!({ "ok": true }))
        }
        async fn release_proxy(
            &self,
            vm_id: &str,
            _vm: &Value,
            only_if_lost: bool,
        ) -> Result<Value, String> {
            self.release_calls.lock().push(vm_id.to_owned());
            if only_if_lost && self.fail_recheck_proxy.load(Ordering::Acquire) {
                return Err("proxy_persist_failed".into());
            }
            Ok(json!({ "ok": true, "only_if_lost": only_if_lost }))
        }
        async fn remove_slot_files(&self, vm_id: &str, _actor: &str) -> Result<Value, String> {
            self.remove_files_calls.fetch_add(1, Ordering::AcqRel);
            if self.ambiguous_trash_err.load(Ordering::Acquire) {
                // Simulate trash committing on disk, then a post-commit read/sync error.
                let _ = std::fs::remove_file(
                    self.project_root.join("vms").join(format!("{vm_id}.json")),
                );
                return Err("post_trash_read_error: simulated EIO after trash commit".into());
            }
            if self.fail_remove_files.load(Ordering::Acquire) {
                return Err("trash_commit_failed".into());
            }
            let _ =
                std::fs::remove_file(self.project_root.join("vms").join(format!("{vm_id}.json")));
            Ok(json!({ "ok": true }))
        }
        async fn delete_vm_db(&self, _vm_id: &str) -> Result<(), String> {
            self.delete_db_calls.fetch_add(1, Ordering::AcqRel);
            if self.fail_delete_db.load(Ordering::Acquire) {
                return Err("simulated_pg_delete_failure".into());
            }
            Ok(())
        }
        async fn cleanup_after_retire(&self, _vm_id: &str, _vm_snapshot: &Value) {
            self.cleanup_calls.fetch_add(1, Ordering::AcqRel);
        }
        async fn record_event(&self, event: Value) {
            self.events.lock().push(event);
        }
    }

    fn make_test_lifecycle(root: &std::path::Path) -> Arc<SlotLifecycle> {
        crate::handlers::slots::credw::refresh::admin_refresh_tests::stub_lifecycle_for_test(root)
    }

    fn write_vm_file(root: &std::path::Path, id: &str, doc: Value) {
        let vms = root.join("vms");
        std::fs::create_dir_all(&vms).unwrap();
        std::fs::write(
            vms.join(format!("{id}.json")),
            serde_json::to_string_pretty(&doc).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn p0_and_p1_1_retire_guards_teardown_file_removal_and_sweep_opts() {
        let tmp = std::env::temp_dir().join(format!("vm2-retire-p0-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        write_vm_file(
            &tmp,
            "vm-local-1",
            json!({
                "id": "vm-local-1",
                "claude": { "email": "u@example.com", "authenticated": true },
                "proxy": { "id": "px-1" }
            }),
        );
        write_vm_file(&tmp, "vm-local-2", json!({ "id": "vm-local-2" }));

        let lc = make_test_lifecycle(&tmp);
        let rt = Arc::new(StubRetireRuntime::new(
            tmp.clone(),
            data_dir.clone(),
            Some("vm-local-1".into()),
        ));
        rt.fail_teardown.store(true, Ordering::Release);
        let retirer = SlotRetirer::new(lc.clone(), rt.clone());

        // 1. Active slot refused when another slot exists (active_vm check).
        let active_err = retirer
            .retire_now("vm-local-1", RetireOptions::default())
            .await;
        assert!(!active_err.ok);
        assert_eq!(active_err.status, 409);
        assert_eq!(active_err.code.as_deref(), Some("active_vm"));

        // 2. Local slot force=true refused cleanly (400 force_delete_local_slot).
        let force_err = retirer
            .retire_now(
                "vm-local-2",
                RetireOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await;
        assert!(!force_err.ok);
        assert_eq!(force_err.status, 400);
        assert_eq!(force_err.code.as_deref(), Some("force_delete_local_slot"));

        // 3. Teardown failure halts before remove_slot_files & delete_vm_db!
        let rt2 = Arc::new(StubRetireRuntime::new(tmp.clone(), data_dir.clone(), None));
        rt2.fail_teardown.store(true, Ordering::Release);
        let retirer2 = SlotRetirer::new(lc.clone(), rt2.clone());
        let out = retirer2
            .retire_now(
                "vm-local-1",
                RetireOptions {
                    actor: "op".into(),
                    source: "api".into(),
                    force: false,
                    skip_drain: false,
                    drain_timeout_sec: 30,
                },
            )
            .await;
        assert!(out.ok && !out.finished && out.archived);
        assert_eq!(out.code.as_deref(), Some("vm_destroy_failed"));
        assert_eq!(rt2.remove_files_calls.load(Ordering::Acquire), 0);
        assert_eq!(rt2.delete_db_calls.load(Ordering::Acquire), 0);

        // 4. sweep_in_flight reuses persisted opts (force=false, NEVER force=true!).
        rt2.fail_teardown.store(false, Ordering::Release);
        rt2.fail_recheck_proxy.store(true, Ordering::Release);
        retirer2.sweep_in_flight().await;
        assert!(
            rt2.teardown_force_seen.lock().iter().all(|&f| !f),
            "sweep must preserve persisted force=false"
        );
        // P1-1: failed proxy only_if_lost recheck blocks file removal & DB delete!
        assert_eq!(rt2.remove_files_calls.load(Ordering::Acquire), 0);
        assert_eq!(rt2.delete_db_calls.load(Ordering::Acquire), 0);

        // 5. Failed remove_slot_files MUST NOT call delete_vm_db!
        rt2.fail_recheck_proxy.store(false, Ordering::Release);
        rt2.fail_remove_files.store(true, Ordering::Release);
        retirer2.sweep_in_flight().await;
        assert_eq!(rt2.remove_files_calls.load(Ordering::Acquire), 1);
        assert_eq!(rt2.delete_db_calls.load(Ordering::Acquire), 0);

        // 6. Once file removal succeeds, 7-table DB delete runs and slot finishes cleanly.
        rt2.fail_remove_files.store(false, Ordering::Release);
        retirer2.sweep_in_flight().await;
        assert_eq!(rt2.delete_db_calls.load(Ordering::Acquire), 1);
        assert!(!tmp.join("vms/vm-local-1.json").exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p1_a_p1_i_p2_2_node_done_lease_cancel_restore_post_trash_retry_and_openai_attribution()
    {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-retire-r2-{}-{}",
            std::process::id(),
            crate::jscompat_local::now_ms()
        ));
        let _ = std::fs::create_dir_all(tmp.join("vms"));
        let _ = std::fs::create_dir_all(tmp.join("data"));

        let lc =
            crate::handlers::slots::credw::refresh::admin_refresh_tests::stub_lifecycle_for_test(
                &tmp,
            );
        let rt = Arc::new(StubRetireRuntime::new(
            tmp.clone(),
            tmp.join("data"),
            Some("vm-active-recheck".into()),
        ));
        let retirer = SlotRetirer::new(lc, rt.clone());

        // 1. P1-A: Node-format `done[]` + active lease prevents replay and blocks cancel (409 retire_leased).
        let future_ms = crate::jscompat_local::now_ms() + 600_000;
        std::fs::write(
            tmp.join("vms/vm-node-leased.json"),
            serde_json::to_string(&json!({
                "id": "vm-node-leased",
                "lifecycle": {
                    "state": "retiring",
                    "retire": {
                        "done": ["lock", "drain", "archive"],
                        "lease_owner": "node-green",
                        "lease_until": future_ms
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let adv = retirer
            .advance("vm-node-leased", &RetireOptions::default())
            .await;
        assert_eq!(adv.code.as_deref(), Some("retire_leased"));
        assert_eq!(rt.teardown_force_seen.lock().len(), 0);
        let can_leased = retirer.cancel("vm-node-leased", "op").await;
        assert_eq!(can_leased.status, 409);
        assert_eq!(can_leased.code.as_deref(), Some("retire_leased"));

        // Once lease expires, Node `done: ["archive"]` STILL blocks cancel (`retire_past_point_of_no_return`).
        std::fs::write(
            tmp.join("vms/vm-node-leased.json"),
            serde_json::to_string(&json!({
                "id": "vm-node-leased",
                "lifecycle": {
                    "state": "retiring",
                    "retire": {
                        "done": ["lock", "drain", "archive"],
                        "lease_owner": "node-green",
                        "lease_until": 1000
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let can_archived = retirer.cancel("vm-node-leased", "op").await;
        assert_eq!(can_archived.status, 409);
        assert_eq!(
            can_archived.code.as_deref(),
            Some("retire_past_point_of_no_return")
        );
        let _ = std::fs::remove_file(tmp.join("vms/vm-node-leased.json"));

        // 2. P1-A: Cancel restores prior `schedule_off` state (false -> cleared, true -> preserved).
        std::fs::write(
            tmp.join("vms/vm-cancel-clean.json"),
            serde_json::to_string(&json!({ "id": "vm-cancel-clean" })).unwrap(),
        )
        .unwrap();
        let b1 = retirer
            .begin("vm-cancel-clean", RetireOptions::default())
            .await;
        assert!(b1.ok);
        assert_eq!(
            retirer.read_vm("vm-cancel-clean").unwrap()["schedule_off"],
            json!(true)
        );
        let c1 = retirer.cancel("vm-cancel-clean", "op").await;
        assert!(c1.ok && c1.status == 200);
        let after_c1 = retirer.read_vm("vm-cancel-clean").unwrap();
        assert!(
            after_c1.get("schedule_off").is_none() || after_c1["schedule_off"] == json!(false),
            "cancel must clear retiring schedule_off when slot was previously schedulable: {after_c1}"
        );

        std::fs::write(
            tmp.join("vms/vm-cancel-was-off.json"),
            serde_json::to_string(&json!({
                "id": "vm-cancel-was-off",
                "schedule_off": true,
                "schedule_off_reason": "manual_maintenance"
            }))
            .unwrap(),
        )
        .unwrap();
        let _ = retirer
            .begin("vm-cancel-was-off", RetireOptions::default())
            .await;
        let c2 = retirer.cancel("vm-cancel-was-off", "op").await;
        assert!(c2.ok);
        let after_c2 = retirer.read_vm("vm-cancel-was-off").unwrap();
        assert_eq!(after_c2["schedule_off"], json!(true));
        assert_eq!(after_c2["schedule_off_reason"], json!("manual_maintenance"));

        // 3. P1-A: Active slot recheck before teardown inside `advance` (even if already `retiring`!).
        std::fs::write(
            tmp.join("vms/vm-active-recheck.json"),
            serde_json::to_string(&json!({
                "id": "vm-active-recheck",
                "lifecycle": {
                    "state": "retiring",
                    "retire": { "done": ["lock", "drain", "archive"] }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let active_blocked = retirer
            .advance("vm-active-recheck", &RetireOptions::default())
            .await;
        assert!(!active_blocked.ok);
        assert_eq!(active_blocked.status, 409);
        assert_eq!(active_blocked.code.as_deref(), Some("active_vm"));
        assert_eq!(rt.teardown_force_seen.lock().len(), 0);

        // 4. P1-I + P2-2: Post-trash PG delete failure persists durable pending file, and next
        // `sweep_in_flight()` finishes 7-table DB delete + cleanup + emits `slot_retired` with
        // retained pre-trash OpenAI provider/email/slot_code (NOT defaulting to anthropic!).
        std::fs::write(
            tmp.join("vms/vm-codex-posttrash.json"),
            serde_json::to_string(&json!({
                "id": "vm-codex-posttrash",
                "platform": "openai",
                "codex_kernel": true,
                "slot_code": "vm-c-42",
                "codex": { "email": "Codex@Example.COM", "account_id": "acc-42" }
            }))
            .unwrap(),
        )
        .unwrap();
        rt.fail_delete_db.store(true, Ordering::Release);
        let r_fail = retirer
            .retire_now(
                "vm-codex-posttrash",
                RetireOptions {
                    actor: "op".into(),
                    source: "api".into(),
                    force: false,
                    skip_drain: true,
                    drain_timeout_sec: 15,
                },
            )
            .await;
        assert!(r_fail.ok && !r_fail.finished);
        assert_eq!(r_fail.code.as_deref(), Some("pg_delete_failed"));
        assert!(
            !tmp.join("vms/vm-codex-posttrash.json").exists(),
            "slot file was already trashed"
        );
        assert!(
            pending_retire_path(&tmp.join("data"), "vm-codex-posttrash").is_file(),
            "durable post-trash pending file must persist when PG delete fails"
        );
        assert_eq!(rt.cleanup_calls.load(Ordering::Acquire), 0);

        // Next leader sweep recovers PG delete + cleanup + removes pending file + attributes OpenAI!
        rt.fail_delete_db.store(false, Ordering::Release);
        let swept = retirer.sweep_in_flight().await;
        assert!(swept >= 1);
        assert!(
            !pending_retire_path(&tmp.join("data"), "vm-codex-posttrash").is_file(),
            "pending file must be cleaned once PG delete succeeds"
        );
        assert_eq!(rt.cleanup_calls.load(Ordering::Acquire), 1);
        let retired_ev = rt
            .events
            .lock()
            .iter()
            .find(|e| {
                e["slotId"] == json!("vm-codex-posttrash")
                    && e["eventType"] == json!("slot_retired")
            })
            .cloned()
            .expect("slot_retired event must be recorded");
        assert_eq!(retired_ev["provider"], json!("openai"));
        assert_eq!(retired_ev["email"], json!("codex@example.com"));
        assert_eq!(retired_ev["slot_code"], json!("vm-c-42"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p1_1_and_p1_9_forced_remote_active_guard_fail_closed_cancel_and_post_trash_safety() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-retire-r3-{}-{}",
            std::process::id(),
            crate::jscompat_local::now_ms()
        ));
        let _ = std::fs::create_dir_all(tmp.join("vms"));
        let _ = std::fs::create_dir_all(tmp.join("data"));

        let lc =
            crate::handlers::slots::credw::refresh::admin_refresh_tests::stub_lifecycle_for_test(
                &tmp,
            );
        let rt = Arc::new(StubRetireRuntime::new(
            tmp.clone(),
            tmp.join("data"),
            Some("vm-remote-active".into()),
        ));
        let retirer = Arc::new(SlotRetirer::new(lc.clone(), rt.clone()));

        // Another slot exists so active_vm guard applies.
        std::fs::write(
            tmp.join("vms/vm-other.json"),
            serde_json::to_string(&json!({ "id": "vm-other" })).unwrap(),
        )
        .unwrap();

        // 1. P1-1: Forced remote active slot MUST be blocked with 409 active_vm in BOTH begin and advance!
        std::fs::write(
            tmp.join("vms/vm-remote-active.json"),
            serde_json::to_string(&json!({
                "id": "vm-remote-active",
                "node_id": "node-remote-1",
                "runtime_type": "remote"
            }))
            .unwrap(),
        )
        .unwrap();
        let forced_begin = retirer
            .begin(
                "vm-remote-active",
                RetireOptions {
                    actor: "op".into(),
                    source: "api".into(),
                    force: true,
                    skip_drain: true,
                    drain_timeout_sec: 15,
                },
            )
            .await;
        assert!(!forced_begin.ok);
        assert_eq!(forced_begin.status, 409);
        assert_eq!(forced_begin.code.as_deref(), Some("active_vm"));

        // Even if already marked `retiring` with `force: true`, `advance` MUST still reject 409 active_vm!
        std::fs::write(
            tmp.join("vms/vm-remote-active.json"),
            serde_json::to_string(&json!({
                "id": "vm-remote-active",
                "node_id": "node-remote-1",
                "runtime_type": "remote",
                "lifecycle": {
                    "state": "retiring",
                    "retire": {
                        "run_id": "run-force-1",
                        "force": true,
                        "opts": { "force": true, "skip_drain": true, "drain_timeout_sec": 15 },
                        "done": ["lock", "drain", "archive"]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let forced_adv = retirer
            .advance("vm-remote-active", &RetireOptions::default())
            .await;
        assert!(!forced_adv.ok);
        assert_eq!(forced_adv.status, 409);
        assert_eq!(forced_adv.code.as_deref(), Some("active_vm"));
        assert_eq!(rt.teardown_force_seen.lock().len(), 0);

        // 2. P1-1: Failed cancel persistence MUST NOT return 200 (must return 500 cancel_persist_failed).
        std::fs::write(
            tmp.join("vms/vm-cancel-fail.json"),
            serde_json::to_string(&json!({
                "id": "vm-cancel-fail",
                "lifecycle": {
                    "state": "retiring",
                    "retire": { "done": ["lock"] }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        // P2-2: Inject patch persistence failure directly (works identically under root & non-root!)
        // so we prove `cancel` returns 500 `cancel_persist_failed` (never 200!).
        retirer.fail_next_patch.store(true, Ordering::Release);
        let cancel_err = retirer.cancel("vm-cancel-fail", "op").await;
        assert!(
            !cancel_err.ok,
            "failed cancel persistence must not return ok=true: {cancel_err:?}"
        );
        assert_eq!(cancel_err.status, 500);
        assert_eq!(cancel_err.code.as_deref(), Some("cancel_persist_failed"));
        let _ = std::fs::remove_file(tmp.join("vms/vm-cancel-fail.json"));

        // 3. P1-9 / P1-H: Overlapping operation on the SHARED SlotLifecycle executor holds the
        // per-slot executor while sweep waits -> sweep re-reads intent inside the shared executor
        // and skips cleanly once intent was already consumed.
        let overlap_id = "vm-overlap-1";
        save_pending_post_trash(
            &tmp.join("data"),
            overlap_id,
            &json!({ "id": overlap_id, "lifecycle": { "retire": { "run_id": "run-ov-1" } } }),
            "op",
            "api",
            "run-ov-1",
            crate::jscompat_local::now_ms(),
        )
        .unwrap();
        let intent_path = pending_retire_path(&tmp.join("data"), overlap_id);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let lc_hold = lc.clone();
        let hold_task = tokio::spawn(async move {
            let _ = lc_hold
                .run_exclusive_op(overlap_id, || async move {
                    let _ = entered_tx.send(());
                    let _ = release_rx.await;
                })
                .await;
        });
        entered_rx.await.unwrap();
        let r_clone = Arc::clone(&retirer);
        let p_clone = intent_path.clone();
        let sweep_task =
            tokio::spawn(async move { r_clone.finish_pending_post_trash(&p_clone).await });
        tokio::task::yield_now().await;
        assert!(
            !sweep_task.is_finished(),
            "post-trash sweep MUST block on shared SlotLifecycle executor"
        );
        // Overlapping retire finished and deleted the intent before releasing shared executor.
        remove_pending_post_trash(&tmp.join("data"), overlap_id);
        let _ = release_tx.send(());
        hold_task.await.unwrap();
        assert!(
            !sweep_task.await.unwrap(),
            "sweep must skip cleanly when intent was already consumed before slot lock acquired"
        );
        assert_eq!(rt.delete_db_calls.load(Ordering::Acquire), 0);
        assert_eq!(rt.cleanup_calls.load(Ordering::Acquire), 0);

        // 4. P1-9: Malformed/unreadable replacement `vms/<id>.json` MUST block stale post-trash cleanup!
        let repl_id = "vm-corrupt-repl";
        save_pending_post_trash(
            &tmp.join("data"),
            repl_id,
            &json!({ "id": repl_id, "platform": "openai", "lifecycle": { "retire": { "run_id": "run-old-1" } } }),
            "op",
            "api",
            "run-old-1",
            crate::jscompat_local::now_ms(),
        )
        .unwrap();
        std::fs::write(tmp.join(format!("vms/{repl_id}.json")), b"{corrupt json").unwrap();
        let ran = retirer
            .finish_pending_post_trash(&pending_retire_path(&tmp.join("data"), repl_id))
            .await;
        assert!(
            !ran,
            "malformed replacement VM file must abort stale post-trash cleanup fail-closed"
        );
        assert_eq!(rt.delete_db_calls.load(Ordering::Acquire), 0);
        assert_eq!(rt.cleanup_calls.load(Ordering::Acquire), 0);

        // 5. P1-H: Ambiguous post-trash error (trash committed on disk, then read/sync error)
        // MUST preserve durable pending intent so `sweep_in_flight` completes 7-table DB delete!
        let amb_id = "vm-ambiguous-trash";
        std::fs::write(
            tmp.join(format!("vms/{amb_id}.json")),
            serde_json::to_string(&json!({
                "id": amb_id,
                "platform": "openai",
                "claude": { "email": "amb@example.com", "authenticated": true }
            }))
            .unwrap(),
        )
        .unwrap();
        rt.ambiguous_trash_err.store(true, Ordering::Release);
        let amb_res = retirer
            .retire_now(
                amb_id,
                RetireOptions {
                    actor: "op".into(),
                    source: "api".into(),
                    force: false,
                    skip_drain: true,
                    drain_timeout_sec: 10,
                },
            )
            .await;
        rt.ambiguous_trash_err.store(false, Ordering::Release);
        assert!(!amb_res.finished);
        assert_eq!(amb_res.code.as_deref(), Some("slot_files_remove_failed"));
        assert!(
            !tmp.join(format!("vms/{amb_id}.json")).exists(),
            "trash committed and removed VM file"
        );
        assert!(
            pending_retire_path(&tmp.join("data"), amb_id).is_file(),
            "P1-H: ambiguous post-trash error MUST preserve durable pending cleanup intent"
        );
        assert_eq!(rt.delete_db_calls.load(Ordering::Acquire), 0);
        // Now sweep runs and finishes full PG delete + cleanup + clears pending intent!
        let swept = retirer.sweep_in_flight().await;
        assert!(swept >= 1);
        assert_eq!(rt.delete_db_calls.load(Ordering::Acquire), 1);
        assert_eq!(rt.cleanup_calls.load(Ordering::Acquire), 1);
        assert!(
            !pending_retire_path(&tmp.join("data"), amb_id).is_file(),
            "pending intent removed after sweep finishes DB delete"
        );

        // 6. P1-A: Forced remote teardown writes `deferred_remote` B4 marker into `<archive_dir>/record.json`!
        let b4_id = "vm-remote-deferred-1";
        std::fs::write(
            tmp.join(format!("vms/{b4_id}.json")),
            serde_json::to_string(&json!({
                "id": b4_id,
                "node_id": "node-offline-1",
                "runtime_type": "remote",
                "container_id": "ctr-orig-123",
                "created_at": 1700000000000i64,
                "claude": { "email": "b4@example.com", "authenticated": true }
            }))
            .unwrap(),
        )
        .unwrap();
        *rt.deferred_remote_node.lock() = Some("node-offline-1".into());
        let b4_res = retirer
            .retire_now(
                b4_id,
                RetireOptions {
                    actor: "op".into(),
                    source: "api".into(),
                    force: true,
                    skip_drain: true,
                    drain_timeout_sec: 10,
                },
            )
            .await;
        *rt.deferred_remote_node.lock() = None;
        assert!(
            b4_res.ok && b4_res.finished,
            "b4 retire should finish: {b4_res:?}"
        );
        let arch_root = crate::slot_archive::slot_archive_root(&tmp.join("data"));
        let deferred = crate::slot_archive::list_deferred_remote_records(&arch_root);
        let found = deferred
            .iter()
            .find(|r| r.get("id").and_then(Value::as_str) == Some(b4_id))
            .expect(
                "P1-A: forced remote teardown must persist B4 deferred_remote marker in archive",
            );
        assert_eq!(found["node_id"], json!("node-offline-1"));
        let arch_dir = PathBuf::from(found["archive_dir"].as_str().unwrap());
        let rec_doc: Value =
            serde_json::from_str(&std::fs::read_to_string(arch_dir.join("record.json")).unwrap())
                .unwrap();
        assert_eq!(
            rec_doc["deferred_remote"]["container_id"],
            json!("ctr-orig-123")
        );
        // P1-C: mark_deferred_remote_cleared propagates persistence failure on missing/corrupt dir.
        assert!(
            crate::slot_archive::mark_deferred_remote_cleared(
                &tmp.join("data/nonexistent-archive"),
                crate::jscompat_local::now_ms(),
            )
            .is_err()
        );

        // 7. P1-1 (P1-A, Round 7):
        // (a) Reusing slot A's archive directory for slot B MUST be rejected BEFORE teardown/write,
        //     leaving slot A's archive `record.json` byte-for-byte unchanged!
        // (b) Using slot B's own valid archive with a failed VM patch halts fail-closed without
        //     marking destroy_and_release done or trashing slot B, AND slot A's archive stays untouched!
        let slot_a_record_before = std::fs::read_to_string(arch_dir.join("record.json")).unwrap();
        let b4_fail_id = "vm-remote-deferred-patch-fail";
        std::fs::write(
            tmp.join(format!("vms/{b4_fail_id}.json")),
            serde_json::to_string(&json!({
                "id": b4_fail_id,
                "node_id": "node-offline-2",
                "runtime_type": "remote",
                "container_id": "ctr-fail-999",
                "lifecycle": {
                    "state": "retiring",
                    "retire": {
                        "run_id": "run-b4-fail",
                        "force": true,
                        "opts": { "force": true, "skip_drain": true, "drain_timeout_sec": 10 },
                        "done": ["lock", "drain", "archive"],
                        "steps": {
                            "lock": { "ok": true },
                            "drain": { "ok": true },
                            "archive": { "ok": true, "dir": arch_dir.display().to_string() }
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        *rt.deferred_remote_node.lock() = Some("node-offline-2".into());
        let cross_slot_res = retirer
            .advance(
                b4_fail_id,
                &RetireOptions {
                    force: true,
                    skip_drain: true,
                    ..Default::default()
                },
            )
            .await;
        assert!(
            !cross_slot_res.finished,
            "slot B pointing at slot A's archive must fail closed"
        );
        assert_eq!(
            cross_slot_res.code.as_deref(),
            Some("archive_missing_before_teardown")
        );
        assert_eq!(
            std::fs::read_to_string(arch_dir.join("record.json")).unwrap(),
            slot_a_record_before,
            "P1-1 (Round 7): slot B must NEVER mutate slot A's archive!"
        );

        // Give slot B its OWN valid archive matching `slot_id = b4_fail_id` + `run_id = run-b4-fail`
        // + valid `credential.pkg.json`, then inject VM patch failure.
        let b4_own_arch = crate::slot_archive::archive_slot_from_package(
            &tmp.join("data"),
            &json!({ "id": b4_fail_id, "node_id": "node-offline-2", "runtime_type": "remote" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": b4_fail_id } }),
            None,
            &json!({ "run_id": "run-b4-fail", "actor": "op", "source": "api" }),
            false,
            crate::jscompat_local::now_ms(),
        )
        .unwrap();
        std::fs::write(
            tmp.join(format!("vms/{b4_fail_id}.json")),
            serde_json::to_string(&json!({
                "id": b4_fail_id,
                "node_id": "node-offline-2",
                "runtime_type": "remote",
                "container_id": "ctr-fail-999",
                "lifecycle": {
                    "state": "retiring",
                    "retire": {
                        "run_id": "run-b4-fail",
                        "force": true,
                        "opts": { "force": true, "skip_drain": true, "drain_timeout_sec": 10 },
                        "done": ["lock", "drain", "archive"],
                        "steps": {
                            "lock": { "ok": true },
                            "drain": { "ok": true },
                            "archive": { "ok": true, "dir": b4_own_arch.dir.display().to_string() }
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        retirer.fail_next_patch.store(true, Ordering::Release);
        let b4_fail_res = retirer
            .advance(
                b4_fail_id,
                &RetireOptions {
                    force: true,
                    skip_drain: true,
                    ..Default::default()
                },
            )
            .await;
        *rt.deferred_remote_node.lock() = None;
        assert!(
            !b4_fail_res.finished,
            "P1-1: failed B4 marker patch must NOT finish retirement: {b4_fail_res:?}"
        );
        assert_eq!(
            b4_fail_res.code.as_deref(),
            Some("deferred_remote_persist_failed")
        );
        assert!(
            tmp.join(format!("vms/{b4_fail_id}.json")).exists(),
            "P1-1: failed B4 marker patch must NOT trash the live slot record"
        );
        assert_eq!(
            std::fs::read_to_string(arch_dir.join("record.json")).unwrap(),
            slot_a_record_before,
            "slot A's archive must remain completely unchanged"
        );
        let still_live = retirer.read_vm(b4_fail_id).unwrap();
        assert!(
            !step_is_done(&still_live, "destroy_and_release"),
            "P1-1: destroy_and_release must NOT be marked done when B4 marker patch failed"
        );

        // 8. P1-1 (Round 6): Resuming a forced remote retirement with Node-format
        // `done: ["lock","drain","archive","destroy"]` and missing archive OR missing B4 marker
        // MUST fail closed BEFORE proxy release or trash!
        let r6_no_arch_id = "vm-remote-resume-no-archive";
        std::fs::write(
            tmp.join(format!("vms/{r6_no_arch_id}.json")),
            serde_json::to_string(&json!({
                "id": r6_no_arch_id,
                "node_id": "node-offline-3",
                "runtime_type": "remote",
                "lifecycle": {
                    "state": "retiring",
                    "retire": {
                        "run_id": "run-r6-no-arch",
                        "force": true,
                        "opts": { "force": true, "skip_drain": true, "drain_timeout_sec": 10 },
                        "done": ["lock", "drain", "archive", "destroy"]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let release_before = rt.release_calls.lock().len();
        let no_arch_res = retirer
            .advance(
                r6_no_arch_id,
                &RetireOptions {
                    force: true,
                    skip_drain: true,
                    ..Default::default()
                },
            )
            .await;
        assert!(!no_arch_res.finished, "missing archive must fail closed");
        assert_eq!(
            no_arch_res.code.as_deref(),
            Some("archive_missing_before_teardown")
        );
        assert_eq!(
            rt.release_calls.lock().len(),
            release_before,
            "missing archive must fail closed BEFORE proxy release"
        );
        assert!(
            tmp.join(format!("vms/{r6_no_arch_id}.json")).exists(),
            "missing archive must NOT trash live slot record"
        );

        // Now give it a valid archive directory (with proper slot_id, package, and timestamp)
        // WITHOUT any pending `deferred_remote` B4 marker AND without positive teardown
        // confirmation (even with `ok: true, teardown: {}`!) — must STILL fail closed!
        let r6_no_b4_id = "vm-remote-resume-no-b4";
        let valid_arch_no_b4 = crate::slot_archive::archive_slot_from_package(
            &tmp.join("data"),
            &json!({ "id": r6_no_b4_id, "node_id": "node-offline-3", "runtime_type": "remote" }),
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": r6_no_b4_id } }),
            None,
            &json!({ "run_id": "run-r6-no-b4", "actor": "op", "source": "api" }),
            false,
            crate::jscompat_local::now_ms(),
        )
        .unwrap();
        // Write an ALREADY CLEARED marker into the archive — cleared markers MUST be rejected too!
        crate::slot_archive::update_slot_archive_record(
            &valid_arch_no_b4.dir,
            None,
            Some(&json!({
                "node_id": "node-offline-3",
                "run_id": "run-r6-no-b4",
                "cleared_at": "2026-01-01T00:00:00Z",
            })),
        )
        .unwrap();
        std::fs::write(
            tmp.join(format!("vms/{r6_no_b4_id}.json")),
            serde_json::to_string(&json!({
                "id": r6_no_b4_id,
                "node_id": "node-offline-3",
                "runtime_type": "remote",
                "lifecycle": {
                    "state": "retiring",
                    "retire": {
                        "run_id": "run-r6-no-b4",
                        "force": true,
                        "opts": { "force": true, "skip_drain": true, "drain_timeout_sec": 10 },
                        "done": ["lock", "drain", "archive", "destroy"],
                        "steps": {
                            "destroy_and_release": { "ok": true, "teardown": {} }
                        },
                        "archive": { "dir": valid_arch_no_b4.dir.display().to_string() }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let release_before_b4 = rt.release_calls.lock().len();
        let no_b4_res = retirer
            .advance(
                r6_no_b4_id,
                &RetireOptions {
                    force: true,
                    skip_drain: true,
                    ..Default::default()
                },
            )
            .await;
        assert!(
            !no_b4_res.finished,
            "forced remote resume with empty teardown={{}} and cleared marker must fail closed"
        );
        assert_eq!(
            no_b4_res.code.as_deref(),
            Some("forced_remote_b4_marker_unverified")
        );
        assert_eq!(
            rt.release_calls.lock().len(),
            release_before_b4,
            "missing pending B4 marker must fail closed BEFORE proxy release"
        );
        assert!(
            tmp.join(format!("vms/{r6_no_b4_id}.json")).exists(),
            "missing pending B4 marker must NOT trash live slot record"
        );

        // Round 8 P1-1 & P1-7 (N3):
        // (a) Same-ID stale archive with old timestamp, `{}` package, missing `run_id`, and
        // missing `package_sha256` MUST be rejected when VM specifies a new run & package hash,
        // AND verification failure MUST preserve `steps.archive.dir` / `steps.archive.sha256`!
        let r8_stale_id = "vm-r8-stale-archive";
        let stale_dir = tmp.join("data/retired-slots/2020-01-01_vm-r8-stale-archive");
        std::fs::create_dir_all(&stale_dir).unwrap();
        std::fs::write(stale_dir.join("credential.pkg.json"), b"{}").unwrap();
        std::fs::write(
            stale_dir.join("record.json"),
            serde_json::to_string(&json!({
                "slot_id": r8_stale_id,
                "retired_at_ms": 1_577_836_800_000i64,
                "deferred_remote": { "node_id": "node-offline-8" }
            }))
            .unwrap(),
        )
        .unwrap();
        let expected_step_sha = "deadbeef".repeat(8);
        std::fs::write(
            tmp.join(format!("vms/{r8_stale_id}.json")),
            serde_json::to_string(&json!({
                "id": r8_stale_id,
                "node_id": "node-offline-8",
                "runtime_type": "remote",
                "lifecycle": {
                    "state": "retiring",
                    "retire": {
                        "run_id": "run-r8-new",
                        "started_at": "2026-01-01T12:00:00Z",
                        "force": true,
                        "opts": { "force": true, "skip_drain": true, "drain_timeout_sec": 10 },
                        "done": ["lock", "drain", "archive", "destroy"],
                        "steps": {
                            "archive": {
                                "ok": true,
                                "dir": stale_dir.display().to_string(),
                                "sha256": expected_step_sha
                            },
                            "destroy_and_release": {
                                "ok": true,
                                "teardown": { "ok": true, "action": "removed", "teardownConfirmed": false }
                            }
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        // (b) Explicit negative `teardownConfirmed: false` takes strict precedence over `ok:true, action:"removed"`!
        let r8_vm_val: Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.join(format!("vms/{r8_stale_id}.json"))).unwrap(),
        )
        .unwrap();
        assert!(
            !teardown_confirmed_non_deferred(&r8_vm_val),
            "P1-1: explicit teardownConfirmed:false must override ok:true+action:removed"
        );
        // Node-only marker without `run_id` is rejected when VM specifies `run_id`!
        assert!(
            valid_pending_deferred_remote_marker(
                &json!({ "node_id": "node-offline-8" }),
                Some("node-offline-8"),
                Some("run-r8-new")
            )
            .is_none(),
            "P1-1: node-only marker missing expected run_id must be rejected"
        );
        let stale_res = retirer
            .advance(
                r8_stale_id,
                &RetireOptions {
                    force: true,
                    skip_drain: true,
                    ..Default::default()
                },
            )
            .await;
        assert!(!stale_res.finished);
        assert_eq!(
            stale_res.code.as_deref(),
            Some("archive_missing_before_teardown")
        );
        // Verify `steps.archive.dir` and `steps.archive.sha256` were PRESERVED on failure!
        let after_stale_vm: Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.join(format!("vms/{r8_stale_id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(
            after_stale_vm.pointer("/lifecycle/retire/steps/archive/dir"),
            Some(&json!(stale_dir.display().to_string())),
            "P1-1: steps.archive.dir must be preserved on verification failure"
        );
        assert_eq!(
            after_stale_vm.pointer("/lifecycle/retire/steps/archive/sha256"),
            Some(&json!(expected_step_sha)),
            "P1-1: steps.archive.sha256 must be preserved on verification failure"
        );

        // (c) P1-7 (N3): Resumed B4 marker reconstruction with nested `runtime.container_id`,
        // explicit JSON `null` top-level `container_id` / `slot_generation`, and `created_at`
        // extracts exact non-null identities without null masking!
        let r8_n3_vm = json!({
            "id": "vm-r8-n3",
            "node_id": "node-offline-n3",
            "container_id": null,
            "slot_generation": null,
            "created_at": "2026-01-01T10:00:00Z",
            "runtime": { "container_id": "ctr-nested-n3-abc" },
            "lifecycle": {
                "state": "retiring",
                "retire": { "run_id": "run-r8-n3" }
            }
        });
        let node_obj = json!({ "id": "node-offline-n3", "state": "offline" })
            .as_object()
            .unwrap()
            .clone();
        let built = build_deferred_remote_marker(
            &r8_n3_vm,
            &node_obj,
            Some("node-offline-n3"),
            1_767_264_000_000,
        )
        .expect("N3 marker must build");
        assert_eq!(built["container_id"], json!("ctr-nested-n3-abc"));
        assert_eq!(built["slot_generation"], json!("2026-01-01T10:00:00Z"));
        assert_eq!(built["slot_created_at"], json!("2026-01-01T10:00:00Z"));
        assert_eq!(built["run_id"], json!("run-r8-n3"));

        // (d) Round 9 P1-1: Sparse legacy retiring row (`done=["lock","drain","archive","destroy"]`
        // with ONLY `archive.dir` and NO `run_id`, `started_at`, or `sha256`) paired with an old
        // same-ID archive (`retired_at_ms = 1`, non-empty unrelated package, node-only marker)
        // MUST be rejected/deferred instead of swept!
        let r9_sparse_id = "vm-r9-sparse-legacy";
        let r9_old_dir = tmp.join("data/retired-slots/1970-01-01/vm-r9-sparse-legacy-1");
        std::fs::create_dir_all(&r9_old_dir).unwrap();
        let unrelated_pkg = br#"{"unrelated":"data"}"#;
        let unrelated_sha = {
            use sha2::{Digest, Sha256};
            format!("{:x}", Sha256::digest(unrelated_pkg))
        };
        std::fs::write(r9_old_dir.join("credential.pkg.json"), unrelated_pkg).unwrap();
        std::fs::write(
            r9_old_dir.join("record.json"),
            serde_json::to_string(&json!({
                "slot_id": r9_sparse_id,
                "retired_at_ms": 1i64,
                "package_sha256": unrelated_sha,
                "deferred_remote": { "node_id": "node-offline-9" }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            tmp.join(format!("vms/{r9_sparse_id}.json")),
            serde_json::to_string(&json!({
                "id": r9_sparse_id,
                "node_id": "node-offline-9",
                "runtime_type": "remote",
                "lifecycle": {
                    "state": "retiring",
                    "retire": {
                        "force": true,
                        "opts": { "force": true, "skip_drain": true, "drain_timeout_sec": 10 },
                        "done": ["lock", "drain", "archive", "destroy"],
                        "archive": { "dir": r9_old_dir.display().to_string() }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let rel_before_r9 = rt.release_calls.lock().len();
        let r9_res = retirer
            .advance(
                r9_sparse_id,
                &RetireOptions {
                    force: true,
                    skip_drain: true,
                    ..Default::default()
                },
            )
            .await;
        assert!(
            !r9_res.finished,
            "Round 9 P1-1: sparse legacy retiring row without affirmative identity must be deferred"
        );
        assert_eq!(
            r9_res.code.as_deref(),
            Some("archive_missing_before_teardown")
        );
        assert_eq!(rt.release_calls.lock().len(), rel_before_r9);
        assert!(
            tmp.join(format!("vms/{r9_sparse_id}.json")).exists(),
            "Round 9 P1-1: live slot must NOT be swept on sparse unverified archive"
        );
        // Even with a valid portable package & sha256, sparse legacy row lacking run/start/step-sha
        // STILL defers fail-closed (`archive_missing_affirmative_retire_identity`)!
        let valid_pkg = serde_json::to_vec(
            &json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": r9_sparse_id } }),
        )
        .unwrap();
        let valid_sha = {
            use sha2::{Digest, Sha256};
            format!("{:x}", Sha256::digest(&valid_pkg))
        };
        std::fs::write(r9_old_dir.join("credential.pkg.json"), &valid_pkg).unwrap();
        std::fs::write(
            r9_old_dir.join("record.json"),
            serde_json::to_string(&json!({
                "slot_id": r9_sparse_id,
                "retired_at_ms": 1i64,
                "package_sha256": valid_sha,
                "deferred_remote": { "node_id": "node-offline-9" }
            }))
            .unwrap(),
        )
        .unwrap();
        let r9_res2 = retirer
            .advance(
                r9_sparse_id,
                &RetireOptions {
                    force: true,
                    skip_drain: true,
                    ..Default::default()
                },
            )
            .await;
        assert!(!r9_res2.finished);
        assert!(
            r9_res2
                .error
                .as_deref()
                .is_some_and(|e| e.contains("archive_missing_affirmative_retire_identity")),
            "Round 9 P1-1: sparse row must fail closed with archive_missing_affirmative_retire_identity, got: {r9_res2:?}"
        );
        assert!(tmp.join(format!("vms/{r9_sparse_id}.json")).exists());

        // (e) Round 10 P1-1: With matching retirement run AND matching package digest:
        // (1) `{"type":"vm2api-vm-package","version":2}` (missing `vm` object) -> rejected!
        // (2) typed package with conflicting `vm.id` -> rejected!
        // (3) valid portable package with omitted `vm.id` -> accepted!
        let r10_id = "vm-r10-pkg-struct";
        let r10_dir = tmp.join("data/retired-slots/2026-01-01/vm-r10-pkg-struct-1767264000000");
        std::fs::create_dir_all(&r10_dir).unwrap();
        let make_vm_and_record = |pkg_val: &Value| -> (Value, String) {
            let pkg_bytes = serde_json::to_vec(pkg_val).unwrap();
            let sha = {
                use sha2::{Digest, Sha256};
                format!("{:x}", Sha256::digest(&pkg_bytes))
            };
            std::fs::write(r10_dir.join("credential.pkg.json"), &pkg_bytes).unwrap();
            std::fs::write(
                r10_dir.join("record.json"),
                serde_json::to_string(&json!({
                    "slot_id": r10_id,
                    "retired_at_ms": 1_767_264_000_000i64,
                    "package_sha256": sha,
                    "retire": { "run_id": "run-r10-pkg" }
                }))
                .unwrap(),
            )
            .unwrap();
            let vm = json!({
                "id": r10_id,
                "lifecycle": {
                    "state": "retiring",
                    "retire": {
                        "run_id": "run-r10-pkg",
                        "steps": {
                            "archive": {
                                "ok": true,
                                "dir": r10_dir.display().to_string(),
                                "sha256": sha
                            }
                        }
                    }
                }
            });
            (vm, sha)
        };
        let (vm_no_vm_obj, _) =
            make_vm_and_record(&json!({ "type": "vm2api-vm-package", "version": 2 }));
        assert!(
            verified_archive_dir(r10_id, &vm_no_vm_obj)
                .unwrap_err()
                .contains("missing JSON object `vm`"),
            "Round 10 P1-1: type-only package missing `vm` object must be rejected even with matching digest & run"
        );
        let (vm_conflict_id, _) = make_vm_and_record(&json!({
            "type": "vm2api-vm-package",
            "version": 2,
            "vm": { "id": "vm-other-slot" }
        }));
        assert!(
            verified_archive_dir(r10_id, &vm_conflict_id)
                .unwrap_err()
                .contains("archive_package_vm_id_mismatch"),
            "Round 10 P1-1: typed package with conflicting vm.id must be rejected"
        );
        let (vm_omitted_id, _) = make_vm_and_record(&json!({
            "type": "vm2api-vm-package",
            "version": 2,
            "vm": { "name": "portable-exported-without-id" }
        }));
        assert!(
            verified_archive_dir(r10_id, &vm_omitted_id).is_ok(),
            "Round 10 P1-1: valid portable package with omitted vm.id must succeed"
        );

        // (f) Round 11 P1-1: Exact `type` (no trimming) and strict explicit `vm.id` check (reject
        // non-string, null, and whitespace `vm.id`) with matching run & digest, asserting zero teardown!
        let teardown_before_r11 = rt.teardown_force_seen.lock().len();
        for (label, bad_pkg, expected_err) in [
            (
                "trailing-space type",
                json!({ "type": "vm2api-vm-package ", "version": 2, "vm": {} }),
                "archive_unverified_package",
            ),
            (
                "non-string vm.id",
                json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": 42 } }),
                "archive_package_vm_id_invalid",
            ),
            (
                "null vm.id",
                json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": null } }),
                "archive_package_vm_id_invalid",
            ),
            (
                "blank vm.id",
                json!({ "type": "vm2api-vm-package", "version": 2, "vm": { "id": " " } }),
                "archive_package_vm_id_mismatch",
            ),
        ] {
            let (vm_bad, _) = make_vm_and_record(&bad_pkg);
            let err = verified_archive_dir(r10_id, &vm_bad).unwrap_err();
            assert!(
                err.contains(expected_err),
                "Round 11 P1-1 ({label}): expected {expected_err}, got {err}"
            );
            std::fs::write(
                tmp.join(format!("vms/{r10_id}.json")),
                serde_json::to_string(&vm_bad).unwrap(),
            )
            .unwrap();
            let res = retirer
                .advance(
                    r10_id,
                    &RetireOptions {
                        force: false,
                        skip_drain: true,
                        ..Default::default()
                    },
                )
                .await;
            assert!(
                !res.finished && res.code.as_deref() == Some("archive_missing_before_teardown"),
                "Round 11 P1-1 ({label}): advance must refuse teardown, got {res:?}"
            );
        }
        assert_eq!(
            rt.teardown_force_seen.lock().len(),
            teardown_before_r11,
            "Round 11 P1-1: invalid package type/vm.id must perform ZERO teardown"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
