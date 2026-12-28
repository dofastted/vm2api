//! `vms/<id>.json` slot records — port of `src/lib/vm/vm-file.mjs` and
//! `patchVmRecord` (`src/lib/vm/vm-registry.mjs:1295`).
//!
//! Byte contract (compat point 1):
//! * path `<project>/vms/<id>.json`; `id` matches `^[A-Za-z0-9_-]+$` and is not a
//!   reserved name (`active`, `create`, `create-options`, `import`, `package`,
//!   anything ending in `-chat`, compared lower-case);
//! * body is `JSON.stringify(vm, null, 2)` **without** a trailing newline;
//! * written to `.<base>.<pid>.<8 hex>.tmp` in the same directory with mode
//!   `0600` (subject to umask), renamed over the record, then `chmod 0600`;
//! * every write is reported to the PG mirror hook ([`VmWriteHook`], Node's
//!   `setVmWriteHook` / vm-db-sync) — hook failures never fail the write.
//!
//! `patch_vm_record` re-reads the file, applies the patch with `Object.assign`
//! semantics (existing keys keep their position, new keys are appended),
//! stamps `updated_at = new Date().toISOString()` and writes it back.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue};
use crate::jscompat_local::path as jspath;
use crate::util::{Clock, iso_from_ms, random_hex};

const RESERVED_VM_IDS: [&str; 5] = ["active", "create", "create-options", "import", "package"];

/// `isReservedVmId`: empty, a reserved route name, or `*-chat` (case-insensitive).
pub fn is_reserved_vm_id(id: &str) -> bool {
    let s = id.to_lowercase();
    s.is_empty() || RESERVED_VM_IDS.contains(&s.as_str()) || s.ends_with("-chat")
}

/// `isValidVmId`: filename-safe and not reserved.
pub fn is_valid_vm_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && !is_reserved_vm_id(id)
}

/// `isVmRecordFile`: a `vms/<id>.json` slot record (not dotfiles, not reserved).
pub fn is_vm_record_file(base: &str) -> bool {
    if !base.ends_with(".json") || base.starts_with('.') {
        return false;
    }
    !is_reserved_vm_id(&base[..base.len() - 5])
}

/// `listVmRecordFiles` (directory order as returned by the OS, like `readdirSync`).
pub fn list_vm_record_files(dir: &str) -> Vec<String> {
    record_files(dir, &mut Vec::new())
}

fn record_files(dir: &str, skipped: &mut Vec<SkippedRecord>) -> Vec<String> {
    let Ok(rd) = fs::read_dir(dir) else {
        skipped.push(SkippedRecord::DirectoryRead);
        return Vec::new();
    };
    let mut out: Vec<String> = rd
        .filter_map(|entry| {
            let name = entry.ok().and_then(|e| e.file_name().into_string().ok());
            if name.is_none() {
                skipped.push(SkippedRecord::DirectoryRead);
            }
            name
        })
        .filter(|n| is_vm_record_file(n))
        .collect();
    // readdirSync returns names sorted on the filesystems the control plane runs on (ext4 hashes,
    // Node sorts nothing); callers must not rely on order. Sort for determinism.
    out.sort();
    out
}

/// Why a json file under `vms/` is not a slot (see [`scan_vm_records`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkippedRecord {
    /// The directory or one of its entries could not be enumerated.
    DirectoryRead,
    /// Unreadable, not JSON, or not a JSON object.
    Unreadable(String),
    /// An object without a usable `id` (Node `if (!raw?.id) return null`).
    NoId(String),
    /// `id` in the file differs from the file name (Node would take the
    /// content id; vm2d refuses the file — DIFFERENCES.md S6-11).
    IdMismatch { file: String, id: String },
}

/// The slot records of a `vms/` directory: `(id, record)` for every
/// `<id>.json` whose content `id` equals the file name. Not slots, and never
/// returned: dotfiles, reserved names (`active.json` — Node's current-slot
/// pointer `{active_vm, updated_at}` — `create.json`, `*-chat.json` …),
/// unreadable files, objects without an id, and files whose `id` differs
/// from their name (Node's `listVms` / `reconcileVms` key such a file by its
/// content id, so one file could shadow another slot). Sorted by id.
pub fn scan_vm_records(dir: &str) -> (Vec<(String, JsObject)>, Vec<SkippedRecord>) {
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    for f in record_files(dir, &mut skipped) {
        let stem = f[..f.len() - 5].to_string();
        let text = match fs::read_to_string(jspath::join(&[dir, &f])) {
            Ok(t) => t,
            Err(_) => {
                skipped.push(SkippedRecord::Unreadable(f));
                continue;
            }
        };
        let vm = match jsjson::parse(&text) {
            Ok(JsValue::Object(o)) => o,
            _ => {
                skipped.push(SkippedRecord::Unreadable(f));
                continue;
            }
        };
        let id = match vm.get("id").filter(|v| v.truthy()) {
            Some(v) => v.to_js_string(),
            None => {
                skipped.push(SkippedRecord::NoId(f));
                continue;
            }
        };
        if id != stem {
            skipped.push(SkippedRecord::IdMismatch { file: f, id });
            continue;
        }
        out.push((id, vm));
    }
    (out, skipped)
}

/// Ids of the slots under `vms/` ([`scan_vm_records`] without the bodies).
pub fn list_slot_ids(dir: &str) -> Vec<String> {
    scan_vm_records(dir)
        .0
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

/// Errors from the record layer.
#[derive(Debug, thiserror::Error)]
pub enum VmFileError {
    #[error("invalid slot id: {0:?}")]
    InvalidId(String),
    #[error("slot record {0} is not a JSON object")]
    NotAnObject(String),
    #[error("slot record parse error: {0}")]
    Parse(#[from] jsjson::ParseError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// Receives every slot-record write (Node's `setVmWriteHook`, installed by
/// `vm-db-sync.mjs` to mirror `vms/<id>.json` into the PG `vms` table).
///
/// Contract for the store package: `path` is the record path, `record` the
/// object that was written (`vm_json` column = its `JSON.stringify`). A hook
/// error is counted and swallowed, exactly like Node.
pub trait VmWriteHook: Send + Sync {
    fn on_vm_write(&self, path: &str, record: &JsValue) -> Result<(), String>;
}

/// What a patch closure did to the record (`patchVmRecord`'s callback contract).
pub enum Patch {
    /// The callback returned `false`: nothing is written, the read record is returned.
    Skip,
    /// The callback mutated the record in place (returned `undefined` or the record itself).
    Mutated,
    /// The callback returned another object: `Object.assign(vm, next)`.
    Assign(JsObject),
}

/// Write `data` atomically (Node `writeAtomicText`). Returns the temp name used.
pub fn write_atomic_text(file_path: &str, data: &str, mode: Option<u32>) -> std::io::Result<()> {
    let dir = jspath::dirname(file_path);
    let base = jspath::basename(file_path);
    let tmp = jspath::join(&[
        &dir,
        &format!(".{}.{}.{}.tmp", base, std::process::id(), random_hex(4)?),
    ]);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    if let Some(m) = mode {
        opts.mode(m);
    }
    let res = (|| {
        let mut f = opts.open(&tmp)?;
        f.write_all(data.as_bytes())?;
        drop(f);
        fs::rename(&tmp, file_path)
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Some(m) = mode {
        let _ = fs::set_permissions(file_path, fs::Permissions::from_mode(m));
    }
    Ok(())
}

// ---------------------------------------------------------------- record lock (SLOTRISK)
//
// Node runs every vm.json read-modify-write (`patchVmRecord`, vm-registry.mjs:1295-1309, and
// `bindVmProxy`, :1250-1277) as one synchronous section of its single thread: no writer can read
// a record, let the exit move, and write the old exit back. vm2d's writers run on many threads,
// and the exit door (`ExitController::write_vm` → `FileSlots::put`) is not on the slot queue. So:
// * one process-wide lock per record path, held across read → patch → write ([`VmStore::patch`])
//   and every whole-record write (re-entrant on the same thread: a patch closure that writes the
//   same record does not deadlock);
// * every write that is not the exit door keeps the exit on disk ([`keep_current_exit`]): a
//   whole-record writer holding a snapshot from before an await can not put an old `proxy` back.

/// How long an exit-door read stays the base of its write ([`VmStore::write_exit`]).
const EXIT_BASE_TTL: std::time::Duration = std::time::Duration::from_secs(2);

/// The keys only the exit door moves (`bindVmProxy`: `proxy` + `proxy_cli_enabled`).
const EXIT_KEYS: [&str; 2] = ["proxy", "proxy_cli_enabled"];

/// What [`VmStore::write_exit`] diffs the door's record against ([`VmStore::read_exit_base`]).
struct ExitBase {
    /// The first door read since the door's last write of the record: the base of every key but
    /// the exit (a field another writer stored after the door's read survives).
    first: JsObject,
    /// The door's latest read: the record the controller asserted its exit change against, the
    /// base of [`EXIT_KEYS`].
    last: JsObject,
    at: std::time::Instant,
}

type RecordLocks = std::sync::Mutex<std::collections::HashMap<String, Arc<std::sync::Mutex<()>>>>;

fn record_locks() -> &'static RecordLocks {
    static LOCKS: std::sync::OnceLock<RecordLocks> = std::sync::OnceLock::new();
    LOCKS.get_or_init(Default::default)
}

thread_local! {
    static HELD: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Run `f` holding the record lock of `path` (re-entrant on this thread). `f` must not await,
/// block on another runtime, or take the exit controller (`ProxyService::ctl`): the exit door
/// takes the controller first and the record lock second, so the reverse order would deadlock.
/// Paths are compared normalized (`VmStore` builds them with `path.posix.join`, the S2b identity
/// writers with `PathBuf::join`).
pub fn with_record_lock<R>(path: &str, f: impl FnOnce() -> R) -> R {
    let key = jspath::normalize(path);
    if HELD.with(|h| h.borrow().contains(&key)) {
        return f();
    }
    let lock = record_locks()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(key.clone())
        .or_default()
        .clone();
    let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            HELD.with(|h| {
                h.borrow_mut().pop();
            });
        }
    }
    HELD.with(|h| h.borrow_mut().push(key));
    let _pop = Pop;
    f()
}

/// Whether this thread holds a record lock ([`with_record_lock`]). The exit door asserts it does
/// not (lock order: exit controller, then record lock).
pub fn record_lock_held() -> bool {
    HELD.with(|h| !h.borrow().is_empty())
}

fn copy_key(from: &JsObject, to: &mut JsObject, k: &str) {
    match from.get(k) {
        Some(v) => to.set(k, v.clone()),
        None => {
            to.remove(k);
        }
    }
}

/// A non-door write of `next` over `current`: the exit stays as on disk.
/// * `proxy`: when `next` names another exit — another proxy object (other id, endpoint or
///   credentials) or no exit where one is bound — `proxy` and `proxy_cli_enabled` are copied from
///   `current` (set, or removed when `current` has none). Absent, `null` and other falsy values
///   all mean "no exit", so `proxy: null` over a record without the key is left as written.
/// * `proxy_cli_enabled` with the same exit: it follows the bound exit (`bindVmProxy`:
///   `proxy_cli_enabled = hasBoundExit(proxy)`; a bound slot with the flag off is not eligible and
///   gets no outer SOCKS). A writer may set it to that value (Node's `repairVmProxyCliEnabled`, the
///   reset rebuild); any other change keeps the flag on disk.
///
/// Answers whether `next` tried to change the exit (and was overridden).
pub fn keep_current_exit(current: &JsObject, next: &mut JsObject) -> bool {
    let bound = |vm: &JsObject| vm.get("proxy").filter(|p| p.truthy()).cloned();
    if bound(current) != bound(next) {
        copy_key(current, next, "proxy");
        copy_key(current, next, "proxy_cli_enabled");
        return true;
    }
    let flag = |vm: &JsObject| vm.get("proxy_cli_enabled").is_some_and(JsValue::truthy);
    if flag(current) == flag(next)
        || flag(next) == crate::naming::has_bound_exit(current.get("proxy"))
    {
        return false;
    }
    copy_key(current, next, "proxy_cli_enabled");
    true
}

fn read_record_file(path: &str) -> Option<JsObject> {
    match jsjson::parse(&fs::read_to_string(path).ok()?).ok()? {
        JsValue::Object(o) => Some(o),
        _ => None,
    }
}

// ---------------------------------------------------------------- process write hook (H11)
//
// Node has one `setVmWriteHook` for the whole process: every `atomicWriteJson` of the slot tree
// reaches it, whoever wrote. The control plane also writes records through stores built ad hoc
// (`fill_timezone`) and through the S2b identity writers ([`write_record_keep_exit`]), which hold
// no [`VmStore`]. A store without its own hook, and those writers, report to this process hook.

fn process_hook() -> &'static std::sync::RwLock<Option<Arc<dyn VmWriteHook>>> {
    static HOOK: std::sync::OnceLock<std::sync::RwLock<Option<Arc<dyn VmWriteHook>>>> =
        std::sync::OnceLock::new();
    HOOK.get_or_init(Default::default)
}

static PROCESS_HOOK_FAILURES: AtomicU64 = AtomicU64::new(0);

/// Install (or clear) the process-wide write hook (the PG write-through, at boot); returns the
/// one it replaces.
pub fn set_process_write_hook(hook: Option<Arc<dyn VmWriteHook>>) -> Option<Arc<dyn VmWriteHook>> {
    let mut current = process_hook().write().unwrap_or_else(|p| p.into_inner());
    std::mem::replace(&mut *current, hook)
}

/// Swallowed failures of the process hook (writes outside a hooked [`VmStore`]).
pub fn process_hook_failures() -> u64 {
    PROCESS_HOOK_FAILURES.load(Ordering::Relaxed)
}

fn notify_process(path: &str, record: &JsValue) {
    let hook = process_hook()
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    if let Some(h) = hook {
        if h.on_vm_write(path, record).is_err() {
            PROCESS_HOOK_FAILURES.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Write a slot record file that is not reached through a [`VmStore`] (S2b identity writers):
/// under the record lock, keeping the exit on disk, reported to the process write hook like
/// Node's `atomicWriteJson`. Returns whether an exit change was dropped.
pub fn write_record_keep_exit(
    path: &str,
    record: &JsObject,
    mode: Option<u32>,
) -> std::io::Result<bool> {
    with_record_lock(path, || {
        let mut next = record.clone();
        let kept = read_record_file(path).is_some_and(|cur| keep_current_exit(&cur, &mut next));
        let written = JsValue::Object(next);
        write_atomic_text(path, &jsjson::stringify_pretty(&written), mode)?;
        notify_process(path, &written);
        Ok(kept)
    })
}

/// Told about a record whose `owner_user_id` a patch changed: `(before, after)`.
pub type OwnerChangeHook = Box<dyn Fn(&JsObject, &JsObject) + Send + Sync>;

/// The slot-record store rooted at a project directory (`P/vms`).
pub struct VmStore {
    project_root: String,
    clock: Arc<dyn Clock>,
    hook: Option<Arc<dyn VmWriteHook>>,
    owner_hook: std::sync::OnceLock<OwnerChangeHook>,
    hook_failures: AtomicU64,
    exit_kept: AtomicU64,
    /// The records the exit door read since its last write, per slot ([`Self::read_exit_base`]).
    exit_base: std::sync::Mutex<std::collections::HashMap<String, ExitBase>>,
}

impl VmStore {
    pub fn new(project_root: impl Into<String>, clock: Arc<dyn Clock>) -> Self {
        Self {
            project_root: project_root.into(),
            clock,
            hook: None,
            owner_hook: Default::default(),
            hook_failures: AtomicU64::new(0),
            exit_kept: AtomicU64::new(0),
            exit_base: Default::default(),
        }
    }

    /// The store's clock (the one that stamps `updated_at` on every write).
    pub fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    /// Writes that tried to move a slot's exit outside the exit door (kept as on disk).
    pub fn exit_kept(&self) -> u64 {
        self.exit_kept.load(Ordering::Relaxed)
    }

    /// Install the PG mirror (Node `setVmWriteHook`).
    pub fn with_write_hook(mut self, hook: Arc<dyn VmWriteHook>) -> Self {
        self.hook = Some(hook);
        self
    }

    /// Install the listener for changes of a slot's tenant. Every management entry point assigns
    /// the owner through [`Self::patch`]; it runs after the write, without the record lock.
    pub fn on_owner_change(&self, hook: OwnerChangeHook) {
        let _ = self.owner_hook.set(hook);
    }

    pub fn project_root(&self) -> &str {
        &self.project_root
    }

    /// Number of swallowed hook failures (`getVmWriteHookFailureCount`).
    pub fn hook_failures(&self) -> u64 {
        self.hook_failures.load(Ordering::Relaxed)
    }

    pub fn vms_dir(&self) -> String {
        jspath::join(&[&self.project_root, "vms"])
    }

    /// `<project>/vms/<id>.json`.
    pub fn record_path(&self, id: &str) -> String {
        jspath::join(&[&self.project_root, "vms", &format!("{id}.json")])
    }

    fn checked_path(&self, id: &str) -> Result<String, VmFileError> {
        if !is_valid_vm_id(id) {
            return Err(VmFileError::InvalidId(id.to_string()));
        }
        Ok(self.record_path(id))
    }

    /// The store's hook, else the process hook ([`set_process_write_hook`]).
    fn notify(&self, path: &str, record: &JsValue) {
        match &self.hook {
            Some(hook) => {
                if hook.on_vm_write(path, record).is_err() {
                    self.hook_failures.fetch_add(1, Ordering::Relaxed);
                }
            }
            None => notify_process(path, record),
        }
    }

    /// `atomicWriteJson(file, value, { mode })` for any JSON file of the store's
    /// tree; reports to the hook like Node does for every atomic write.
    pub fn atomic_write_json(
        &self,
        file_path: &str,
        value: &JsValue,
        mode: Option<u32>,
    ) -> Result<(), VmFileError> {
        write_atomic_text(file_path, &jsjson::stringify_pretty(value), mode)?;
        self.notify(file_path, value);
        Ok(())
    }

    /// `writeJsonIfChanged`: skip when the on-disk bytes already match.
    pub fn write_json_if_changed(
        &self,
        file_path: &str,
        value: &JsValue,
        mode: Option<u32>,
    ) -> Result<bool, VmFileError> {
        let data = jsjson::stringify_pretty(value);
        if fs::read_to_string(file_path).is_ok_and(|cur| cur == data) {
            return Ok(false);
        }
        write_atomic_text(file_path, &data, mode)?;
        self.notify(file_path, value);
        Ok(true)
    }

    /// Read and parse one record. Missing file → `Ok(None)`.
    pub fn read(&self, id: &str) -> Result<Option<JsObject>, VmFileError> {
        let path = self.checked_path(id)?;
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        match jsjson::parse(&text)? {
            JsValue::Object(o) => Ok(Some(o)),
            _ => Err(VmFileError::NotAnObject(path)),
        }
    }

    /// Write a whole record (`atomicWriteJson(file, vm, { mode: 0o600 })`) under the record lock.
    /// Not the exit door: the exit on disk stays ([`keep_current_exit`]; a writer whose snapshot
    /// predates a rebind can not put the old `proxy` back). The exit door is [`Self::write_exit`].
    pub fn write(&self, id: &str, record: &JsObject) -> Result<(), VmFileError> {
        self.write_kept(id, record).map(|_| ())
    }

    /// [`Self::write`] answering the record actually written (the exit as on disk), for callers
    /// that mirror it to PG afterwards.
    pub fn write_kept(&self, id: &str, record: &JsObject) -> Result<JsObject, VmFileError> {
        let path = self.checked_path(id)?;
        with_record_lock(&path, || {
            let mut next = record.clone();
            if let Some(cur) = read_record_file(&path) {
                if keep_current_exit(&cur, &mut next) {
                    self.exit_kept.fetch_add(1, Ordering::Relaxed);
                }
            }
            self.atomic_write_json(&path, &JsValue::Object(next.clone()), Some(0o600))?;
            Ok(next)
        })
    }

    /// The exit door's read (`FileSlots::get`): also remembers the first record the door read
    /// since its last write of `id` (the base [`Self::write_exit`] diffs the other keys against)
    /// and the latest one (the record `ExitController::write_vm` ran `assert_exit_change_allowed`
    /// against, right before its write: the base of the exit keys).
    pub fn read_exit_base(&self, id: &str) -> Option<JsObject> {
        let vm = self.read(id).ok().flatten()?;
        let now = std::time::Instant::now();
        let mut bases = self.exit_base.lock().unwrap_or_else(|p| p.into_inner());
        // The controller's read → write runs in one locked section (milliseconds); a base left by
        // a read that never wrote (enumeration) is replaced once it is older than that.
        match bases.get_mut(id) {
            Some(b) if now.duration_since(b.at) < EXIT_BASE_TTL => b.last = vm.clone(),
            _ => {
                bases.insert(
                    id.to_string(),
                    ExitBase {
                        first: vm.clone(),
                        last: vm.clone(),
                        at: now,
                    },
                );
            }
        }
        Some(vm)
    }

    /// The exit door's whole-record write (`ExitController::write_vm` through `FileSlots::put`,
    /// after `assert_exit_change_allowed`): the only write that may move `proxy`. Like Node's
    /// `bindVmProxy` (a `patchVmRecord`: fresh read + the door's changes), only the keys the door
    /// changed against what it read ([`Self::read_exit_base`]) are applied onto the record as on
    /// disk now, so a field another writer stored after the door's read survives.
    ///
    /// Lock order: the caller holds the exit controller; it must not hold a record lock (a patch
    /// closure that reached the controller would wait for the controller while a door write waits
    /// for its record). Debug builds assert it.
    pub fn write_exit(&self, id: &str, record: &JsObject) -> Result<(), VmFileError> {
        debug_assert!(
            !record_lock_held(),
            "exit door entered while holding a record lock (lock order: controller, then record)"
        );
        let path = self.checked_path(id)?;
        let base = self
            .exit_base
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(id)
            .filter(|b| b.at.elapsed() < EXIT_BASE_TTL);
        with_record_lock(&path, || {
            // `bindVmProxy` is a `patchVmRecord`: a record that is gone (recycle bin, or never
            // written) is not created by the door.
            let Some(mut cur) = read_record_file(&path) else {
                return Ok(());
            };
            let next = match base {
                Some(ExitBase { first, last, .. }) => {
                    // The exit keys are the door's decision against its latest read (what the
                    // controller asserted); the first read can be an enumeration's, older than an
                    // exit move made outside the door (`restore_raw`, a record re-created under the
                    // same id), and a rebind equal to it would be dropped.
                    let base_of = |k: &str| {
                        if EXIT_KEYS.contains(&k) {
                            &last
                        } else {
                            &first
                        }
                    };
                    for (k, v) in record.iter() {
                        if base_of(k).get(k) != Some(v) {
                            cur.set(k, v.clone());
                        }
                    }
                    for k in first.keys().chain(last.keys()) {
                        if base_of(k).contains_key(k) && !record.contains_key(k) {
                            cur.remove(k);
                        }
                    }
                    cur
                }
                None => record.clone(),
            };
            self.atomic_write_json(&path, &JsValue::Object(next), Some(0o600))
        })
    }

    /// Put back the exact bytes of a record read before an operation (package import rollback,
    /// Node `atomicWriteJson(file, prevVmRaw)`), under the record lock. The previous exit comes
    /// back only when the exit on disk is still the one the operation itself left (`own_exit`, the
    /// record's `proxy` right after the operation's own exit-door write; `None` when it made
    /// none / it is unknown) or already equal to the previous one; when another writer moved the
    /// exit in between, that exit stays (the rest of the record is restored). Answers whether the
    /// exit on disk was kept.
    pub fn restore_raw(
        &self,
        id: &str,
        raw: &str,
        own_exit: Option<&JsValue>,
    ) -> Result<bool, VmFileError> {
        let path = self.checked_path(id)?;
        // Node `atomicWriteJson(file, prevVmRaw)` reports the restored text to the write hook too.
        let put_raw = |path: &str| -> Result<bool, VmFileError> {
            write_atomic_text(path, raw, Some(0o600))?;
            if let Ok(v) = jsjson::parse(raw) {
                self.notify(path, &v);
            }
            Ok(false)
        };
        with_record_lock(&path, || {
            let Ok(JsValue::Object(mut prev)) = jsjson::parse(raw) else {
                return put_raw(&path);
            };
            let Some(cur) = read_record_file(&path) else {
                return put_raw(&path);
            };
            // `own_exit` = `Some(null)` when the operation's own door write left no exit.
            let ours = own_exit.is_some_and(|p| {
                cur.get("proxy").filter(|c| c.truthy()) == Some(p).filter(|p| p.truthy())
            });
            if ours || !keep_current_exit(&cur, &mut prev) {
                return put_raw(&path);
            }
            self.exit_kept.fetch_add(1, Ordering::Relaxed);
            let kept = JsValue::Object(prev);
            write_atomic_text(&path, &jsjson::stringify_pretty(&kept), Some(0o600))?;
            self.notify(&path, &kept);
            Ok(true)
        })
    }

    /// Read-modify-write of a record under the record lock without `patchVmRecord`'s
    /// `updated_at` stamp (Node writers that mutate the parsed record and `atomicWriteJson` it in
    /// one synchronous block: `writeSchedule`, `rememberComputer`, the identity writers). `f`
    /// answers whether to write; it may not move the exit. Missing record → `Ok(None)`.
    pub fn update<F>(&self, id: &str, f: F) -> Result<Option<JsObject>, VmFileError>
    where
        F: FnOnce(&mut JsObject) -> bool,
    {
        let path = self.checked_path(id)?;
        with_record_lock(&path, || {
            let Some(mut vm) = self.read(id)? else {
                return Ok(None);
            };
            let before = vm.clone();
            if !f(&mut vm) {
                return Ok(Some(vm));
            }
            if keep_current_exit(&before, &mut vm) {
                self.exit_kept.fetch_add(1, Ordering::Relaxed);
            }
            self.atomic_write_json(&path, &JsValue::Object(vm.clone()), Some(0o600))?;
            Ok(Some(vm))
        })
    }

    /// `patchVmRecord(projectRoot, id, patch)`. Missing record → `Ok(None)`. Read, patch and write
    /// hold the record lock (Node: one synchronous section), so no other write lands in between;
    /// a closure can not move the exit either (that is the exit door's job).
    pub fn patch<F>(&self, id: &str, f: F) -> Result<Option<JsObject>, VmFileError>
    where
        F: FnOnce(&mut JsObject) -> Patch,
    {
        let path = self.checked_path(id)?;
        let mut owner_changed = None;
        let out = with_record_lock(&path, || {
            let Some(mut vm) = self.read(id)? else {
                return Ok(None);
            };
            let before = vm.clone();
            match f(&mut vm) {
                Patch::Skip => return Ok(Some(vm)),
                Patch::Mutated => {}
                Patch::Assign(next) => vm.assign(&next),
            }
            if keep_current_exit(&before, &mut vm) {
                self.exit_kept.fetch_add(1, Ordering::Relaxed);
            }
            vm.set("updated_at", iso_from_ms(self.clock.now_ms()));
            self.atomic_write_json(&path, &JsValue::Object(vm.clone()), Some(0o600))?;
            let owner = |r: &JsObject| crate::lifecycle::normalize_owner_id(r.get("owner_user_id"));
            if owner(&before) != owner(&vm) {
                owner_changed = Some(before);
            }
            Ok(Some(vm))
        });
        if let (Some(before), Ok(Some(after)), Some(hook)) =
            (&owner_changed, &out, self.owner_hook.get())
        {
            hook(before, after);
        }
        out
    }

    /// `patchVmRecord(projectRoot, id, { ...fields })`.
    pub fn patch_assign(
        &self,
        id: &str,
        fields: &JsObject,
    ) -> Result<Option<JsObject>, VmFileError> {
        self.patch(id, |_| Patch::Assign(fields.clone()))
    }

    /// Whether the record file exists (`fs.existsSync`).
    pub fn exists(&self, id: &str) -> bool {
        self.checked_path(id)
            .map(|p| Path::new(&p).exists())
            .unwrap_or(false)
    }
}

/// Serialize local writers and fail fast if another process owns the pointer during handover.
pub fn with_active_pointer_lock<R>(
    active_path: &str,
    f: impl FnOnce(&Path) -> R,
) -> Result<R, String> {
    with_record_lock(active_path, || {
        let active = Path::new(active_path);
        let parent = active
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .map_err(|e| format!("active_pointer_lock_dir_failed: {}: {e}", parent.display()))?;
        let lock_path = parent.join(".active.json.lock");
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| {
                format!(
                    "active_pointer_lock_open_failed: {}: {e}",
                    lock_path.display()
                )
            })?;
        lock_file
            .try_lock()
            .map_err(|e| format!("active_pointer_flock_failed: {}: {e}", lock_path.display()))?;
        Ok(f(active))
    })
}

/// Write `vms/active.json` atomically under [`with_active_pointer_lock`] (`P2-2 / N3`), invoking
/// `on_activated` ONLY after the pointer write succeeds and returning an explicit `Err` if lock
/// acquisition or atomic write fails.
pub fn write_active_pointer_locked(
    active_path: &str,
    store: &VmStore,
    payload: &JsValue,
    on_activated: impl FnOnce(),
) -> Result<(), String> {
    with_active_pointer_lock(active_path, |_| {
        store
            .atomic_write_json(active_path, payload, None)
            .map_err(|e| format!("active_pointer_write_failed: {active_path}: {e}"))?;
        on_activated();
        Ok(())
    })?
}

/// Conditionally unlink `vms/active.json` under [`with_active_pointer_lock`] (`P2-2 / N3`):
/// - Checks `read_active() == Some(expected_id)` inside the lock;
/// - Invokes `on_cleared` ONLY after confirmed removal on disk (`Ok(())`);
/// - Returns `Ok(false)` when already absent (`NotFound`) or moved to another slot;
/// - Propagates lock-open and non-`NotFound` unlink errors as `Err` WITHOUT calling `on_cleared`.
pub fn clear_active_pointer_if_matches(
    active_path: &str,
    expected_id: &str,
    read_active: impl FnOnce() -> Option<String>,
    on_cleared: impl FnOnce(),
) -> Result<bool, String> {
    with_active_pointer_lock(active_path, |locked_path| {
        if read_active().as_deref() != Some(expected_id) {
            return Ok(false);
        }
        match fs::remove_file(locked_path) {
            Ok(()) => {
                on_cleared();
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!(
                "active_pointer_unlink_failed: {}: {e}",
                locked_path.display()
            )),
        }
    })?
}

#[cfg(test)]
mod p2_2_active_pointer_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn p2_2_active_pointer_propagates_lock_open_and_unlink_errors_without_notifying() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-active-ptr-p22-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let vms = tmp.join("vms");
        fs::create_dir_all(&vms).unwrap();
        let store = VmStore::new(
            tmp.to_string_lossy().as_ref(),
            Arc::new(crate::util::SystemClock),
        );
        let active_path = vms.join("active.json");
        let active_str = active_path.to_string_lossy().to_string();

        // 1. Lock-open failure (`.active.json.lock` is a directory!): BOTH write and clear MUST
        // return Err AND MUST NOT invoke their callbacks!
        let lock_dir = vms.join(".active.json.lock");
        fs::create_dir_all(&lock_dir).unwrap();
        let activated = AtomicBool::new(false);
        let mut payload = JsObject::new();
        payload.set("active_vm", "vm-1");
        let w_err = write_active_pointer_locked(
            &active_str,
            &store,
            &JsValue::Object(payload.clone()),
            || activated.store(true, Ordering::Release),
        )
        .unwrap_err();
        assert!(
            w_err.contains("active_pointer_lock_open_failed"),
            "expected lock open error, got: {w_err}"
        );
        assert!(
            !activated.load(Ordering::Acquire),
            "on_activated must NOT fire when lock open fails"
        );

        let cleared = AtomicBool::new(false);
        let c_err = clear_active_pointer_if_matches(
            &active_str,
            "vm-1",
            || Some("vm-1".into()),
            || cleared.store(true, Ordering::Release),
        )
        .unwrap_err();
        assert!(
            c_err.contains("active_pointer_lock_open_failed"),
            "expected lock open error on clear, got: {c_err}"
        );
        assert!(
            !cleared.load(Ordering::Acquire),
            "on_cleared must NOT fire when lock open fails"
        );
        fs::remove_dir_all(&lock_dir).unwrap();

        // 2. Unlink failure (`active.json` is a non-empty directory!): clear MUST return Err AND
        // MUST NOT invoke `on_cleared`!
        fs::create_dir_all(active_path.join("nested")).unwrap();
        let u_err = clear_active_pointer_if_matches(
            &active_str,
            "vm-1",
            || Some("vm-1".into()),
            || cleared.store(true, Ordering::Release),
        )
        .unwrap_err();
        assert!(
            u_err.contains("active_pointer_unlink_failed"),
            "expected unlink error, got: {u_err}"
        );
        assert!(
            !cleared.load(Ordering::Acquire),
            "on_cleared must NOT fire when unlink fails"
        );
        fs::remove_dir_all(&active_path).unwrap();

        // 3. Happy path: write notifies `on_activated`, clear notifies `on_cleared` after removal!
        write_active_pointer_locked(&active_str, &store, &JsValue::Object(payload), || {
            activated.store(true, Ordering::Release)
        })
        .unwrap();
        assert!(activated.load(Ordering::Acquire));
        assert!(active_path.is_file());
        let did_clear = clear_active_pointer_if_matches(
            &active_str,
            "vm-1",
            || Some("vm-1".into()),
            || cleared.store(true, Ordering::Release),
        )
        .unwrap();
        assert!(did_clear);
        assert!(cleared.load(Ordering::Acquire));
        assert!(!active_path.exists());

        let _ = fs::remove_dir_all(&tmp);
    }
}
