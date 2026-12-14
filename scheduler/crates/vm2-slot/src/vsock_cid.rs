//! Host-global virtio-vsock guest CID leases (`CID 1000..=65535`) for
//! custom-erofs KVM runners — port of `vm/kvm-vsock-cid.mjs` (2.0.148.2).
//! Production runs legacy 9p (no vsock), so nothing calls this today; it is
//! kept so a custom-erofs slot gets the same leases Node would hand out.
//!
//! Same file and lock as Node, so both control planes can share a host during
//! the rollback window: `data/run/vsock-cids.json` (`JSON.stringify(table,
//! null, 2) + "\n"`, `{schema_version: 1, next_cid, leases: {<vm>: {vm_id,
//! cid, owner_pid, allocated_at, updated_at}}}`, 0600, temp file + fsync +
//! rename) under `vsock-cids.json.lock` (`O_CREAT|O_EXCL`, content
//! `<pid>\n<ms>\n`, 200 attempts 5 ms apart, a lock older than 30 s is broken).
//! A CID is never recycled while its owner PID may be alive; a lease without
//! an owner PID is kept.
//!
//! Every function returns the object Node returns (key order and the
//! `undefined`-means-absent keys included) as a [`CidOutcome`]; what Node
//! throws is a [`CidError`].

use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};
use crate::util::{Clock, iso_from_ms};

pub const VSOCK_CID_MIN: i64 = 1000;
pub const VSOCK_CID_MAX: i64 = 65_535;
const LOCK_STALE_MS: i64 = 30_000;
const LOCK_RETRY_ATTEMPTS: u32 = 200;

/// What Node throws.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CidError(pub String);

impl From<std::io::Error> for CidError {
    fn from(e: std::io::Error) -> Self {
        CidError(e.to_string())
    }
}

/// The object a call resolves to.
#[derive(Clone, Debug, PartialEq)]
pub struct CidOutcome(pub JsObject);

impl CidOutcome {
    pub fn ok(&self) -> bool {
        self.0.get("ok") == Some(&JsValue::Bool(true))
    }

    pub fn code(&self) -> Option<&str> {
        self.0.get("code").and_then(JsValue::as_str)
    }

    pub fn cid(&self) -> Option<i64> {
        self.0
            .get("cid")
            .and_then(JsValue::as_f64)
            .filter(|n| n.fract() == 0.0)
            .map(|n| n as i64)
    }

    pub fn to_js(&self) -> JsValue {
        JsValue::Object(self.0.clone())
    }
}

/// `defaultVsockLeaseFile(projectRoot)`: `<project>/data/run/vsock-cids.json`.
pub fn default_vsock_lease_file(project_root: &Path) -> PathBuf {
    project_root
        .join("data")
        .join("run")
        .join("vsock-cids.json")
}

/// `defaultIsPidAlive(pid)`: `kill(pid, 0)` succeeds or fails with `EPERM`.
pub fn default_is_pid_alive(pid: &JsValue) -> bool {
    let Some(n) = int_of(pid) else {
        return false;
    };
    if n <= 0 || n > i64::from(i32::MAX) {
        return false;
    }
    // SAFETY: kill with signal 0 only checks for existence/permission; no signal is sent.
    let rc = unsafe { libc::kill(n as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// `Number.isInteger(v)` → the integer.
fn int_of(v: &JsValue) -> Option<i64> {
    match v {
        JsValue::Number(n) if n.is_finite() && n.fract() == 0.0 && n.abs() < 9.0e15 => {
            Some(*n as i64)
        }
        _ => None,
    }
}

/// `Number(v)` for the scalar inputs these functions take.
fn js_number(v: &JsValue) -> f64 {
    match v {
        JsValue::Null => 0.0,
        JsValue::Bool(b) => f64::from(u8::from(*b)),
        JsValue::Number(n) => *n,
        JsValue::String(s) => jsjson::js_string_to_number(s),
        _ => f64::NAN,
    }
}

fn is_nullish(v: Option<&JsValue>) -> bool {
    matches!(v, None | Some(JsValue::Null))
}

fn put(o: &mut JsObject, key: &str, v: Option<&JsValue>) {
    if let Some(v) = v {
        o.set(key, v.clone());
    }
}

/// `String(v)` of a lease field inside a message (`undefined` when absent).
fn text(v: Option<&JsValue>) -> String {
    v.map(JsValue::to_js_string)
        .unwrap_or_else(|| "undefined".into())
}

/// `normalizeOwnerPid(ownerPid)`.
fn normalize_owner_pid(owner_pid: Option<&JsValue>) -> Result<Option<i64>, CidError> {
    match owner_pid {
        None | Some(JsValue::Null) => Ok(None),
        Some(JsValue::String(s)) if s.is_empty() => Ok(None),
        Some(v) => {
            let n = js_number(v);
            if n.is_finite() && n.fract() == 0.0 && n > 0.0 {
                Ok(Some(n as i64))
            } else {
                Err(CidError(format!("invalid ownerPid: {}", v.to_js_string())))
            }
        }
    }
}

fn vm_id_of(vm_id: &str) -> String {
    js_trim(vm_id).to_string()
}

/// `{ schema_version: 1, next_cid, leases }` as read (unknown top-level keys dropped, like Node).
#[derive(Clone, Debug, PartialEq)]
pub struct LeaseTable {
    pub next_cid: i64,
    pub leases: JsObject,
}

impl LeaseTable {
    pub fn to_js(&self) -> JsValue {
        JsValue::Object(
            JsObject::new()
                .with("schema_version", 1)
                .with("next_cid", self.next_cid)
                .with("leases", self.leases.clone()),
        )
    }
}

/// The lease table file plus the clock and PID probe the functions use.
pub struct CidLeases<'a> {
    pub file: PathBuf,
    pub clock: &'a dyn Clock,
    pub is_pid_alive: &'a (dyn Fn(&JsValue) -> bool + Sync),
    /// Pid written into the lock file (`process.pid`).
    pub lock_pid: u32,
}

impl<'a> CidLeases<'a> {
    pub fn new(
        file: PathBuf,
        clock: &'a dyn Clock,
        is_pid_alive: &'a (dyn Fn(&JsValue) -> bool + Sync),
    ) -> Self {
        Self {
            file,
            clock,
            is_pid_alive,
            lock_pid: std::process::id(),
        }
    }

    fn alive(&self, v: Option<&JsValue>) -> bool {
        v.is_some_and(|v| (self.is_pid_alive)(v))
    }

    /// `isLeaseConfirmedExited(lease, isPidAlive)`: not an object → exited; no owner → kept.
    fn confirmed_exited(&self, lease: &JsValue) -> bool {
        match lease {
            JsValue::Object(o) => {
                !is_nullish(o.get("owner_pid")) && !self.alive(o.get("owner_pid"))
            }
            // An array is an object without `owner_pid`.
            JsValue::Array(_) => false,
            _ => true,
        }
    }

    fn now_iso(&self) -> String {
        iso_from_ms(self.clock.now_ms())
    }

    /// `withExclusiveLock(leaseFile, fn)`.
    fn locked<T>(&self, f: impl FnOnce() -> Result<T, CidError>) -> Result<T, CidError> {
        let dir = self.file.parent().unwrap_or(Path::new("."));
        if !dir.exists() {
            std::fs::create_dir_all(dir)?;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
        }
        let lock = PathBuf::from(format!("{}.lock", self.file.display()));
        let mut held = None;
        for _ in 0..LOCK_RETRY_ATTEMPTS {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&lock)
            {
                Ok(mut f) => {
                    f.write_all(
                        format!("{}\n{}\n", self.lock_pid, self.clock.now_ms()).as_bytes(),
                    )?;
                    held = Some(f);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let stale = std::fs::metadata(&lock)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| self.clock.now_ms() - d.as_millis() as i64 > LOCK_STALE_MS);
                    if stale == Some(true) {
                        let _ = std::fs::remove_file(&lock);
                        continue;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(e.into()),
            }
        }
        let Some(fd) = held else {
            return Err(CidError(format!(
                "failed to acquire vsock CID lease lock: {}",
                lock.display()
            )));
        };
        let out = f();
        drop(fd);
        let _ = std::fs::remove_file(&lock);
        out
    }

    /// `readLeaseTable(leaseFile)`.
    pub fn read_table(&self) -> LeaseTable {
        let fallback = LeaseTable {
            next_cid: VSOCK_CID_MIN,
            leases: JsObject::new(),
        };
        let Ok(text) = std::fs::read_to_string(&self.file) else {
            return fallback;
        };
        let Ok(JsValue::Object(parsed)) = jsjson::parse(&text) else {
            return fallback;
        };
        LeaseTable {
            next_cid: parsed
                .get("next_cid")
                .and_then(int_of)
                .map(|n| n.clamp(VSOCK_CID_MIN, VSOCK_CID_MAX))
                .unwrap_or(VSOCK_CID_MIN),
            leases: match parsed.get("leases") {
                Some(JsValue::Object(l)) => l.clone(),
                _ => JsObject::new(),
            },
        }
    }

    /// `writeLeaseTableAtomic(leaseFile, table)`.
    fn write_table(&self, table: &LeaseTable) -> Result<(), CidError> {
        let dir = self.file.parent().unwrap_or(Path::new("."));
        let base = self
            .file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let tmp = dir.join(format!(".{base}.tmp.{}", crate::util::random_hex(6)?));
        let body = format!("{}\n", jsjson::stringify_pretty(&table.to_js()));
        let res = (|| -> std::io::Result<()> {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(body.as_bytes())?;
            f.sync_all()?;
            drop(f);
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
            std::fs::rename(&tmp, &self.file)
        })();
        if let Err(e) = res {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }

    /// `allocateCid(vmId, { ownerPid })`.
    pub fn allocate(
        &self,
        vm_id: &str,
        owner_pid: Option<&JsValue>,
    ) -> Result<CidOutcome, CidError> {
        let id = vm_id_of(vm_id);
        if id.is_empty() {
            return Err(CidError("vmId is required for vsock CID allocation".into()));
        }
        let pid = normalize_owner_pid(owner_pid)?;
        self.locked(|| {
            let mut table = self.read_table();
            let existing = table.leases.get(&id).cloned();
            if let Some(JsValue::Object(mut ex)) = existing.clone() {
                if let Some(cid) = ex
                    .get("cid")
                    .and_then(int_of)
                    .filter(|c| (VSOCK_CID_MIN..=VSOCK_CID_MAX).contains(c))
                {
                    let owner = ex.get("owner_pid").cloned();
                    if let Some(p) = pid {
                        if !is_nullish(owner.as_ref())
                            && owner.as_ref() != Some(&JsValue::from(p))
                            && self.alive(owner.as_ref())
                        {
                            let owner = owner.unwrap_or(JsValue::Null);
                            return Ok(CidOutcome(
                                JsObject::new()
                                    .with("ok", false)
                                    .with("code", "vsock_cid_owner_alive")
                                    .with("vmId", id.clone())
                                    .with("cid", cid)
                                    .with("ownerPid", owner.clone())
                                    .with(
                                        "error",
                                        format!(
                                            "CID {cid} for {id} is still owned by live PID {}",
                                            owner.to_js_string()
                                        ),
                                    ),
                            ));
                        }
                        ex.set("owner_pid", p);
                        ex.set("updated_at", self.now_iso());
                        table.leases.set(id.clone(), ex.clone());
                        self.write_table(&table)?;
                    }
                    return Ok(CidOutcome(
                        JsObject::new()
                            .with("ok", true)
                            .with("vmId", id.clone())
                            .with("cid", cid)
                            .with(
                                "ownerPid",
                                ex.get("owner_pid").cloned().unwrap_or(JsValue::Null),
                            )
                            .with("reused", true),
                    ));
                }
            }
            let mut used = std::collections::BTreeSet::new();
            let entries: Vec<(String, JsValue)> = table.leases
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect();
            for (other, entry) in entries {
                if self.confirmed_exited(&entry) {
                    table.leases.remove(&other);
                } else if let Some(c) = entry.get("cid").and_then(int_of) {
                    used.insert(c);
                }
            }
            let next = table.next_cid;
            let total = VSOCK_CID_MAX - VSOCK_CID_MIN + 1;
            let chosen = (0..total)
                .map(|i| VSOCK_CID_MIN + (next - VSOCK_CID_MIN + i).rem_euclid(total))
                .find(|c| !used.contains(c));
            let Some(chosen) = chosen else {
                return Ok(CidOutcome(
                    JsObject::new()
                        .with("ok", false)
                        .with("code", "vsock_cid_exhausted")
                        .with("vmId", id.clone())
                        .with(
                            "error",
                            format!(
                                "all virtio-vsock CIDs ({VSOCK_CID_MIN}..{VSOCK_CID_MAX}) are actively leased"
                            ),
                        ),
                ));
            };
            let now = self.now_iso();
            table.leases.set(
                id.clone(),
                JsObject::new()
                    .with("vm_id", id.clone())
                    .with("cid", chosen)
                    .with("owner_pid", pid.map(JsValue::from).unwrap_or(JsValue::Null))
                    .with("allocated_at", now.clone())
                    .with("updated_at", now),
            );
            table.next_cid = if chosen >= VSOCK_CID_MAX {
                VSOCK_CID_MIN
            } else {
                chosen + 1
            };
            self.write_table(&table)?;
            Ok(CidOutcome(
                JsObject::new()
                    .with("ok", true)
                    .with("vmId", id.clone())
                    .with("cid", chosen)
                    .with("ownerPid", pid.map(JsValue::from).unwrap_or(JsValue::Null))
                    .with("reused", false),
            ))
        })
    }

    /// `releaseCid(vmId, { verifyExited })`.
    pub fn release(&self, vm_id: &str, verify_exited: bool) -> Result<CidOutcome, CidError> {
        let id = vm_id_of(vm_id);
        if id.is_empty() {
            return Err(CidError("vmId is required for vsock CID release".into()));
        }
        self.locked(|| {
            let mut table = self.read_table();
            let existing = table.leases.get(&id).cloned();
            let Some(existing) = existing.filter(JsValue::truthy) else {
                return Ok(CidOutcome(
                    JsObject::new()
                        .with("ok", true)
                        .with("released", false)
                        .with("vmId", id.clone())
                        .with("reason", "not_found"),
                ));
            };
            let owner = existing.get("owner_pid");
            if verify_exited && !is_nullish(owner) && self.alive(owner) {
                let mut o = JsObject::new()
                    .with("ok", false)
                    .with("released", false)
                    .with("code", "vsock_cid_owner_alive")
                    .with("vmId", id.clone());
                put(&mut o, "cid", existing.get("cid"));
                put(&mut o, "ownerPid", owner);
                o.set(
                    "error",
                    format!(
                        "refusing to release CID {}: owner PID {} is still alive",
                        text(existing.get("cid")),
                        text(owner)
                    ),
                );
                return Ok(CidOutcome(o));
            }
            table.leases.remove(&id);
            self.write_table(&table)?;
            let mut o = JsObject::new()
                .with("ok", true)
                .with("released", true)
                .with("vmId", id.clone());
            put(&mut o, "cid", existing.get("cid"));
            Ok(CidOutcome(o))
        })
    }

    /// `reconcileStaleCids()`.
    pub fn reconcile_stale(&self) -> Result<CidOutcome, CidError> {
        self.locked(|| {
            let mut table = self.read_table();
            let entries: Vec<(String, JsValue)> = table
                .leases
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect();
            let (mut removed, mut remaining) = (Vec::new(), Vec::new());
            for (vm, entry) in entries {
                if entry.is_null() {
                    // Node: `entry.cid` of null throws inside the lock.
                    return Err(CidError(
                        "Cannot read properties of null (reading 'cid')".into(),
                    ));
                }
                let mut row = JsObject::new().with("vmId", vm.clone());
                put(&mut row, "cid", entry.get("cid"));
                if self.confirmed_exited(&entry) {
                    put(&mut row, "ownerPid", entry.get("owner_pid"));
                    removed.push(JsValue::Object(row));
                    table.leases.remove(&vm);
                } else {
                    row.set(
                        "ownerPid",
                        entry
                            .get("owner_pid")
                            .filter(|p| !p.is_null())
                            .cloned()
                            .unwrap_or(JsValue::Null),
                    );
                    remaining.push(JsValue::Object(row));
                }
            }
            if !removed.is_empty() {
                self.write_table(&table)?;
            }
            Ok(CidOutcome(
                JsObject::new()
                    .with("ok", true)
                    .with("removed", JsValue::Array(removed))
                    .with("remaining", JsValue::Array(remaining)),
            ))
        })
    }

    /// `getCidLease(vmId)` (no lock, like Node).
    pub fn get_lease(&self, vm_id: &str) -> Option<JsValue> {
        let id = vm_id_of(vm_id);
        if id.is_empty() {
            return None;
        }
        self.read_table()
            .leases
            .get(&id)
            .filter(|v| v.truthy())
            .cloned()
    }

    /// `attachCidOwnerPid(vmId, ownerPid)`.
    pub fn attach_owner_pid(
        &self,
        vm_id: &str,
        owner_pid: Option<&JsValue>,
    ) -> Result<CidOutcome, CidError> {
        let id = vm_id_of(vm_id);
        let pid = normalize_owner_pid(owner_pid)?;
        let (false, Some(pid)) = (id.is_empty(), pid) else {
            return Err(CidError(
                "vmId and positive integer ownerPid are required".into(),
            ));
        };
        self.locked(|| {
            let mut table = self.read_table();
            let existing = table.leases.get(&id).cloned();
            let mut ex = match existing {
                Some(JsValue::Object(o)) => o,
                // An array takes the property but JSON.stringify drops it: table unchanged.
                Some(JsValue::Array(_)) => {
                    self.write_table(&table)?;
                    return Ok(CidOutcome(
                        JsObject::new()
                            .with("ok", true)
                            .with("vmId", id.clone())
                            .with("ownerPid", pid),
                    ));
                }
                // Strict-mode assignment on a primitive throws.
                Some(v) if v.truthy() => {
                    let kind = match v {
                        JsValue::String(_) => "string",
                        JsValue::Bool(_) => "boolean",
                        _ => "number",
                    };
                    return Err(CidError(format!(
                        "Cannot create property 'owner_pid' on {kind} '{}'",
                        v.to_js_string()
                    )));
                }
                _ => {
                    return Ok(CidOutcome(
                        JsObject::new()
                            .with("ok", false)
                            .with("code", "vsock_cid_not_found")
                            .with("vmId", id.clone())
                            .with("error", format!("no CID lease found for {id}")),
                    ));
                }
            };
            ex.set("owner_pid", pid);
            ex.set("updated_at", self.now_iso());
            let cid = ex.get("cid").cloned();
            table.leases.set(id.clone(), ex);
            self.write_table(&table)?;
            let mut o = JsObject::new().with("ok", true).with("vmId", id.clone());
            put(&mut o, "cid", cid.as_ref());
            o.set("ownerPid", pid);
            Ok(CidOutcome(o))
        })
    }

    /// `claimExistingCid(vmId, cid, { ownerPid })`: re-claim a runner's baked CID.
    pub fn claim_existing(
        &self,
        vm_id: &str,
        cid: &JsValue,
        owner_pid: Option<&JsValue>,
    ) -> Result<CidOutcome, CidError> {
        let id = vm_id_of(vm_id);
        let target = js_number(cid);
        if id.is_empty() {
            return Err(CidError("vmId is required for vsock CID claim".into()));
        }
        let target_ok = target.is_finite()
            && target.fract() == 0.0
            && (VSOCK_CID_MIN as f64..=VSOCK_CID_MAX as f64).contains(&target);
        if !target_ok {
            return Ok(CidOutcome(
                JsObject::new()
                    .with("ok", false)
                    .with("code", "vsock_cid_invalid")
                    .with("vmId", id.clone())
                    .with("cid", target)
                    .with(
                        "error",
                        format!("invalid virtio-vsock CID: {}", cid.to_js_string()),
                    ),
            ));
        }
        let target = target as i64;
        let pid = normalize_owner_pid(owner_pid)?;
        self.locked(|| {
            let mut table = self.read_table();
            let entries: Vec<(String, JsValue)> = table
                .leases
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect();
            for (other, entry) in entries {
                if other == id || entry.get("cid") != Some(&JsValue::from(target)) {
                    continue;
                }
                if self.confirmed_exited(&entry) {
                    table.leases.remove(&other);
                    continue;
                }
                let owner = entry.get("owner_pid").filter(|p| !p.is_null()).cloned();
                return Ok(CidOutcome(
                    JsObject::new()
                        .with("ok", false)
                        .with("code", "vsock_cid_conflict")
                        .with("vmId", id.clone())
                        .with("cid", target)
                        .with("conflictVmId", other.clone())
                        .with("conflictOwnerPid", owner.clone().unwrap_or(JsValue::Null))
                        .with(
                            "error",
                            format!(
                                "CID {target} is currently held by {other} (pid={})",
                                owner
                                    .map(|p| p.to_js_string())
                                    .unwrap_or_else(|| "pending".into())
                            ),
                        ),
                ));
            }
            let existing = table.leases.get(&id).cloned().filter(JsValue::truthy);
            if let Some(ex) = &existing {
                let owner = ex.get("owner_pid");
                if !is_nullish(owner)
                    && owner != pid.map(JsValue::from).as_ref()
                    && self.alive(owner)
                {
                    let mut o = JsObject::new()
                        .with("ok", false)
                        .with("code", "vsock_cid_owner_alive")
                        .with("vmId", id.clone());
                    put(&mut o, "cid", ex.get("cid"));
                    put(&mut o, "ownerPid", owner);
                    o.set(
                        "error",
                        format!(
                            "CID {} for {id} is still owned by live PID {}",
                            text(ex.get("cid")),
                            text(owner)
                        ),
                    );
                    return Ok(CidOutcome(o));
                }
            }
            let now = self.now_iso();
            let same_cid = existing
                .as_ref()
                .is_some_and(|e| e.get("cid") == Some(&JsValue::from(target)));
            let restored = !same_cid;
            let owner = match pid {
                Some(p) => JsValue::from(p),
                None if same_cid => existing
                    .as_ref()
                    .and_then(|e| e.get("owner_pid"))
                    .filter(|p| !p.is_null())
                    .cloned()
                    .unwrap_or(JsValue::Null),
                None => JsValue::Null,
            };
            let allocated = existing
                .as_ref()
                .and_then(|e| e.get("allocated_at"))
                .filter(|a| !restored && a.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from(now.clone()));
            table.leases.set(
                id.clone(),
                JsObject::new()
                    .with("vm_id", id.clone())
                    .with("cid", target)
                    .with("owner_pid", owner.clone())
                    .with("allocated_at", allocated)
                    .with("updated_at", now),
            );
            if table.next_cid == target {
                table.next_cid = if target >= VSOCK_CID_MAX {
                    VSOCK_CID_MIN
                } else {
                    target + 1
                };
            }
            self.write_table(&table)?;
            Ok(CidOutcome(
                JsObject::new()
                    .with("ok", true)
                    .with("vmId", id.clone())
                    .with("cid", target)
                    .with("ownerPid", owner)
                    .with("restored", restored),
            ))
        })
    }
}
