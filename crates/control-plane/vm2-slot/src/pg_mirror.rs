//! The PG `vms` mirror of slot records (vm/vm-db-sync.mjs write-through and
//! `removeVmFromDb`; row shape `buildSafeVmRowParams`, db/repos/vms-repo.mjs:88).
//!
//! * [`safe_vm_row`] builds the row Node writes for a record (no token ever
//!   reaches a column or `vm_json`; presence flags only), byte-identical
//!   `vm_json` (`JSON.stringify(safeVm)`) — golden-tested;
//! * [`PgVmMirror`] upserts rows and deletes them. A delete that fails is put
//!   into a **persistent** queue (`data/run/vm-pg-pending-deletes.json`) and
//!   retried by [`PgVmMirror::retry_pending`]; Node keeps that queue in memory
//!   only, so a crash between "file deleted" and "row deleted" resurrected the
//!   slot on the next reconcile (DIFFERENCES.md S6-2). The startup reconcile
//!   (S1) must skip ids in [`PgVmMirror::pending_deletes`].
//!
//! Encryption of `vm_json` (`maybeEncrypt`, `enc:v1`) is the store's
//! `SecretBox`; it is injected as [`VmJsonSealer`] so this crate does not
//! depend on vm2-store.
//!
//! H11 write-through ([`PgVmMirror::start_write_through`]): Node's `initVmDbSync` installs
//! `setVmWriteHook` so **every** `vms/<id>.json` write is queued for a PG upsert
//! (`syncVmFile` → `_pgPendingVms` → `flushVmDbSyncAsync`, vm-db-sync.mjs:328-388, :227-311) and each
//! flush ends with `notifyDbTablesMutated(['vms'])`. The hook only snapshots the written record into
//! a per-id queue (no I/O besides one `stat`, no vm.json access) and wakes one flusher task; the
//! flusher and [`PgVmMirror`]'s row delete share one async lock, and a delete drops the id's queued
//! upsert (`removeVmFromDb`: `_pgPendingVms.delete(key)`), so a late flush never brings a deleted
//! slot's row back.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use deadpool_postgres::Pool;

use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue};
use crate::kind::is_codex_vm;
use crate::lifecycle::BoxFut;
use crate::util::{Clock, iso_from_ms};

const SENSITIVE_KEYS: [&str; 10] = [
    "access_token",
    "refresh_token",
    "session_key",
    "accessToken",
    "refreshToken",
    "sessionKey",
    "id_token",
    "idToken",
    "api_key",
    "apiKey",
];

/// One `vms` row (`buildSafeVmRowParams`).
#[derive(Clone, Debug, PartialEq)]
pub struct VmRow {
    pub id: String,
    pub name: Option<String>,
    pub status: Option<String>,
    pub schedulable: i32,
    pub email: Option<String>,
    pub account_uuid: Option<String>,
    pub org_uuid: Option<String>,
    pub oauth_expires_at: Option<String>,
    pub oauth_source: Option<String>,
    pub proxy_id: Option<String>,
    pub claude_code_version: Option<String>,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub owner_user_id: Option<String>,
    pub origin: String,
    pub vm_json: String,
    pub encrypted: i32,
    pub file_mtime_ms: Option<i64>,
    pub synced_at: String,
    pub created_at: String,
    pub updated_at: String,
    pub prompt_mask_override: Option<String>,
}

/// `maybeEncrypt` of the store (`None` = encryption off).
pub trait VmJsonSealer: Send + Sync {
    fn seal(&self, plain: &str) -> Option<String>;
    /// `maybeDecrypt` of a stored `vm_json` (`None` = cannot open it; such a
    /// row is not rebuilt, like Node's `_decode` returning `vm: null`).
    fn open(&self, stored: &str) -> Option<String> {
        (!stored.starts_with("enc:")).then(|| stored.to_string())
    }
}

/// One `vms` row as the startup reconcile reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredRow {
    pub id: String,
    /// `Number(file_mtime_ms) || 0`.
    pub file_mtime_ms: f64,
    /// Decoded `vm_json` (`None` when it does not decode to an object).
    pub vm: Option<JsObject>,
}

/// What the startup reconcile does (`reconcileVms`, vm-db-sync.mjs:455).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReconcilePlan {
    /// Records whose file is newer than the row (or have no row): upsert from file.
    pub upsert: Vec<String>,
    /// Rows without a file: rebuild `vms/<id>.json` from `vm_json`.
    pub rebuild: Vec<String>,
    /// Ids with a queued PG delete: neither upserted nor rebuilt (Rust only —
    /// Node's queue lives in memory and is gone after a restart, S6-2).
    pub skipped_pending: Vec<String>,
    /// Files under `vms/` that are not slots (active.json is never listed;
    /// id ≠ file name, unreadable, no id — S6-11).
    pub skipped_files: Vec<crate::vm_file::SkippedRecord>,
}

/// The reconcile decision of `reconcileVms` over a scan of `vms/` (only real
/// slot records: [`crate::vm_file::scan_vm_records`]) with each file's
/// `mtimeMs`, the rows of `vms`, and the persistent pending-delete queue.
pub fn plan_startup_reconcile(
    files: &[(String, f64)],
    skipped_files: Vec<crate::vm_file::SkippedRecord>,
    rows: &[StoredRow],
    pending: &[String],
) -> ReconcilePlan {
    let mut plan = ReconcilePlan {
        skipped_files,
        ..ReconcilePlan::default()
    };
    let mut seen = std::collections::BTreeSet::new();
    for (id, mtime) in files {
        seen.insert(id.clone());
        if pending.contains(id) {
            plan.skipped_pending.push(id.clone());
            continue;
        }
        let floor = mtime.floor();
        match rows.iter().find(|r| &r.id == id) {
            Some(r) if r.file_mtime_ms >= floor => {}
            _ => plan.upsert.push(id.clone()),
        }
    }
    for r in rows {
        if r.vm.is_none() || seen.contains(&r.id) {
            continue;
        }
        if pending.contains(&r.id) {
            plan.skipped_pending.push(r.id.clone());
            continue;
        }
        plan.rebuild.push(r.id.clone());
    }
    plan
}

/// Outcome of [`PgVmMirror::reconcile_startup`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReconcileReport {
    pub plan: ReconcilePlan,
    pub upserted: usize,
    pub rebuilt: usize,
    pub failures: usize,
    /// Queued deletes still pending after the retry at the end.
    pub still_pending: Vec<String>,
}

fn truthy(v: Option<&JsValue>) -> bool {
    v.is_some_and(JsValue::truthy)
}

/// `?? null` as text: `undefined`/`null` → None, else `String(v)`.
fn nn_str(v: Option<&JsValue>) -> Option<String> {
    match v {
        None | Some(JsValue::Null) => None,
        Some(v) => Some(v.to_js_string()),
    }
}

const CODEX_SECRET_KEYS: [&str; 10] = [
    "access_token",
    "refresh_token",
    "id_token",
    "accessToken",
    "refreshToken",
    "idToken",
    "OPENAI_API_KEY",
    "openai_api_key",
    "api_key",
    "apiKey",
];

/// `sanitizeCodexNode(val, flags, active, depth)` (vms-repo.mjs:41); JSON has no cycles.
fn sanitize_codex_node(v: &JsValue, flags: &mut (bool, bool), depth: usize) -> JsValue {
    if depth > 16 {
        return JsValue::Null;
    }
    match v {
        JsValue::Array(items) => JsValue::Array(
            items
                .iter()
                .map(|i| sanitize_codex_node(i, flags, depth + 1))
                .collect(),
        ),
        JsValue::Object(o) => {
            let secret = |x: &JsValue| x.as_str().is_some_and(|s| !jsjson::js_trim(s).is_empty());
            let mut out = JsObject::new();
            for (k, x) in o.iter() {
                match k {
                    "__proto__" | "constructor" | "prototype" => {}
                    "access_token" | "accessToken" => flags.0 |= secret(x),
                    "refresh_token" | "refreshToken" => flags.1 |= secret(x),
                    _ if CODEX_SECRET_KEYS.contains(&k) => {}
                    _ => out.set(k, sanitize_codex_node(x, flags, depth + 1)),
                }
            }
            JsValue::Object(out)
        }
        other => other.clone(),
    }
}

/// `stripCodexSecrets(codex)` (vms-repo.mjs:70) for an object `codex`.
fn strip_codex_secrets(codex: &JsObject) -> JsObject {
    let mut flags = (
        codex.get("has_access").is_some_and(JsValue::truthy),
        codex.get("has_refresh").is_some_and(JsValue::truthy),
    );
    let mut out = match sanitize_codex_node(&JsValue::Object(codex.clone()), &mut flags, 0) {
        JsValue::Object(o) => o,
        _ => JsObject::new(),
    };
    out.set("has_access", flags.0);
    out.set("has_refresh", flags.1);
    out
}

/// `buildSafeVmRowParams(vm, mtimeMs, now)` for Claude and Codex slot records.
pub fn safe_vm_row(
    vm: &JsObject,
    mtime_ms: Option<f64>,
    now_iso: &str,
    sealer: Option<&dyn VmJsonSealer>,
) -> VmRow {
    let c = vm
        .get("claude")
        .and_then(JsValue::as_object)
        .cloned()
        .unwrap_or_default();
    let has_access = [
        "has_access",
        "has_api_key",
        "access_token",
        "accessToken",
        "api_key",
        "apiKey",
    ]
    .iter()
    .any(|k| truthy(c.get(k)));
    let has_refresh = ["has_refresh", "refresh_token", "refreshToken"]
        .iter()
        .any(|k| truthy(c.get(k)));
    let mut safe_claude = c.clone();
    safe_claude.set("has_access", has_access);
    safe_claude.set("has_refresh", has_refresh);
    for k in SENSITIVE_KEYS {
        safe_claude.remove(k);
    }
    let codex = is_codex_vm(&JsValue::Object(vm.clone()));
    let safe_codex: Option<JsObject> = match vm.get("codex") {
        Some(JsValue::Object(cx)) => Some(strip_codex_secrets(cx)),
        _ => None,
    };
    let mut safe_vm = vm.clone();
    safe_vm.set("claude", safe_claude.clone());
    // `stripCodexSecrets(vm.codex)` (vms-repo.mjs:70): an object `codex` (Claude slots keep
    // `codex: {}` / `{ installation_id }` after a credential clear) loses its token keys and gains
    // the presence flags; any other value is copied as is.
    if let Some(sc) = &safe_codex {
        safe_vm.set("codex", sc.clone());
    }
    for k in SENSITIVE_KEYS {
        safe_vm.remove(k);
    }
    for k in ["OPENAI_API_KEY", "openai_api_key"] {
        safe_vm.remove(k);
    }
    let json_text = jsjson::stringify(&JsValue::Object(safe_vm));
    let (vm_json, encrypted) = match sealer.and_then(|s| s.seal(&json_text)) {
        Some(sealed) => (sealed, 1),
        None => (json_text, 0),
    };
    let owner = vm
        .get("owner_user_id")
        .filter(|v| v.truthy())
        .map(|v| jsjson::js_trim(&v.to_js_string()).to_string())
        .filter(|s| !s.is_empty());
    let origin_raw = vm
        .get("origin")
        .filter(|v| v.truthy())
        .map(|v| jsjson::js_trim(&v.to_js_string()).to_string())
        .unwrap_or_default();
    let origin = match origin_raw.as_str() {
        "admin_assigned" | "user_created" | "platform" => origin_raw,
        _ if owner.is_some() => "admin_assigned".into(),
        _ => "platform".into(),
    };
    let sc_get = |k: &str| safe_codex.as_ref().and_then(|o| o.get(k));
    let email = if codex {
        nn_str(
            sc_get("email")
                .filter(|v| v.truthy())
                .or_else(|| vm.get("email").filter(|v| v.truthy())),
        )
    } else {
        nn_str(safe_claude.get("email"))
    };
    let account_uuid = if codex {
        None
    } else {
        nn_str(safe_claude.get("account_uuid"))
    };
    let org_uuid = if codex {
        nn_str(sc_get("chatgpt_account_id").filter(|v| v.truthy()))
    } else {
        nn_str(safe_claude.get("org_uuid"))
    };
    let expires = if codex {
        sc_get("expires_at")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .or_else(|| {
                vm.get("expires_at")
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
            })
    } else {
        c.get("expires_at")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
    };
    let oauth_source = if codex {
        Some("codex-credentials".to_string())
    } else {
        nn_str(safe_claude.get("source"))
    };
    let prompt_mask_override = vm
        .get("prompt_mask_override")
        .filter(|v| v.truthy())
        .map(|v| jsjson::js_trim(&v.to_js_string()).to_lowercase())
        .filter(|s| !s.is_empty());
    VmRow {
        id: vm.get("id").map(JsValue::to_js_string).unwrap_or_default(),
        name: nn_str(vm.get("name")),
        status: nn_str(vm.get("status")),
        schedulable: if vm.get("schedulable") == Some(&JsValue::Bool(false)) {
            0
        } else {
            1
        },
        email,
        account_uuid,
        org_uuid,
        oauth_expires_at: expires.map(JsValue::to_js_string),
        oauth_source,
        proxy_id: nn_str(vm.get("proxy").and_then(|p| p.get("id"))),
        claude_code_version: nn_str(vm.get("claude_code_version")),
        timezone: nn_str(vm.get("timezone")),
        locale: nn_str(vm.get("locale")),
        owner_user_id: owner,
        origin,
        vm_json,
        encrypted,
        file_mtime_ms: mtime_ms.map(|m| m.floor() as i64),
        synced_at: now_iso.to_string(),
        created_at: nn_str(vm.get("created_at")).unwrap_or_else(|| now_iso.to_string()),
        updated_at: now_iso.to_string(),
        prompt_mask_override,
    }
}

const UPSERT_SQL: &str = "INSERT INTO vms (
    id, name, status, schedulable, email, account_uuid, org_uuid,
    oauth_expires_at, oauth_source,
    proxy_id, claude_code_version, timezone, locale,
    owner_user_id, origin,
    vm_json, encrypted, file_mtime_ms, synced_at, created_at, updated_at, prompt_mask_override
  ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22)
  ON CONFLICT (id) DO UPDATE SET
    name = EXCLUDED.name, status = EXCLUDED.status, schedulable = EXCLUDED.schedulable,
    email = EXCLUDED.email, account_uuid = EXCLUDED.account_uuid, org_uuid = EXCLUDED.org_uuid,
    oauth_expires_at = EXCLUDED.oauth_expires_at,
    oauth_source = EXCLUDED.oauth_source, proxy_id = EXCLUDED.proxy_id,
    claude_code_version = EXCLUDED.claude_code_version, timezone = EXCLUDED.timezone,
    locale = EXCLUDED.locale, owner_user_id = EXCLUDED.owner_user_id, origin = EXCLUDED.origin,
    vm_json = EXCLUDED.vm_json, encrypted = EXCLUDED.encrypted,
    file_mtime_ms = EXCLUDED.file_mtime_ms, synced_at = EXCLUDED.synced_at,
    updated_at = EXCLUDED.updated_at, prompt_mask_override = EXCLUDED.prompt_mask_override";

/// Relative path of the persistent pending-delete queue.
pub const PENDING_DELETES_REL: &str = "data/run/vm-pg-pending-deletes.json";

/// PostgreSQL implementation of [`crate::lifecycle::VmPgMirror`].
pub struct PgVmMirror {
    pool: Pool,
    project_root: String,
    clock: Arc<dyn Clock>,
    sealer: Option<Arc<dyn VmJsonSealer>>,
    queue_lock: Mutex<()>,
    wt: WriteThrough,
}

/// Table-mutation callback (`notifyDbTablesMutated(tables)`; store cache routing).
pub type TablesMutated = Arc<dyn Fn(&[&str]) + Send + Sync>;

/// State of the write-through (see module docs).
#[derive(Default)]
struct WriteThrough {
    /// `_pgPendingVms`: the last written record (+ file mtime) per slot id.
    pending: Mutex<BTreeMap<String, (JsObject, Option<f64>)>>,
    wake: tokio::sync::Notify,
    /// Held by a flush batch and by a row delete (no flush lands after a delete).
    flush: tokio::sync::Mutex<()>,
    started: std::sync::atomic::AtomicBool,
    on_mutated: OnceLock<TablesMutated>,
    flushed: AtomicU64,
    failures: AtomicU64,
}

/// The [`crate::vm_file::VmWriteHook`] of [`PgVmMirror::start_write_through`].
pub struct PgWriteHook(Arc<PgVmMirror>);

impl crate::vm_file::VmWriteHook for PgWriteHook {
    /// `isVmJsonPath(filePath) && syncVmFile(filePath, parsedOrData)` for slot records of this
    /// mirror's project (`<root>/vms/<id>.json`, content id = file name, S6-11). Runs inside the
    /// writer's record lock: queue + wake only.
    fn on_vm_write(&self, path: &str, record: &JsValue) -> Result<(), String> {
        use crate::jscompat_local::path as jspath;
        let m = &self.0;
        let vms = jspath::normalize(&jspath::join(&[&m.project_root, "vms"]));
        if jspath::normalize(&jspath::dirname(path)) != vms {
            return Ok(());
        }
        let base = jspath::basename(path);
        if !crate::vm_file::is_vm_record_file(&base) {
            return Ok(());
        }
        let id = &base[..base.len() - 5];
        let Some(vm) = record.as_object() else {
            return Ok(());
        };
        if vm.get("id").map(JsValue::to_js_string).as_deref() != Some(id) {
            return Ok(());
        }
        m.queue(id, vm.clone(), file_mtime_ms(path));
        m.wt.wake.notify_one();
        Ok(())
    }
}

fn file_mtime_ms(path: &str) -> Option<f64> {
    std::fs::metadata(path)
        .ok()
        .and_then(|md| md.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
}

impl PgVmMirror {
    pub fn new(
        pool: Pool,
        project_root: impl Into<String>,
        clock: Arc<dyn Clock>,
        sealer: Option<Arc<dyn VmJsonSealer>>,
    ) -> Self {
        Self {
            pool,
            project_root: project_root.into(),
            clock,
            sealer,
            queue_lock: Mutex::new(()),
            wt: WriteThrough::default(),
        }
    }

    /// Start the write-through (Node `initVmDbSync` → `setVmWriteHook`): spawns the flusher on
    /// the current tokio runtime and answers the hook to install on the slot stores
    /// ([`crate::vm_file::VmStore::with_write_hook`], [`crate::vm_file::set_process_write_hook`]).
    /// `on_mutated` gets `["vms"]` after every flush that wrote a row (`notifyDbTablesMutated`).
    pub fn start_write_through(
        self: &Arc<Self>,
        on_mutated: Option<TablesMutated>,
    ) -> Arc<dyn crate::vm_file::VmWriteHook> {
        if let Some(f) = on_mutated {
            let _ = self.wt.on_mutated.set(f);
        }
        if self.wt.started.swap(true, Ordering::AcqRel) {
            return Arc::new(PgWriteHook(Arc::clone(self)));
        }
        let me = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                me.wt.wake.notified().await;
                me.flush_write_through().await;
            }
        });
        Arc::new(PgWriteHook(Arc::clone(self)))
    }

    /// One flush of the queued writes (`flushVmDbSyncAsync`): upserts every queued record whose
    /// id has no queued row delete; a failed upsert stays queued (unless a newer write replaced
    /// it) for the next flush. Answers the rows written.
    pub async fn flush_write_through(&self) -> usize {
        let _flush = self.wt.flush.lock().await;
        let batch = std::mem::take(&mut *self.wt.pending.lock().unwrap_or_else(|p| p.into_inner()));
        if batch.is_empty() {
            return 0;
        }
        let deleted = self.pending_deletes();
        let mut wrote = 0;
        for (id, (vm, mtime)) in batch {
            // A record that left `vms/` (moved to the recycle bin, the row delete comes after the
            // move under this same lock) is not written back: a write queued a moment before the
            // move must not leave a row that the startup reconcile would rebuild the slot from.
            let file = crate::jscompat_local::path::join(&[
                &self.project_root,
                "vms",
                &format!("{id}.json"),
            ]);
            if deleted.contains(&id) || !std::path::Path::new(&file).exists() {
                continue;
            }
            if self.upsert_row_with_mtime(&vm, mtime).await.is_ok() {
                wrote += 1;
            } else {
                self.wt.failures.fetch_add(1, Ordering::Relaxed);
                self.wt
                    .pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .entry(id)
                    .or_insert((vm, mtime));
            }
        }
        if wrote > 0 {
            self.wt.flushed.fetch_add(wrote as u64, Ordering::Relaxed);
            if let Some(f) = self.wt.on_mutated.get() {
                f(&["vms"]);
            }
        }
        wrote
    }

    /// Rows the write-through wrote / upserts that failed (`getVmDbSyncFailureCount`).
    pub fn write_through_counts(&self) -> (u64, u64) {
        (
            self.wt.flushed.load(Ordering::Relaxed),
            self.wt.failures.load(Ordering::Relaxed),
        )
    }

    fn queue(&self, id: &str, vm: JsObject, mtime: Option<f64>) {
        self.wt
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.to_string(), (vm, mtime));
    }

    /// The slot record as on disk now (`None`: gone, unreadable, or its id is not its name).
    fn disk_record(&self, id: &str) -> Option<(JsObject, Option<f64>)> {
        if !crate::vm_file::is_valid_vm_id(id) {
            return None;
        }
        let path =
            crate::jscompat_local::path::join(&[&self.project_root, "vms", &format!("{id}.json")]);
        let JsValue::Object(vm) = jsjson::parse(&std::fs::read_to_string(&path).ok()?).ok()? else {
            return None;
        };
        (vm.get("id").map(JsValue::to_js_string).as_deref() == Some(id))
            .then(|| (vm, file_mtime_ms(&path)))
    }

    /// Ids with a write queued for the next flush.
    pub fn write_through_pending(&self) -> Vec<String> {
        self.wt
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    fn queue_path(&self) -> String {
        crate::jscompat_local::path::join(&[&self.project_root, PENDING_DELETES_REL])
    }

    /// Ids whose PG row still has to be deleted (startup reconcile must not rebuild them).
    pub fn pending_deletes(&self) -> Vec<String> {
        let _g = self.queue_lock.lock().expect("queue lock");
        self.read_queue()
    }

    fn read_queue(&self) -> Vec<String> {
        std::fs::read_to_string(self.queue_path())
            .ok()
            .and_then(|t| jsjson::parse(&t).ok())
            .and_then(|v| v.as_array().cloned())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn write_queue(&self, ids: &[String]) -> std::io::Result<()> {
        let path = self.queue_path();
        if ids.is_empty() {
            match std::fs::remove_file(&path) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        if let Some(dir) = std::path::Path::new(&path).parent() {
            std::fs::create_dir_all(dir)?;
        }
        let body = jsjson::stringify(&JsValue::Array(
            ids.iter().map(|s| JsValue::from(s.as_str())).collect(),
        ));
        crate::vm_file::write_atomic_text(&path, &body, Some(0o600))
    }

    fn enqueue(&self, id: &str) {
        let _g = self.queue_lock.lock().expect("queue lock");
        let mut ids = self.read_queue();
        if !ids.iter().any(|x| x == id) {
            ids.push(id.to_string());
        }
        let _ = self.write_queue(&ids);
    }

    fn dequeue(&self, id: &str) {
        let _g = self.queue_lock.lock().expect("queue lock");
        let ids: Vec<String> = self.read_queue().into_iter().filter(|x| x != id).collect();
        let _ = self.write_queue(&ids);
    }

    async fn upsert_row(&self, vm: &JsObject) -> Result<(), String> {
        self.upsert_row_with_mtime(vm, None).await
    }

    async fn upsert_row_with_mtime(&self, vm: &JsObject, mtime: Option<f64>) -> Result<(), String> {
        let now = iso_from_ms(self.clock.now_ms());
        let row = safe_vm_row(vm, mtime, &now, self.sealer.as_deref());
        let client = self.pool.get().await.map_err(|e| e.to_string())?;
        client
            .execute(
                UPSERT_SQL,
                &[
                    &row.id,
                    &row.name,
                    &row.status,
                    &row.schedulable,
                    &row.email,
                    &row.account_uuid,
                    &row.org_uuid,
                    &row.oauth_expires_at,
                    &row.oauth_source,
                    &row.proxy_id,
                    &row.claude_code_version,
                    &row.timezone,
                    &row.locale,
                    &row.owner_user_id,
                    &row.origin,
                    &row.vm_json,
                    &row.encrypted,
                    &row.file_mtime_ms,
                    &row.synced_at,
                    &row.created_at,
                    &row.updated_at,
                    &row.prompt_mask_override,
                ],
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn delete_row(&self, id: &str) -> Result<(), String> {
        let client = self.pool.get().await.map_err(|e| e.to_string())?;
        delete_vm_and_codex_runtime(&client, id).await
    }
}

pub(crate) const DELETE_VM_SQL: &str = "DELETE FROM vms WHERE id = $1";
pub(crate) const DELETE_CODEX_RUNTIME_SQL: &str = "DELETE FROM codex_slot_runtime WHERE vm_id = $1";

trait DeleteExecutor {
    fn execute_delete<'a>(&'a self, sql: &'a str, id: &'a str) -> BoxFut<'a, Result<u64, String>>;
}

impl DeleteExecutor for deadpool_postgres::Object {
    fn execute_delete<'a>(&'a self, sql: &'a str, id: &'a str) -> BoxFut<'a, Result<u64, String>> {
        Box::pin(async move { self.execute(sql, &[&id]).await.map_err(|e| e.to_string()) })
    }
}

async fn delete_vm_and_codex_runtime<E: DeleteExecutor>(
    client: &E,
    id: &str,
) -> Result<(), String> {
    client.execute_delete(DELETE_VM_SQL, id).await?;
    // Align with vm-db-sync.mjs:397-409: remove codex_slot_runtime residue alongside the vms row.
    if let Err(msg) = client.execute_delete(DELETE_CODEX_RUNTIME_SQL, id).await {
        if !msg.contains("does not exist") {
            eprintln!("[pg_mirror] codex_slot_runtime delete failed for {id}: {msg}");
        }
    }
    Ok(())
}

impl PgVmMirror {
    /// Read every row for the reconcile (`SELECT … FROM vms`, decoded like `_decode`).
    pub async fn stored_rows(&self) -> Result<Vec<StoredRow>, String> {
        let client = self.pool.get().await.map_err(|e| e.to_string())?;
        let rows = client
            .query(
                "SELECT id, file_mtime_ms, vm_json FROM vms ORDER BY id",
                &[],
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows
            .iter()
            .map(|r| {
                let id: String = r.get(0);
                let mtime: Option<i64> = r.get(1);
                let stored: String = r.get(2);
                let plain = match &self.sealer {
                    Some(s) => s.open(&stored),
                    None => (!stored.starts_with("enc:")).then_some(stored),
                };
                let vm = plain
                    .and_then(|t| jsjson::parse(&t).ok())
                    .and_then(|v| match v {
                        JsValue::Object(o) => Some(o),
                        _ => None,
                    });
                StoredRow {
                    id,
                    file_mtime_ms: mtime.map(|m| m as f64).unwrap_or(0.0),
                    vm,
                }
            })
            .collect())
    }

    /// Startup reconcile (`reconcileVms` file ↔ row part; the `active.json` ↔
    /// `settings.active_vm` part and pool pruning belong to the panel/store
    /// packages). Slots with a queued PG delete are never rebuilt or
    /// upserted; the queue is retried at the end.
    pub async fn reconcile_startup(
        &self,
        store: &crate::vm_file::VmStore,
    ) -> Result<ReconcileReport, String> {
        let (records, skipped) = crate::vm_file::scan_vm_records(&store.vms_dir());
        let mut files = Vec::new();
        for (id, _) in &records {
            let mtime = std::fs::metadata(store.record_path(id))
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64() * 1000.0)
                .unwrap_or(0.0);
            files.push((id.clone(), mtime));
        }
        let rows = self.stored_rows().await?;
        let mut pending = self.pending_deletes();
        // A slot in the recycle bin (deleted) with no record file but a PG row left: the process
        // died between moving it to the bin and queueing the PG delete (`forget_after_trash`).
        // It is deleted, never rebuilt from the row (V4c: SIGKILL + restart). Restored / reset /
        // re-created slots have their file back and are not touched. Entries that hold nothing
        // (`meta_only`: a delete that never moved anything) prove nothing and are skipped.
        let bin = crate::trash::SlotTrash::new(self.project_root.clone(), self.clock.clone());
        for l in bin.list_all().unwrap_or_default() {
            let Some(e) = l.meta.filter(|_| !l.meta_only) else {
                continue;
            };
            if e.reason == crate::trash::TrashReason::Delete.as_str()
                && !files.iter().any(|(id, _)| id == &e.slot_id)
                && rows.iter().any(|r| r.id == e.slot_id)
                && !pending.contains(&e.slot_id)
            {
                self.enqueue(&e.slot_id);
                pending.push(e.slot_id);
            }
        }
        let plan = plan_startup_reconcile(&files, skipped, &rows, &pending);
        let mut report = ReconcileReport::default();
        for id in &plan.upsert {
            let vm = records.iter().find(|(r, _)| r == id).map(|(_, v)| v);
            let mtime = files.iter().find(|(r, _)| r == id).map(|(_, m)| *m);
            match vm {
                Some(vm) if self.upsert_row_with_mtime(vm, mtime).await.is_ok() => {
                    report.upserted += 1
                }
                _ => report.failures += 1,
            }
        }
        for id in &plan.rebuild {
            let vm = rows
                .iter()
                .find(|r| &r.id == id)
                .and_then(|r| r.vm.as_ref());
            let _ = std::fs::create_dir_all(store.vms_dir());
            match vm.map(|vm| store.write(id, vm)) {
                Some(Ok(())) => report.rebuilt += 1,
                _ => report.failures += 1,
            }
        }
        report.plan = plan;
        report.still_pending = self.retry_pending().await;
        Ok(report)
    }

    /// Retry queued deletes (periodic job; returns the ids still pending).
    pub async fn retry_pending(&self) -> Vec<String> {
        for id in self.pending_deletes() {
            if self.delete_row(&id).await.is_ok() {
                self.dequeue(&id);
            }
        }
        self.pending_deletes()
    }
}

impl crate::lifecycle::VmPgMirror for PgVmMirror {
    fn upsert<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            // A slot whose row is queued for deletion is gone; never re-insert it.
            if self.pending_deletes().contains(&id) {
                return Err("pending_delete".into());
            }
            if self.wt.started.load(Ordering::Acquire) {
                // H11: with the write-through on, an explicit upsert (a writer mirroring what it
                // just wrote) goes through the same queue and flush lock, with the record as on
                // disk now: it can not land after a newer write's row, nor after a row delete.
                if let Some((cur, mtime)) = self.disk_record(&id) {
                    self.queue(&id, cur, mtime);
                }
                self.flush_write_through().await;
                return if self.write_through_pending().contains(&id) {
                    Err("vms upsert failed (queued for the next flush)".into())
                } else {
                    Ok(())
                };
            }
            self.upsert_row(vm).await
        })
    }

    fn pending_deletes(&self) -> Vec<String> {
        PgVmMirror::pending_deletes(self)
    }

    fn delete<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            // H11: no write-through flush runs while the row goes, and a write queued before the
            // record left `vms/` is dropped (`removeVmFromDb`: `_pgPendingVms.delete(key)`).
            let _flush = self.wt.flush.lock().await;
            self.wt
                .pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(vm_id);
            // Queue first: a crash between here and the DELETE still leaves the intent on disk.
            self.enqueue(vm_id);
            match self.delete_row(vm_id).await {
                Ok(()) => {
                    self.dequeue(vm_id);
                    Ok(())
                }
                Err(e) => Err(e),
            }
        })
    }
}

#[cfg(test)]
mod delete_cascade_tests {
    use super::*;
    use std::sync::Mutex;

    struct RecordingDeleteExecutor {
        calls: Mutex<Vec<(String, String)>>,
        vm_err: Option<String>,
        codex_err: Option<String>,
    }

    impl DeleteExecutor for RecordingDeleteExecutor {
        fn execute_delete<'a>(
            &'a self,
            sql: &'a str,
            id: &'a str,
        ) -> BoxFut<'a, Result<u64, String>> {
            self.calls
                .lock()
                .unwrap()
                .push((sql.to_owned(), id.to_owned()));
            let out = if sql == DELETE_VM_SQL {
                match &self.vm_err {
                    Some(e) => Err(e.clone()),
                    None => Ok(1),
                }
            } else {
                match &self.codex_err {
                    Some(e) => Err(e.clone()),
                    None => Ok(1),
                }
            };
            Box::pin(async move { out })
        }
    }

    #[tokio::test]
    async fn delete_vm_and_codex_runtime_deletes_both_tables() {
        let exec = RecordingDeleteExecutor {
            calls: Mutex::new(Vec::new()),
            vm_err: None,
            codex_err: None,
        };
        delete_vm_and_codex_runtime(&exec, "vm-cx-1")
            .await
            .expect("cascade delete succeeds");
        assert_eq!(
            *exec.calls.lock().unwrap(),
            vec![
                (DELETE_VM_SQL.to_owned(), "vm-cx-1".to_owned()),
                (DELETE_CODEX_RUNTIME_SQL.to_owned(), "vm-cx-1".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn delete_vm_and_codex_runtime_tolerates_missing_codex_table_and_short_circuits_vm_err() {
        let missing_tbl = RecordingDeleteExecutor {
            calls: Mutex::new(Vec::new()),
            vm_err: None,
            codex_err: Some(r#"relation "codex_slot_runtime" does not exist"#.into()),
        };
        delete_vm_and_codex_runtime(&missing_tbl, "vm-cx-2")
            .await
            .expect("missing codex_slot_runtime table is tolerated");
        assert_eq!(missing_tbl.calls.lock().unwrap().len(), 2);

        let vm_fail = RecordingDeleteExecutor {
            calls: Mutex::new(Vec::new()),
            vm_err: Some("connection refused".into()),
            codex_err: None,
        };
        let err = delete_vm_and_codex_runtime(&vm_fail, "vm-cx-3")
            .await
            .unwrap_err();
        assert!(err.contains("connection refused"));
        assert_eq!(
            *vm_fail.calls.lock().unwrap(),
            vec![(DELETE_VM_SQL.to_owned(), "vm-cx-3".to_owned())]
        );
    }
}
