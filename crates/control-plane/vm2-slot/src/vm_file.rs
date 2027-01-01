//! Slot records are serialized as pretty JSON without a trailing newline (0600 atomic rename).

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

pub fn is_reserved_vm_id(id: &str) -> bool {
    let s = id.to_lowercase();
    s.is_empty() || RESERVED_VM_IDS.contains(&s.as_str()) || s.ends_with("-chat")
}

pub fn is_valid_vm_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && !is_reserved_vm_id(id)
}

pub fn is_vm_record_file(base: &str) -> bool {
    if !base.ends_with(".json") || base.starts_with('.') {
        return false;
    }
    !is_reserved_vm_id(&base[..base.len() - 5])
}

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
    out.sort();
    out
}

/// Refuses files whose content `id` differs from filename so one file cannot shadow another slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkippedRecord {
    DirectoryRead,
    Unreadable(String),
    NoId(String),
    IdMismatch { file: String, id: String },
}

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

pub fn list_slot_ids(dir: &str) -> Vec<String> {
    scan_vm_records(dir)
        .0
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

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

pub trait VmWriteHook: Send + Sync {
    fn on_vm_write(&self, path: &str, record: &JsValue) -> Result<(), String>;
}

pub enum Patch {
    Skip,
    Mutated,
    Assign(JsObject),
}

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

const EXIT_BASE_TTL: std::time::Duration = std::time::Duration::from_secs(2);

const EXIT_KEYS: [&str; 2] = ["proxy", "proxy_cli_enabled"];

struct ExitBase {
    first: JsObject,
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

/// Re-entrant per-path record lock. Lock order: `ExitController` first, record lock second;
/// `f` must not await, block on another runtime, or acquire the exit controller.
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

/// Asserted false by the exit door to enforce lock order (exit controller before record lock).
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

/// Non-door writes preserve the on-disk `proxy` and `proxy_cli_enabled` so stale snapshots
/// cannot overwrite a concurrent exit rebind.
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

fn process_hook() -> &'static std::sync::RwLock<Option<Arc<dyn VmWriteHook>>> {
    static HOOK: std::sync::OnceLock<std::sync::RwLock<Option<Arc<dyn VmWriteHook>>>> =
        std::sync::OnceLock::new();
    HOOK.get_or_init(Default::default)
}

static PROCESS_HOOK_FAILURES: AtomicU64 = AtomicU64::new(0);

pub fn set_process_write_hook(hook: Option<Arc<dyn VmWriteHook>>) -> Option<Arc<dyn VmWriteHook>> {
    let mut current = process_hook().write().unwrap_or_else(|p| p.into_inner());
    std::mem::replace(&mut *current, hook)
}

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

pub type OwnerChangeHook = Box<dyn Fn(&JsObject, &JsObject) + Send + Sync>;

pub struct VmStore {
    project_root: String,
    clock: Arc<dyn Clock>,
    hook: Option<Arc<dyn VmWriteHook>>,
    owner_hook: std::sync::OnceLock<OwnerChangeHook>,
    hook_failures: AtomicU64,
    exit_kept: AtomicU64,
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

    pub fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    pub fn exit_kept(&self) -> u64 {
        self.exit_kept.load(Ordering::Relaxed)
    }

    pub fn with_write_hook(mut self, hook: Arc<dyn VmWriteHook>) -> Self {
        self.hook = Some(hook);
        self
    }

    /// Runs after the write completes, outside the record lock.
    pub fn on_owner_change(&self, hook: OwnerChangeHook) {
        let _ = self.owner_hook.set(hook);
    }

    pub fn project_root(&self) -> &str {
        &self.project_root
    }

    pub fn hook_failures(&self) -> u64 {
        self.hook_failures.load(Ordering::Relaxed)
    }

    pub fn vms_dir(&self) -> String {
        jspath::join(&[&self.project_root, "vms"])
    }

    pub fn record_path(&self, id: &str) -> String {
        jspath::join(&[&self.project_root, "vms", &format!("{id}.json")])
    }

    fn checked_path(&self, id: &str) -> Result<String, VmFileError> {
        if !is_valid_vm_id(id) {
            return Err(VmFileError::InvalidId(id.to_string()));
        }
        Ok(self.record_path(id))
    }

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

    pub fn write(&self, id: &str, record: &JsObject) -> Result<(), VmFileError> {
        self.write_kept(id, record).map(|_| ())
    }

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

    pub fn read_exit_base(&self, id: &str) -> Option<JsObject> {
        let vm = self.read(id).ok().flatten()?;
        let now = std::time::Instant::now();
        let mut bases = self.exit_base.lock().unwrap_or_else(|p| p.into_inner());
        // Replace stale bases left by non-writing reads (e.g. enumeration) after EXIT_BASE_TTL.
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

    /// Only write allowed to move `proxy`; diffs against `read_exit_base` so concurrent field writes survive.
    /// Lock order: caller holds exit controller and must not hold a record lock.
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
            // Do not recreate a deleted/missing record from the exit door.
            let Some(mut cur) = read_record_file(&path) else {
                return Ok(());
            };
            let next = match base {
                Some(ExitBase { first, last, .. }) => {
                    // Diff EXIT_KEYS against `last` (what the controller validated) rather than `first`, which may
                    // predate an out-of-door restore and would drop a valid rebind.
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

    /// Restore pre-operation bytes while keeping any exit bound by another writer after `own_exit`.
    pub fn restore_raw(
        &self,
        id: &str,
        raw: &str,
        own_exit: Option<&JsValue>,
    ) -> Result<bool, VmFileError> {
        let path = self.checked_path(id)?;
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

    pub fn patch_assign(
        &self,
        id: &str,
        fields: &JsObject,
    ) -> Result<Option<JsObject>, VmFileError> {
        self.patch(id, |_| Patch::Assign(fields.clone()))
    }

    pub fn exists(&self, id: &str) -> bool {
        self.checked_path(id)
            .map(|p| Path::new(&p).exists())
            .unwrap_or(false)
    }
}

/// Serialize local writers and fail fast if another process holds the pointer during handover.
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

/// Invoke `on_activated` only after atomic pointer write succeeds under the pointer lock.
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

/// Invoke `on_cleared` only after confirmed unlink under the pointer lock.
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
