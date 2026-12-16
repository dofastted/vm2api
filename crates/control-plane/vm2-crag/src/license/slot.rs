//! The slot license directory and the [`super::LicenseBackend`] over it (`vm/crag-license.mjs`):
//! `run/crag-license/{device.json, registration.code}` (0600 in a 0700 directory owned by the
//! slot), the device X25519 key and machine code, CRAGL1 / CRAGU1 / CRAGS1 resolution
//! (`getCragLicense`), host-permit activation / release / removal, the files guest publication
//! exports, the shared installation grant, and the device-voucher calls.

use super::token::{self, DeviceRecord, LResult, LicenseError, SJson, sha_hex};
use super::{ActivateOpts, LicenseBackend, LicenseView, PackageAuthority, PackageTrust, TargetIds};
use crate::env::HostEnv;
use crate::error::{CragError, CragResult};
use crate::fetch::{Fetch, FetchRequest};
use crate::fsx::{self, Meta};
use crate::js;
use crate::subscription::{is_kvm_runtime, is_valid_vm_id};
use serde_json::{Map, Value, json};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const DEVICE_ACTIVATION_URL: &str = "https://www.vm2api.org/v1/device-activation";
const NINE_P: u32 = 0x01021997;
const WSL: u32 = 0x53464846;

fn fail<T>(code: &str) -> LResult<T> {
    Err(LicenseError::new(code))
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// `CRAG_LICENSE_VM_ID`.
fn license_vm_id(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

/// `slotRuntimeOwner(vm)` (uid = `KIN_VM_UID_BASE` + slot index, gid = `KIN_VM_GID`).
pub fn default_slot_owner(vm: &Value) -> (u32, u32) {
    let idx = |t: &str| -> Option<u64> {
        let digits = if t.len() > 3
            && t[..3].eq_ignore_ascii_case("vm-")
            && t[3..].bytes().all(|b| b.is_ascii_digit())
        {
            Some(&t[3..])
        } else if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
            Some(t)
        } else {
            None
        };
        digits
            .and_then(|d| d.parse::<u64>().ok())
            .filter(|n| *n != 0)
    };
    let n = idx(s(vm, "id")).or_else(|| idx(s(vm, "name"))).unwrap_or(1);
    let base: u64 = std::env::var("KIN_VM_UID_BASE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10000);
    let gid: u32 = std::env::var("KIN_VM_GID")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(987);
    ((base + n) as u32, gid)
}

/// `slotRuntimeOwner(vm)` → (uid, gid).
pub type OwnerFn = Arc<dyn Fn(&Value) -> (u32, u32) + Send + Sync>;

/// Construction parameters of [`FsLicense`].
#[derive(Clone)]
pub struct FsLicenseConfig {
    pub project_root: PathBuf,
    /// `KIN_SLOT_RUN_ROOT`.
    pub run_root: Option<PathBuf>,
    /// `KIN_DATA_DIR` (host subscription public directory).
    pub kin_data_dir: Option<PathBuf>,
    /// `slotRuntimeOwner(vm)` → (uid, gid).
    pub owner: OwnerFn,
    /// `listVms` + `getVm` (for the shared universal grant scan).
    pub list_vms: Arc<dyn Fn() -> Vec<Value> + Send + Sync>,
    pub device_activation_url: String,
}

/// The file-backed license layer.
pub struct FsLicense {
    cfg: FsLicenseConfig,
    env: HostEnv,
    trust: Arc<dyn PackageTrust>,
    fetch: Arc<dyn Fetch>,
    redeeming: Mutex<std::collections::HashSet<PathBuf>>,
}

/// `deviceContext()` result.
#[derive(Clone, Debug)]
pub struct DeviceContext {
    pub dir: PathBuf,
    pub device: DeviceRecord,
    pub machine_code: String,
}

impl FsLicense {
    pub fn new(
        cfg: FsLicenseConfig,
        env: HostEnv,
        trust: Arc<dyn PackageTrust>,
        fetch: Arc<dyn Fetch>,
    ) -> Self {
        Self {
            cfg,
            env,
            trust,
            fetch,
            redeeming: Mutex::new(Default::default()),
        }
    }

    fn root(&self) -> &Path {
        &self.cfg.project_root
    }

    fn running_as_root(&self) -> bool {
        self.env.uid == 0
    }

    /// The uid that must own a slot's private files (`runtimeFileOwner(vm).uid` as root, else us).
    fn owner_uid(&self, vm: &Value) -> u32 {
        if self.running_as_root() {
            (self.cfg.owner)(vm).0
        } else {
            self.env.uid
        }
    }

    fn authority(&self, vm: Option<&Value>, prefer_installed: bool) -> LResult<PackageAuthority> {
        self.trust.slot_authority(vm, prefer_installed)
    }

    /// `cragLicenseDirectory(projectRoot, vm)`.
    pub fn license_directory(&self, vm: &Value) -> LResult<PathBuf> {
        let id = s(vm, "id");
        if !token::is_text(id) || !license_vm_id(id) {
            return fail("license_unconfigured");
        }
        let run_dir = match &self.cfg.run_root {
            Some(r) if !r.as_os_str().is_empty() => r.join(id),
            _ => match vm
                .get("runtime")
                .and_then(|r| r.get("worker_run_dir"))
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())
            {
                Some(d) => PathBuf::from(d),
                None => self.root().join("vms").join(id).join("run"),
            },
        };
        Ok(run_dir.join("crag-license"))
    }

    /// `cragUniversalDirectory(projectRoot)`.
    pub fn universal_directory(&self) -> PathBuf {
        match &self.cfg.run_root {
            Some(r) if !r.as_os_str().is_empty() => r.join("crag-universal"),
            _ => self.root().join("run").join("crag-universal"),
        }
    }

    /// `checkDirectory(dir, create, vm)`.
    fn check_directory(&self, dir: &Path, create: bool, vm: &Value) -> CragResult<()> {
        if !self.env.linux {
            return Err(LicenseError::new("license_unconfigured").into());
        }
        let absolute = fsx::resolve(dir);
        if fsx::is_drvfs(&absolute) {
            return Err(LicenseError::new("license_unconfigured").into());
        }
        let mut cursor = PathBuf::from("/");
        for part in absolute.iter().skip(1) {
            cursor.push(part);
            match fsx::lstat(&cursor) {
                Ok(st) => {
                    if !st.is_dir() || st.is_symlink() {
                        return Err(LicenseError::invalid().into());
                    }
                }
                Err(e) if fsx::is_enoent(&e) && create => {
                    use std::os::unix::fs::DirBuilderExt;
                    std::fs::DirBuilder::new().mode(0o700).create(&cursor)?;
                }
                Err(e) => return Err(CragError::io(&e)),
            }
        }
        let real = std::fs::canonicalize(dir)?;
        if fsx::is_drvfs(&real) || (self.env.fs_magic)(dir) == Some(NINE_P) {
            return Err(LicenseError::new("license_unconfigured").into());
        }
        if create {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            if self.running_as_root() {
                let (u, g) = (self.cfg.owner)(vm);
                std::os::unix::fs::chown(dir, Some(u), Some(g))?;
            }
        }
        let st = fsx::stat(dir)?;
        if st.mode & 0o777 != 0o700 || st.uid != self.owner_uid(vm) {
            return Err(LicenseError::invalid().into());
        }
        Ok(())
    }

    /// `readPrivate(file)`.
    fn read_private(&self, file: &Path) -> CragResult<String> {
        let mut f = fsx::open_read_nofollow(file)?;
        let st = fsx::fstat(&f)?;
        let dir_uid = fsx::stat(file.parent().unwrap_or(Path::new("/")))?.uid;
        if !st.is_file() || st.mode & 0o777 != 0o600 || st.uid != dir_uid || st.size > 32768 {
            return Err(LicenseError::invalid().into());
        }
        let b = fsx::read_at_start(&mut f, st.size as usize + 1)?;
        Ok(String::from_utf8_lossy(&b).into_owned())
    }

    /// `writePrivate(dir, name, data, vm, replace)`.
    fn write_private(
        &self,
        dir: &Path,
        name: &str,
        data: &str,
        vm: &Value,
        replace: bool,
    ) -> CragResult<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let tmp = dir.join(format!(".{name}.{}", self.env.random_uuid()));
        let result: CragResult<()> = (|| {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(data.as_bytes())?;
            if self.running_as_root() {
                let (u, g) = (self.cfg.owner)(vm);
                std::os::unix::fs::fchown(&f, Some(u), Some(g))?;
            }
            f.sync_all()?;
            drop(f);
            let target = dir.join(name);
            if replace {
                if let Ok(st) = fsx::lstat(&target) {
                    if !st.is_file() || st.is_symlink() {
                        return Err(LicenseError::invalid().into());
                    }
                }
                std::fs::rename(&tmp, &target)?;
            } else {
                std::fs::hard_link(&tmp, &target)?;
            }
            Ok(())
        })();
        fsx::rm_force(&tmp);
        result
    }

    /// `storedRegistration(dir)`: the trimmed registration code, `""` when absent.
    fn stored_registration(&self, dir: &Path) -> CragResult<String> {
        match self.read_private(&dir.join("registration.code")) {
            Ok(t) => Ok(crate::host_id::js_trim(&t).to_string()),
            Err(e) if e.code == "ENOENT" => Ok(String::new()),
            Err(e) => Err(e),
        }
    }

    fn machine_file(&self, vm: &Value) -> PathBuf {
        self.root().join("vms").join(s(vm, "id")).join("machine-id")
    }

    /// `kvmSubscriptionMachineId(vm)`.
    fn kvm_subscription_machine_id(vm: &Value) -> LResult<String> {
        let m = vm
            .get("fingerprint")
            .and_then(|f| f.get("guest_machine_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if m.len() != 32
            || !m
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || m.bytes().all(|b| b == b'0')
        {
            return fail("license_unconfigured");
        }
        Ok(m.to_string())
    }

    /// `readKvmSubscriptionMachineId(projectRoot, vm)`.
    pub fn read_kvm_subscription_machine_id(
        &self,
        vm: &Value,
        allow_missing: bool,
    ) -> LResult<String> {
        let guest = Self::kvm_subscription_machine_id(vm)?;
        let mut f = match fsx::open_read_nofollow(&self.machine_file(vm)) {
            Ok(f) => f,
            Err(e) if allow_missing && fsx::is_enoent(&e) => return Ok(guest),
            Err(_) => return fail("license_unconfigured"),
        };
        let st = fsx::fstat(&f).map_err(|_| LicenseError::new("license_unconfigured"))?;
        if !st.is_file() || st.size < 32 || st.size > 33 {
            return fail("license_unconfigured");
        }
        let b = fsx::read_at_start(&mut f, 34)
            .map_err(|_| LicenseError::new("license_unconfigured"))?;
        let text = String::from_utf8_lossy(&b).into_owned();
        let machine = crate::host_id::js_trim(&text).to_string();
        if machine.len() != 32
            || !machine
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            || (text != machine && text != format!("{machine}\n"))
        {
            return fail("license_unconfigured");
        }
        if machine != guest {
            return fail("license_binding_mismatch");
        }
        Ok(machine)
    }

    fn kvm_guest_id(vm: &Value) -> String {
        let fp = vm.get("fingerprint");
        let pick = |k: &str| {
            fp.and_then(|f| f.get(k))
                .filter(|v| js::truthy(Some(v)))
                .map(|v| match v {
                    Value::String(x) => x.clone(),
                    o => js::stringify(o),
                })
        };
        let raw = pick("guest_machine_id")
            .or_else(|| pick("machine_id"))
            .unwrap_or_default();
        crate::host_id::js_trim(&raw)
            .replace('-', "")
            .to_lowercase()
    }

    /// `deviceContext(projectRoot, vm, initialize, subscription)`.
    pub fn device_context(
        &self,
        vm: &Value,
        initialize: bool,
        subscription: bool,
    ) -> CragResult<DeviceContext> {
        let kvm = is_kvm_runtime(vm);
        let node = js::truthy(vm.get("node_id"));
        if !subscription && (node || kvm) {
            return Err(LicenseError::new("license_unconfigured").into());
        }
        let machine = if kvm && !node {
            self.read_kvm_subscription_machine_id(vm, false)?
        } else {
            let t = std::fs::read(self.machine_file(vm))
                .map_err(|_| LicenseError::new("license_unconfigured"))?;
            let m = crate::host_id::js_trim(&String::from_utf8_lossy(&t)).to_string();
            if m.len() != 32 || !m.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(LicenseError::new("license_unconfigured").into());
            }
            if kvm && Self::kvm_guest_id(vm) != m {
                return Err(LicenseError::new("license_binding_mismatch").into());
            }
            m
        };
        let id = s(vm, "id").to_string();
        let hash = sha_hex(machine.as_bytes());
        let dir = self.license_directory(vm)?;
        self.check_directory(&dir, initialize, vm)?;
        let device_text = match self.read_private(&dir.join("device.json")) {
            Ok(t) => t,
            Err(e) if e.code == "ENOENT" && initialize => {
                let mut sk = self.env.random_bytes(32);
                sk[0] &= 248;
                sk[31] &= 127;
                sk[31] |= 64;
                let mut sk32 = [0u8; 32];
                sk32.copy_from_slice(&sk);
                let pk = token::x25519_public(&sk32);
                let device = json!({
                    "version": 1, "product": "crag-v2", "vm_id": id, "machine_id_hash": hash,
                    "private_key": js::b64url(&sk32), "public_key": js::b64url(&pk),
                });
                match self.write_private(
                    &dir,
                    "device.json",
                    &format!("{}\n", js::stringify(&device)),
                    vm,
                    false,
                ) {
                    Ok(()) => js::stringify(&device),
                    Err(e) if e.code == "EEXIST" => self.read_private(&dir.join("device.json"))?,
                    Err(e) => return Err(e),
                }
            }
            Err(e) => return Err(e),
        };
        let device: Value =
            js::parse(&device_text).ok_or_else(|| CragError::raw("SyntaxError", "device.json"))?;
        if device.get("version").and_then(Value::as_f64) != Some(1.0)
            || s(&device, "product") != "crag-v2"
            || device.get("vm_id").and_then(Value::as_str) != Some(id.as_str())
            || device.get("machine_id_hash").and_then(Value::as_str) != Some(hash.as_str())
        {
            return Err(LicenseError::new("license_binding_mismatch").into());
        }
        let sk = token::decode_license_bytes(s(&device, "private_key"), Some(32))?;
        let pk = token::decode_license_bytes(s(&device, "public_key"), Some(32))?;
        let mut sk32 = [0u8; 32];
        sk32.copy_from_slice(&sk);
        if token::x25519_public(&sk32).as_slice() != pk.as_slice() {
            return Err(LicenseError::invalid().into());
        }
        let record = DeviceRecord {
            vm_id: id.clone(),
            machine_id_hash: hash.clone(),
            private_key: s(&device, "private_key").into(),
            public_key: s(&device, "public_key").into(),
        };
        let challenge = json!({ "version": 1, "product": "crag-v2", "vm_id": id, "machine_id_hash": hash, "device_public_key": record.public_key });
        Ok(DeviceContext {
            dir,
            device: record,
            machine_code: format!(
                "CRAGM1.{}",
                js::b64url(js::stringify(&challenge).as_bytes())
            ),
        })
    }

    fn device_json(ctx: &DeviceContext) -> Value {
        json!({
            "version": 1, "product": "crag-v2", "vm_id": ctx.device.vm_id, "machine_id_hash": ctx.device.machine_id_hash,
            "private_key": ctx.device.private_key, "public_key": ctx.device.public_key,
        })
    }

    /// `subscriptionSlot(vm)`.
    fn subscription_slot(&self, vm: &Value) -> LResult<()> {
        let kvm = is_kvm_runtime(vm);
        let runtime = vm
            .get("runtime")
            .and_then(|r| r.get("type"))
            .or_else(|| vm.get("runtime_type"))
            .and_then(Value::as_str)
            .filter(|x| !x.is_empty())
            .unwrap_or("docker")
            .trim()
            .to_lowercase();
        let platform = s(vm, "node_platform");
        if !self.env.linux
            || (runtime != "docker" && !kvm)
            || platform == "darwin"
            || platform == "macos"
        {
            return fail("license_unconfigured");
        }
        let id = s(vm, "id");
        if !token::is_text(id) || id.len() > 256 {
            return fail("license_unconfigured");
        }
        Ok(())
    }

    /// `subscriptionStorage(dir, vm, action)`: pin the directory, read files through it, and let
    /// `current()` prove nothing moved.
    fn with_storage<T>(
        &self,
        dir: &Path,
        vm: Option<&Value>,
        action: impl FnOnce(&mut Storage) -> CragResult<T>,
    ) -> CragResult<T> {
        let absolute = fsx::resolve(dir);
        if !self.env.linux || fsx::is_drvfs(&absolute) {
            return Err(LicenseError::new("license_unconfigured").into());
        }
        let fd = open_pinned(&absolute, &self.env)?;
        let dst = fsx::fstat_fd(&fd)?;
        let owner = vm.map(|v| self.owner_uid(v));
        let bad = match owner {
            Some(o) => dst.mode & 0o7777 != 0o700 || dst.uid != o,
            None => dst.mode & 0o022 != 0,
        };
        if bad {
            return Err(LicenseError::invalid().into());
        }
        let mut st = Storage {
            dir: absolute,
            fd,
            dir_meta: dst,
            owner,
            stamps: Vec::new(),
            env: self.env.clone(),
        };
        st.ready()?;
        action(&mut st)
    }

    fn subscription_device(storage: &mut Storage, ctx: &DeviceContext) -> CragResult<()> {
        let raw = storage.read("device.json", 65536)?;
        let d = token::subscription_json(&raw, 0)?;
        let SJson::Obj(fields) = &d else {
            return Err(LicenseError::invalid().into());
        };
        let keys = [
            "version",
            "product",
            "vm_id",
            "machine_id_hash",
            "private_key",
            "public_key",
        ];
        if fields.len() != keys.len() || keys.iter().any(|k| d.get(k).is_none()) {
            return Err(LicenseError::invalid().into());
        }
        let want = Self::device_json(ctx);
        for k in keys {
            let ok = match (d.get(k), want.get(k)) {
                (Some(SJson::Int(n)), Some(w)) => w.as_u64() == Some(*n),
                (Some(SJson::Str(x)), Some(w)) => w.as_str() == Some(x.as_str()),
                _ => false,
            };
            if !ok {
                return Err(LicenseError::new("license_binding_mismatch").into());
            }
        }
        Ok(())
    }

    fn host_public_dir(&self) -> PathBuf {
        crate::subscription::files::SubPaths::new(self.root(), self.cfg.kin_data_dir.as_deref())
            .public_dir
    }

    /// `subscriptionBinding(projectRoot, vm, slotPermit, opts)`.
    fn subscription_binding(
        &self,
        vm: &Value,
        permit: &str,
        mode: BindingMode,
        opts: &ActivateOpts,
        authority: &PackageAuthority,
    ) -> CragResult<BindingOut> {
        self.subscription_slot(vm)?;
        let ctx = self.device_context(vm, false, true)?;
        let ctx_dir = ctx.dir.clone();
        self.with_storage(&ctx_dir, Some(vm), |private| {
            Self::subscription_device(private, &ctx)?;
            match private.read("registration.code", 65536) {
                Ok(b) => {
                    let stored = std::str::from_utf8(&b).map_err(|_| LicenseError::invalid())?;
                    let stored = crate::host_id::js_trim(stored);
                    if mode != BindingMode::Activate && stored != permit {
                        return Err(LicenseError::invalid().into());
                    }
                }
                Err(e) if mode == BindingMode::Activate && e.code == "ENOENT" => {}
                Err(e) => return Err(e),
            }
            let public = self.host_public_dir();
            self.with_storage(&public, None, |host| {
                let host_id_raw = host.read("host_id", 65)?;
                let host_id = crate::host_id::js_trim(
                    std::str::from_utf8(&host_id_raw).map_err(|_| LicenseError::invalid())?,
                )
                .to_string();
                let entitlement_code = match &opts.candidate_entitlement {
                    Some(c) => c.clone(),
                    None => {
                        let b = host.read(
                            "entitlement.code",
                            token::MAX_CRAG_HOST_ENTITLEMENT_BYTES as u64 + 1,
                        )?;
                        crate::host_id::js_trim(
                            std::str::from_utf8(&b).map_err(|_| LicenseError::invalid())?,
                        )
                        .to_string()
                    }
                };
                let entitlement =
                    token::host_entitlement(&entitlement_code, &host_id, &authority.public_key)?;
                let p = token::parse_slot_permit(permit, &authority.public_key)?;
                token::check_permit_binding(
                    permit,
                    &p,
                    &entitlement,
                    &ctx.device,
                    &authority.key_id,
                    &token::PermitCheck {
                        seat: opts.seat,
                        verified_rights: opts.verified_rights.as_ref(),
                    },
                )?;
                if self.device_context(vm, false, true)?.machine_code != ctx.machine_code {
                    return Err(LicenseError::new("license_binding_mismatch").into());
                }
                private.current()?;
                host.current()?;
                let time_error = token::host_time_error(&entitlement, self.env.now_s());
                if mode == BindingMode::Export {
                    if let Some(t) = time_error {
                        return Err(LicenseError::new(t).into());
                    }
                    return Ok(BindingOut::Files(json!({
                        "device": js::stringify(&Self::device_json(&ctx)),
                        "permit": permit,
                        "hostId": host_id,
                        "entitlement": entitlement_code,
                    })));
                }
                if mode == BindingMode::Activate {
                    if let Some(t) = time_error {
                        return Err(LicenseError::new(t).into());
                    }
                    if opts.candidate_entitlement.is_none() {
                        self.write_private(
                            &private.dir,
                            "registration.code",
                            &format!("{permit}\n"),
                            vm,
                            true,
                        )?;
                        private.sync()?;
                    }
                }
                let mut lic = match time_error {
                    Some(t) => LicenseView::failure(s(vm, "id"), t).0,
                    None => json!({ "status": "valid", "valid": true, "vm_id": s(vm, "id") }),
                };
                let o = lic.as_object_mut().ok_or_else(LicenseError::invalid)?;
                o.insert("kind".into(), json!("online"));
                o.insert("scope".into(), json!("host"));
                o.insert("binding".into(), json!("host"));
                o.insert("license_id".into(), json!(format!("{host_id}:{}", p.seat)));
                o.insert("host_id".into(), json!(host_id));
                o.insert("seat".into(), json!(p.seat));
                o.insert("revision".into(), public_int(entitlement.revision));
                o.insert("slot_limit".into(), entitlement.slot_limit.to_json());
                o.insert("issued_at".into(), public_int(entitlement.issued_at));
                o.insert("not_before".into(), public_int(entitlement.issued_at));
                o.insert("expires_at".into(), public_int(entitlement.expires_at));
                Ok(BindingOut::License {
                    license: LicenseView(lic),
                    machine_code: ctx.machine_code.clone(),
                })
            })
        })
    }

    /// `readCragSubscriptionFiles(projectRoot, vm)` → `{ device, permit, hostId, entitlement }`.
    pub fn read_subscription_files(&self, vm: &Value) -> CragResult<Option<Value>> {
        let permit = self.stored_registration(&self.license_directory(vm)?)?;
        if !selects_subscription(&permit) {
            return Ok(None);
        }
        let authority = self.authority(Some(vm), true)?;
        match self.subscription_binding(
            vm,
            &permit,
            BindingMode::Export,
            &ActivateOpts::default(),
            &authority,
        )? {
            BindingOut::Files(f) => Ok(Some(f)),
            _ => Ok(None),
        }
    }

    /// `readKvmCragLicense(projectRoot, vm)` → the files a guest receives, or `None`.
    pub fn read_kvm_license(&self, vm: &Value) -> CragResult<Option<Value>> {
        let permit = self.stored_registration(&self.license_directory(vm)?)?;
        if selects_subscription(&permit) {
            let authority = self.authority(Some(vm), true)?;
            return match self.subscription_binding(
                vm,
                &permit,
                BindingMode::Export,
                &ActivateOpts::default(),
                &authority,
            )? {
                BindingOut::Files(f) => Ok(Some(f)),
                _ => Ok(None),
            };
        }
        let now = self.env.now_s();
        if permit.starts_with("CRAGU1.") {
            let a = self.authority(Some(vm), true)?;
            if token::verify_universal(&permit, &a.public_key, &a.key_id, now)?.get("valid")
                == Some(&Value::Bool(true))
            {
                return Ok(Some(json!({ "permit": permit })));
            }
        }
        let shared = self.read_universal_code()?;
        if let Some(code) = shared {
            let a = self.authority(Some(vm), true)?;
            if token::verify_universal(&code, &a.public_key, &a.key_id, now)?.get("valid")
                == Some(&Value::Bool(true))
            {
                return Ok(Some(json!({ "permit": code })));
            }
        }
        Ok(None)
    }

    /// `readUniversalCode(projectRoot)`: the installation grant, else the one code every local
    /// slot agrees on.
    pub fn read_universal_code(&self) -> CragResult<Option<String>> {
        match self.stored_registration(&self.universal_directory()) {
            Ok(c) if c.starts_with("CRAGU1.") => return Ok(Some(c)),
            Ok(_) => {}
            Err(e) if e.code == "ENOENT" => {}
            Err(e) => return Err(e),
        }
        let mut found = String::new();
        for vm in (self.cfg.list_vms)() {
            if js::truthy(vm.get("node_id")) {
                continue;
            }
            let code = match self
                .license_directory(&vm)
                .map_err(CragError::from)
                .and_then(|d| self.stored_registration(&d))
            {
                Ok(c) => c,
                Err(e) if e.code == "ENOENT" => String::new(),
                Err(_) => continue,
            };
            if !code.starts_with("CRAGU1.") {
                continue;
            }
            if found.is_empty() {
                found = code;
            } else if found != code {
                return Ok(None);
            }
        }
        Ok((!found.is_empty()).then_some(found))
    }

    fn shared_universal_license(&self, vm: &Value, prefer: bool) -> CragResult<Option<Value>> {
        let Some(stored) = self.read_universal_code()? else {
            return Ok(None);
        };
        let a = self.authority(Some(vm), prefer)?;
        match token::verify_universal(&stored, &a.public_key, &a.key_id, self.env.now_s()) {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.code == "license_payload_key_mismatch" => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn with_machine_code(
        &self,
        vm: &Value,
        license: Value,
        initialize: bool,
    ) -> (LicenseView, Option<String>, Option<String>) {
        if !initialize {
            return (LicenseView(license), Some(String::new()), None);
        }
        match (
            self.device_context(vm, true, false),
            self.authority(Some(vm), true),
        ) {
            (Ok(ctx), Ok(a)) => (LicenseView(license), Some(ctx.machine_code), Some(a.key_id)),
            _ => (LicenseView(license), Some(String::new()), None),
        }
    }

    /// `getCragLicense(projectRoot, vm, { initialize, preferInstalled })` →
    /// (license, machine_code, payload_key_id).
    pub fn get_crag_license(
        &self,
        vm: &Value,
        initialize: bool,
        prefer: bool,
    ) -> (LicenseView, Option<String>, Option<String>) {
        let mut ctx_code: Option<String> = None;
        let r: CragResult<(LicenseView, Option<String>, Option<String>)> = (|| {
            let dir = self.license_directory(vm)?;
            let stored = self.stored_registration(&dir)?;
            if selects_subscription(&stored) {
                let a = self.authority(Some(vm), prefer)?;
                return match self.subscription_binding(
                    vm,
                    &stored,
                    BindingMode::Read,
                    &ActivateOpts::default(),
                    &a,
                )? {
                    BindingOut::License {
                        license,
                        machine_code,
                    } => Ok((license, Some(machine_code), None)),
                    BindingOut::Files(_) => Err(LicenseError::invalid().into()),
                };
            }
            let now = self.env.now_s();
            if stored.starts_with("CRAGU1.") {
                let a = self.authority(Some(vm), prefer)?;
                let lic = token::verify_universal(&stored, &a.public_key, &a.key_id, now)?;
                let chosen = if lic.get("valid") == Some(&Value::Bool(true)) {
                    lic
                } else {
                    self.shared_universal_license(vm, prefer)?.unwrap_or(lic)
                };
                return Ok(self.with_machine_code(vm, chosen, initialize));
            }
            if !stored.starts_with("CRAGL1.") {
                if let Some(grant) = self.shared_universal_license(vm, prefer)? {
                    return Ok(self.with_machine_code(vm, grant, initialize));
                }
            }
            if stored.is_empty() {
                let target = self.authority(Some(vm), prefer)?;
                let absent = LicenseView::failure(s(vm, "id"), "license_required");
                if js::truthy(vm.get("node_id")) {
                    return Ok((absent, Some(String::new()), None));
                }
                if is_kvm_runtime(vm) {
                    if initialize {
                        let mc = self.prepare_subscription_binding(vm, true)?;
                        return Ok((absent, Some(mc), Some(target.key_id)));
                    }
                    return Ok((absent, Some(String::new()), None));
                }
                if !initialize && !fsx::exists(&self.machine_file(vm)) {
                    return Ok((absent, Some(String::new()), None));
                }
                let ctx = self.device_context(vm, initialize, false)?;
                return Ok((absent, Some(ctx.machine_code), Some(target.key_id)));
            }
            let ctx = self.device_context(vm, initialize, false)?;
            ctx_code = Some(ctx.machine_code.clone());
            let a = self.authority(Some(vm), prefer)?;
            let lic =
                token::verify_registration(&stored, &ctx.device, &a.public_key, &a.key_id, now)?;
            Ok((LicenseView(lic), Some(ctx.machine_code), Some(a.key_id)))
        })();
        match r {
            Ok(x) => x,
            Err(e) => {
                let code = if token::known_code(&e.code) {
                    e.code.clone()
                } else if e.code == "ENOENT" {
                    "license_required".into()
                } else {
                    "license_invalid".into()
                };
                let code = if token::state_of(&code).is_none() && !token::known_code(&code) {
                    "license_invalid".into()
                } else {
                    code
                };
                (
                    LicenseView::failure(s(vm, "id"), &code),
                    Some(ctx_code.unwrap_or_default()),
                    None,
                )
            }
        }
    }

    /// `activateCragSubscriptionBinding(projectRoot, vm, permit, opts)` → (license, machine_code).
    pub fn activate_subscription_binding(
        &self,
        vm: &Value,
        permit: &str,
        opts: &ActivateOpts,
    ) -> Result<(LicenseView, String), LicenseError> {
        let a = self.authority(Some(vm), opts.prefer_installed)?;
        match self.subscription_binding(
            vm,
            crate::host_id::js_trim(permit),
            BindingMode::Activate,
            opts,
            &a,
        ) {
            Ok(BindingOut::License {
                license,
                machine_code,
            }) => Ok((license, machine_code)),
            Ok(BindingOut::Files(_)) => Err(LicenseError::invalid()),
            Err(e) if e.code == "ENOENT" => Err(LicenseError::new("license_required")),
            Err(e) => Err(LicenseError::with_status(
                if token::known_code(&e.code) {
                    &e.code
                } else {
                    "license_invalid"
                },
                e.status.unwrap_or(403),
            )),
        }
    }

    /// `prepareCragSubscriptionBinding(projectRoot, vm, { preferInstalled })` → machine code.
    pub fn prepare_subscription_binding(&self, vm: &Value, prefer: bool) -> CragResult<String> {
        let r: CragResult<String> = (|| {
            self.subscription_slot(vm)?;
            self.authority(Some(vm), prefer)?;
            let kvm = is_kvm_runtime(vm);
            let node = js::truthy(vm.get("node_id"));
            if kvm && !node {
                Self::kvm_subscription_machine_id(vm)?;
                if let Ok(st) = fsx::lstat(&self.machine_file(vm)) {
                    if !st.is_file() {
                        return Err(LicenseError::new("license_unconfigured").into());
                    }
                }
            }
            let guest = if kvm && node {
                Self::kvm_guest_id(vm)
            } else {
                s(&vm["fingerprint"], "guest_machine_id").to_string()
            };
            self.ensure_guest_machine_id_file(vm, &guest)?;
            let ctx = self.device_context(vm, true, true)?;
            let dir = ctx.dir.clone();
            self.with_storage(&dir, Some(vm), |st| {
                Self::subscription_device(st, &ctx)?;
                st.current()?;
                Ok(ctx.machine_code.clone())
            })
        })();
        r.map_err(|e| {
            if token::known_code(&e.code) {
                e
            } else {
                LicenseError::invalid().into()
            }
        })
    }

    /// `ensureGuestMachineIdFile(projectRoot, vm)`.
    fn ensure_guest_machine_id_file(&self, vm: &Value, guest: &str) -> CragResult<()> {
        let id = crate::host_id::js_trim(guest);
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) || s(vm, "id").is_empty() {
            return Ok(());
        }
        let dest = self.machine_file(vm);
        if let Ok(t) = std::fs::read_to_string(&dest) {
            if fsx::stat(&dest).map(|m| m.is_file()).unwrap_or(false)
                && crate::host_id::js_trim(&t).to_lowercase() == id.to_lowercase()
            {
                return Ok(());
            }
        }
        std::fs::create_dir_all(dest.parent().unwrap_or(Path::new("/")))?;
        if let Ok(st) = fsx::lstat(&dest) {
            if st.is_dir() {
                let _ = std::fs::remove_dir_all(&dest);
            } else {
                let _ = std::fs::remove_file(&dest);
            }
        }
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o644)
            .open(&dest)?;
        use std::io::Write;
        f.write_all(format!("{}\n", id.to_lowercase()).as_bytes())?;
        Ok(())
    }

    /// `activateCragLicense(projectRoot, vm, code)` (CRAGL1 device code or CRAGU1 grant).
    pub fn activate_license(
        &self,
        vm: &Value,
        code: &str,
    ) -> Result<(LicenseView, Option<String>, Option<String>), LicenseError> {
        let r: CragResult<(LicenseView, Option<String>, Option<String>)> = (|| {
            let trimmed = crate::host_id::js_trim(code).to_string();
            let now = self.env.now_s();
            if trimmed.starts_with("CRAGU1.") {
                let d = self.trust.download_authority()?;
                let lic = token::verify_universal(&trimmed, &d.public_key, &d.key_id, now)?;
                if lic.get("valid") != Some(&Value::Bool(true)) {
                    return Err(LicenseError::new(s(&lic, "code")).into());
                }
                let a = self.authority(Some(vm), true)?;
                let t = token::verify_universal(&trimmed, &a.public_key, &a.key_id, now)?;
                if t.get("valid") != Some(&Value::Bool(true)) {
                    return Err(LicenseError::new(s(&t, "code")).into());
                }
                let dir = self.universal_directory();
                let pseudo = json!({ "id": "crag-universal" });
                self.check_directory(&dir, true, &pseudo)?;
                self.write_private(
                    &dir,
                    "registration.code",
                    &format!("{trimmed}\n"),
                    &pseudo,
                    true,
                )?;
                self.project_local_grant_all(&trimmed, vm);
                return Ok((LicenseView(lic), Some(String::new()), None));
            }
            let ctx = self.device_context(vm, true, false)?;
            let a = self.authority(Some(vm), true)?;
            let lic =
                token::verify_registration(&trimmed, &ctx.device, &a.public_key, &a.key_id, now)?;
            if lic.get("valid") != Some(&Value::Bool(true)) {
                return Err(LicenseError::new(s(&lic, "code")).into());
            }
            self.write_private(
                &ctx.dir,
                "registration.code",
                &format!("{trimmed}\n"),
                vm,
                true,
            )?;
            Ok((LicenseView(lic), Some(ctx.machine_code), Some(a.key_id)))
        })();
        r.map_err(|e| {
            LicenseError::with_status(
                if token::known_code(&e.code) {
                    &e.code
                } else {
                    "license_invalid"
                },
                e.status.unwrap_or(403),
            )
        })
    }

    /// `projectLocalGrant(projectRoot, vm, code)`: copy the installation grant without replacing
    /// a device-bound L1 or host-bound S1.
    pub fn project_local_grant(&self, vm: &Value, code: &str) -> CragResult<bool> {
        if s(vm, "id").is_empty() || js::truthy(vm.get("node_id")) {
            return Ok(false);
        }
        let dir = self.license_directory(vm)?;
        let existing = match self.stored_registration(&dir) {
            Ok(e) => e,
            Err(e) if e.code == "ENOENT" => String::new(),
            Err(e) => return Err(e),
        };
        if existing.starts_with("CRAGL1.") || selects_subscription(&existing) || existing == code {
            return Ok(false);
        }
        self.check_directory(&dir, true, vm)?;
        self.write_private(&dir, "registration.code", &format!("{code}\n"), vm, true)?;
        Ok(true)
    }

    fn project_local_grant_all(&self, code: &str, required: &Value) {
        let _ = self.project_local_grant(required, code);
        for vm in (self.cfg.list_vms)() {
            if s(&vm, "id") == s(required, "id") {
                continue;
            }
            let _ = self.project_local_grant(&vm, code);
        }
    }

    /// `checkCragLicense(projectRoot, vm, routing)` given the resolved data plane.
    pub fn check_license(&self, vm: &Value, dataplane: &str, prefer: bool) -> Value {
        if dataplane != "crag" {
            return json!({ "ok": true });
        }
        let (lic, _, _) = self.get_crag_license(vm, false, prefer);
        if lic.valid() {
            json!({ "ok": true, "license": lic.0 })
        } else {
            json!({ "ok": false, "code": lic.code(), "error": lic.message(), "license": lic.0 })
        }
    }

/// Detect VM machine codes (`CRAGM1.*`), raw `machine_id_hash` / `device_public_key` fields,
/// or base64/base64url/hex-encoded copies of them before any external HTTP request leaves the host.
pub fn payload_contains_machine_code(value: &Value) -> bool {
    fn string_has_machine_code(raw: &str) -> bool {
        let lower = raw.to_ascii_lowercase();
        if lower.contains("cragm1.")
            || lower.contains("machine_id_hash")
            || lower.contains("device_public_key")
        {
            return true;
        }
        let trimmed = raw.trim();
        if trimmed.len() >= 24 && trimmed.len() <= 8192 {
            if let Ok(bytes) = base64::Engine::decode(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                trimmed.trim_end_matches('='),
            )
            .or_else(|_| {
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, trimmed)
            }) {
                if let Ok(decoded) = std::str::from_utf8(&bytes) {
                    let dl = decoded.to_ascii_lowercase();
                    if dl.contains("cragm1.")
                        || dl.contains("machine_id_hash")
                        || dl.contains("device_public_key")
                    {
                        return true;
                    }
                }
            }
            if trimmed.len() % 2 == 0 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                if let Ok(bytes) = hex::decode(trimmed) {
                    if let Ok(decoded) = std::str::from_utf8(&bytes) {
                        let dl = decoded.to_ascii_lowercase();
                        if dl.contains("cragm1.")
                            || dl.contains("machine_id_hash")
                            || dl.contains("device_public_key")
                        {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    match value {
        Value::String(s) => string_has_machine_code(s),
        Value::Array(items) => items.iter().any(Self::payload_contains_machine_code),
        Value::Object(map) => map.iter().any(|(k, v)| {
            let kl = k.to_ascii_lowercase();
            matches!(
                kl.as_str(),
                "machine_code"
                    | "machinecode"
                    | "machine_id_hash"
                    | "machineidhash"
                    | "device_public_key"
                    | "devicepublickey"
            ) || Self::payload_contains_machine_code(v)
        }),
        _ => false,
    }
}

    /// `requestVoucher(action, body)` against the device-activation endpoint.
    async fn request_voucher(&self, action: &str, body: Value) -> Result<Value, LicenseError> {
        if action == "redeem" || Self::payload_contains_machine_code(&body) {
            return Err(LicenseError::with_status(
                "machine_code_upload_disabled",
                403,
            ));
        }
        let req = FetchRequest {
            method: "POST".into(),
            url: format!("{}/{action}", self.cfg.device_activation_url),
            headers: vec![
                ("content-type".into(), "application/json".into()),
                ("accept".into(), "application/json".into()),
            ],
            body: Some(js::stringify(&body).into_bytes()),
            cache_no_store: false,
            timeout: std::time::Duration::from_millis(8000),
            max_body: 32768 + 1,
        };
        let service = || LicenseError::with_status("license_redeem_service", 503);
        let resp = self.fetch.fetch(req).await.map_err(|_| service())?;
        if matches!(resp.status, 101 | 204 | 205 | 304)
            || !js::is_json_content_type(&resp.header("content-type").unwrap_or_default())
            || resp.body.len() > 32768
        {
            return Err(service());
        }
        let reply = js::parse(&String::from_utf8_lossy(&resp.body)).ok_or_else(service)?;
        if resp.ok() && reply.get("ok") == Some(&Value::Bool(true)) {
            let data = reply.get("data").cloned().unwrap_or(Value::Null);
            if action == "resolve" && matches!(s(&data, "kind"), "device" | "host") {
                return Ok(Value::String(s(&data, "kind").into()));
            }
            if action == "redeem"
                && data.get("registration_code").is_some_and(Value::is_string)
                && data.get("replayed").is_some_and(Value::is_boolean)
            {
                return Ok(
                    json!({ "registration": data["registration_code"], "replayed": data["replayed"] }),
                );
            }
        }
        let code = reply
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("");
        Err(match (resp.status, code) {
            (404, "redeem_unavailable") => LicenseError::new("license_redeem_unavailable"),
            (409, "redeem_conflict") => LicenseError::with_status("license_redeem_conflict", 409),
            (409, "payload_key_conflict") => LicenseError::with_status("payload_key_conflict", 409),
            (409, "issuer_mismatch") => LicenseError::with_status("issuer_mismatch", 409),
            (400, "payload_key_unknown") => LicenseError::with_status("payload_key_unknown", 400),
            (429, _) => LicenseError::with_status("license_redeem_service", 429),
            _ => service(),
        })
    }

    fn voucher_shape(voucher: &str) -> bool {
        voucher.len() == 50
            && voucher.strip_prefix("CRAGR1.").is_some_and(|b| {
                b.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
            })
    }

    /// `resolveCragVoucherKind(projectRoot, vm, voucher)` → `device` | `host`.
    pub async fn resolve_voucher_kind(
        &self,
        vm: &Value,
        voucher: &str,
    ) -> Result<String, LicenseError> {
        if !Self::voucher_shape(voucher) {
            return fail("license_redeem_unavailable");
        }
        token::decode_license_bytes(&voucher[7..], Some(32))?;
        let issuer = self.authority(Some(vm), true)?.issuer_id;
        let v = self
            .request_voucher(
                "resolve",
                json!({ "redemption_code": voucher, "issuer_public_key_id": issuer }),
            )
            .await?;
        Ok(v.as_str().unwrap_or("").to_string())
    }

    /// `redeemCragDeviceVoucher(projectRoot, vm, voucher, { getTarget })`.
    pub async fn redeem_device_voucher(
        &self,
        vm: &Value,
        voucher: &str,
        get_target: impl Fn() -> Option<Value>,
    ) -> Result<(LicenseView, Option<String>, Option<String>), LicenseError> {
        if !Self::voucher_shape(voucher) {
            return fail("license_invalid");
        }
        if !self.env.linux || js::truthy(vm.get("node_id")) || is_kvm_runtime(vm) {
            return fail("license_unconfigured");
        }
        token::decode_license_bytes(&voucher[7..], Some(32))?;
        let slot = fsx::resolve(&self.root().join("vms").join(s(vm, "id")));
        {
            let mut g = self.redeeming.lock().unwrap_or_else(|e| e.into_inner());
            if !g.insert(slot.clone()) {
                return Err(LicenseError::with_status("license_redeem_service", 409));
            }
        }
        let out = self
            .redeem_device_voucher_inner(vm, voucher, get_target)
            .await;
        self.redeeming
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&slot);
        out
    }

    async fn redeem_device_voucher_inner(
        &self,
        vm: &Value,
        voucher: &str,
        get_target: impl Fn() -> Option<Value>,
    ) -> Result<(LicenseView, Option<String>, Option<String>), LicenseError> {
        // Hard privacy boundary: voucher redemption requires uploading the VM's `CRAGM1`
        // machine code to an external endpoint. Fail closed BEFORE creating device keys,
        // touching files, or sending any network request. Local registration verification
        // (`get_license` / `verify_registration`) remains fully intact.
        let _ = (vm, voucher, get_target);
        Err(LicenseError::with_status(
            "machine_code_upload_disabled",
            403,
        ))
    }

    #[allow(dead_code)]
    async fn _legacy_redeem_device_voucher_disabled(
        &self,
        vm: &Value,
        voucher: &str,
        get_target: impl Fn() -> Option<Value>,
    ) -> Result<(LicenseView, Option<String>, Option<String>), LicenseError> {
        let lerr = |e: CragError| {
            LicenseError::with_status(
                if token::known_code(&e.code) {
                    &e.code
                } else {
                    "license_invalid"
                },
                e.status.unwrap_or(403),
            )
        };
        let initial = self.authority(Some(vm), true)?;
        let context = self.device_context(vm, true, false).map_err(lerr)?;
        let original = self.stored_registration(&context.dir).map_err(lerr)?;
        if selects_subscription(&original) {
            return Err(LicenseError::with_status(
                "license_redeem_subscription",
                409,
            ));
        }
        let r = self
            .request_voucher(
                "redeem",
                json!({ "redemption_code": voucher, "machine_code": context.machine_code, "payload_key_id": initial.key_id, "issuer_public_key_id": initial.issuer_id }),
            )
            .await?;
        let registration = s(&r, "registration").to_string();
        let replayed = r.get("replayed") == Some(&Value::Bool(true));
        let changed = || LicenseError::with_status("license_redeem_target_changed", 409);
        let current_vm = get_target().ok_or_else(changed)?;
        if s(&current_vm, "id") != s(vm, "id")
            || js::truthy(current_vm.get("node_id"))
            || is_kvm_runtime(&current_vm)
            || current_vm.get("owner_user_id") != vm.get("owner_user_id")
        {
            return Err(changed());
        }
        let current = self
            .device_context(&current_vm, false, false)
            .map_err(lerr)?;
        let authority = self.authority(Some(&current_vm), true)?;
        let saved = self.stored_registration(&current.dir).map_err(lerr)?;
        if current.dir != context.dir
            || current.machine_code != context.machine_code
            || authority.key_id != initial.key_id
            || authority.issuer_id != initial.issuer_id
            || (saved != original && saved != registration)
        {
            return Err(changed());
        }
        let now = self.env.now_s();
        let lic = token::verify_registration(
            &registration,
            &current.device,
            &authority.public_key,
            &authority.key_id,
            now,
        )?;
        if lic.get("valid") != Some(&Value::Bool(true)) {
            return Err(LicenseError::new(s(&lic, "code")));
        }
        if saved != registration {
            if replayed && saved.starts_with("CRAGL1.") {
                if let Ok(existing) = token::verify_registration(
                    &saved,
                    &current.device,
                    &authority.public_key,
                    &authority.key_id,
                    now,
                ) {
                    if existing.get("valid") == Some(&Value::Bool(true))
                        && existing.get("issued_at").and_then(Value::as_f64)
                            >= lic.get("issued_at").and_then(Value::as_f64)
                    {
                        return Err(changed());
                    }
                }
            }
            self.write_private(
                &current.dir,
                "registration.code",
                &format!("{registration}\n"),
                &current_vm,
                true,
            )
            .map_err(|_| LicenseError::with_status("license_redeem_service", 503))?;
        }
        Ok((
            LicenseView(lic),
            Some(current.machine_code),
            Some(authority.key_id),
        ))
    }
}

fn public_int(n: u64) -> Value {
    if n > js::MAX_SAFE as u64 {
        Value::String(n.to_string())
    } else {
        Value::from(n)
    }
}

/// `selectsSubscription(code)`.
pub fn selects_subscription(code: &str) -> bool {
    code == "CRAGS1" || code.starts_with("CRAGS1.")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BindingMode {
    Read,
    Activate,
    Export,
}

enum BindingOut {
    License {
        license: LicenseView,
        machine_code: String,
    },
    Files(Value),
}

/// `subscriptionDirectory(dir)`: open each component without following links; refuse 9p / WSL.
fn open_pinned(absolute: &Path, env: &HostEnv) -> CragResult<OwnedFd> {
    let fd = fsx::walk_dirs(absolute, |_| Ok(()))?;
    if matches!((env.fs_magic)(absolute), Some(NINE_P | WSL)) {
        return Err(LicenseError::new("license_unconfigured").into());
    }
    Ok(fd)
}

fn stamp(m: &Meta) -> String {
    format!(
        "{}:{}:{}:{}:{}:{}:{}:{}",
        m.dev, m.ino, m.size, m.mode, m.uid, m.nlink, m.mtime_ns, m.ctime_ns
    )
}

/// A pinned private directory (`subscriptionStorage`).
pub struct Storage {
    pub dir: PathBuf,
    fd: OwnedFd,
    dir_meta: Meta,
    owner: Option<u32>,
    stamps: Vec<(String, String)>,
    env: HostEnv,
}

impl Storage {
    /// `read(name, limit)`.
    pub fn read(&mut self, name: &str, limit: u64) -> CragResult<Vec<u8>> {
        let fd = fsx::openat(
            &self.fd,
            name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )?;
        let mut f = std::fs::File::from(fd);
        let st = fsx::fstat(&f)?;
        let mode_bad = match self.owner {
            Some(o) => st.mode & 0o7777 != 0o600 || st.uid != o,
            None => st.mode & 0o022 != 0,
        };
        if !st.is_file() || st.nlink != 1 || st.size > limit || mode_bad {
            return Err(LicenseError::invalid().into());
        }
        let bytes = fsx::read_at_start(&mut f, limit as usize + 1)?;
        let st_now = fsx::fstat(&f)?;
        if bytes.len() as u64 > limit || stamp(&st_now) != stamp(&st) {
            return Err(LicenseError::invalid().into());
        }
        self.stamps.push((name.to_string(), stamp(&st)));
        Ok(bytes)
    }

    fn ready(&self) -> CragResult<()> {
        if self.owner.is_some() {
            return Ok(());
        }
        if let Ok(p) = fsx::lstat(&self.dir.join("sync-pending")) {
            if p.is_symlink() || !p.is_file() || p.mode & 0o022 != 0 {
                return Err(LicenseError::invalid().into());
            }
        }
        Ok(())
    }

    /// `current()`: the directory and every file read are still the same objects.
    pub fn current(&self) -> CragResult<()> {
        self.ready()?;
        let again = open_pinned(&self.dir, &self.env)?;
        let m = fsx::fstat_fd(&again)?;
        if m.dev != self.dir_meta.dev
            || m.ino != self.dir_meta.ino
            || m.mode != self.dir_meta.mode
            || m.uid != self.dir_meta.uid
        {
            return Err(LicenseError::invalid().into());
        }
        for (name, st) in &self.stamps {
            if stamp(&fsx::lstat(&self.dir.join(name))?) != *st {
                return Err(LicenseError::invalid().into());
            }
        }
        Ok(())
    }

    pub fn sync(&self) -> CragResult<()> {
        let dup = self.fd.try_clone()?;
        std::fs::File::from(dup).sync_all()?;
        Ok(())
    }
}

impl LicenseBackend for FsLicense {
    fn verify_host_entitlement(
        &self,
        code: &str,
        host_id: &str,
        allow_expired: bool,
        vm: Option<&Value>,
    ) -> Result<token::HostClaims, LicenseError> {
        let a = self.authority(vm, true)?;
        token::verify_host_entitlement(
            code,
            host_id,
            &a.public_key,
            allow_expired,
            self.env.now_s(),
        )
    }

    fn target_ids(
        &self,
        vm: Option<&Value>,
        prefer_installed: bool,
    ) -> Result<TargetIds, LicenseError> {
        let a = self.authority(vm, prefer_installed)?;
        Ok(TargetIds {
            payload_key_id: a.key_id,
            issuer_id: a.issuer_id,
        })
    }

    fn get_license(&self, vm: &Value, prefer_installed: bool) -> LicenseView {
        self.get_crag_license(vm, false, prefer_installed).0
    }

    fn prepare_binding(&self, vm: &Value, prefer_installed: bool) -> Result<String, LicenseError> {
        self.prepare_subscription_binding(vm, prefer_installed)
            .map_err(|e| LicenseError::with_status(&e.code, e.status.unwrap_or(403)))
    }

    fn activate_binding(
        &self,
        vm: &Value,
        permit: &str,
        opts: &ActivateOpts,
    ) -> Result<LicenseView, LicenseError> {
        self.activate_subscription_binding(vm, permit, opts)
            .map(|(l, _)| l)
    }

    fn release_candidate(
        &self,
        vm: &Value,
        host_id: Option<&str>,
        prefer_installed: bool,
    ) -> Result<Option<String>, LicenseError> {
        if !self.env.linux || !license_vm_id(s(vm, "id")) {
            return Ok(None);
        }
        let dir = self.license_directory(vm)?;
        let registration = self
            .stored_registration(&dir)
            .map_err(|e| LicenseError::with_status(&e.code, e.status.unwrap_or(403)))?;
        if !selects_subscription(&registration) {
            return Ok(None);
        }
        self.subscription_slot(vm)?;
        let a = self.authority(Some(vm), prefer_installed)?;
        let p = token::parse_slot_permit(&registration, &a.public_key)?;
        if Some(p.host_id.as_str()) != host_id || p.vm_id != s(vm, "id") {
            return Err(LicenseError::new("license_binding_mismatch"));
        }
        Ok(Some(sha_hex(registration.as_bytes())))
    }

    fn remove_reclaimed_permit(&self, vm: &Value, digest: &str) -> CragResult<bool> {
        let dir = self.license_directory(vm)?;
        let r = self.with_storage(&dir, Some(vm), |st| {
            let b = st.read("registration.code", 65536)?;
            let reg = crate::host_id::js_trim(
                std::str::from_utf8(&b).map_err(|_| LicenseError::invalid())?,
            )
            .to_string();
            if !selects_subscription(&reg) || sha_hex(reg.as_bytes()) != digest {
                return Ok(false);
            }
            st.current()?;
            std::fs::remove_file(st.dir.join("registration.code"))?;
            st.sync()?;
            Ok(true)
        });
        match r {
            Err(e) if e.code == "ENOENT" => Ok(false),
            other => other,
        }
    }

    fn host_package_digest(&self) -> CragResult<String> {
        let unready = || CragError::new("crag_subscription_host_package_unready", 409);
        let read = || -> CragResult<String> {
            let manifest = self.trust.package_manifest().ok_or_else(unready)?;
            let mut f = fsx::open_read_nofollow(&manifest).map_err(|_| unready())?;
            let st = fsx::fstat(&f).map_err(|_| unready())?;
            if !st.is_file() || st.size < 1 || st.size > 1024 * 1024 {
                return Err(unready());
            }
            let b = fsx::read_at_start(&mut f, st.size as usize).map_err(|_| unready())?;
            if b.len() as u64 != st.size {
                return Err(unready());
            }
            Ok(hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&b)))
        };
        let digest = read()?;
        self.authority(None, true).map_err(|_| unready())?;
        if read()? != digest {
            return Err(unready());
        }
        Ok(digest)
    }

    fn standard_enrollment(&self, ids: &TargetIds, strict: bool) -> CragResult<Map<String, Value>> {
        let unready = || CragError::new("crag_subscription_host_package_unready", 409);
        let path = self.root().join("deploy").join("payload.json");
        let standard = match std::fs::read_to_string(&path) {
            Ok(t) => js::parse(&t)
                .ok_or_else(unready)?
                .get("crag_authorization")
                .cloned(),
            Err(e) if fsx::is_enoent(&e) => None,
            Err(_) => return Err(unready()),
        };
        let Some(std_v) = standard.filter(|v| js::truthy(Some(v))) else {
            return Ok(Map::new());
        };
        if s(&std_v, "issuer_public_key_id") != ids.issuer_id
            || s(&std_v, "payload_key_id") != ids.payload_key_id
        {
            if strict {
                return Err(unready());
            }
            return Ok(Map::new());
        }
        let mut m = Map::new();
        m.insert(
            "issuer_public_key_id".into(),
            Value::String(ids.issuer_id.clone()),
        );
        m.insert(
            "payload_key_id".into(),
            Value::String(ids.payload_key_id.clone()),
        );
        Ok(m)
    }
}

/// A fixed package authority (tests, and hosts whose package trust is resolved elsewhere).
pub struct FixedTrust {
    pub authority: PackageAuthority,
    pub manifest: Option<PathBuf>,
}

impl PackageTrust for FixedTrust {
    fn slot_authority(
        &self,
        _vm: Option<&Value>,
        _prefer: bool,
    ) -> Result<PackageAuthority, LicenseError> {
        Ok(self.authority.clone())
    }
    fn package_manifest(&self) -> Option<PathBuf> {
        self.manifest.clone()
    }
}

#[allow(dead_code)]
fn _vm_ok(id: &str) -> bool {
    is_valid_vm_id(id)
}

#[cfg(test)]
mod machine_code_egress_tests {
    use super::*;
    use crate::fetch::{FetchError, FetchResponse};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingFetch(Arc<AtomicUsize>);

    impl Fetch for CountingFetch {
        fn fetch(
            &self,
            _req: FetchRequest,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<FetchResponse, FetchError>> + Send + '_>,
        > {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(FetchError::Connect("unexpected outbound request".into())) })
        }
    }

    #[test]
    fn detects_raw_cragm1_base64_and_hex_machine_code_equivalents() {
        let b64_payload = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            br#"{"version":1,"product":"crag-v2","vm_id":"vm-1","machine_id_hash":"aa","device_public_key":"bb"}"#,
        );
        let hex_payload = hex::encode(b"CRAGM1.payload");
        assert!(FsLicense::payload_contains_machine_code(&json!({
            "machine_code": "anything"
        })));
        assert!(FsLicense::payload_contains_machine_code(&json!({
            "nested": { "blob": format!("CRAGM1.{b64_payload}") }
        })));
        assert!(FsLicense::payload_contains_machine_code(&json!({
            "opaque": b64_payload
        })));
        assert!(FsLicense::payload_contains_machine_code(&json!({
            "hex_copy": hex_payload
        })));
        assert!(!FsLicense::payload_contains_machine_code(&json!({
            "host_id": "host-1",
            "redemption_code": "CRAGR1.test"
        })));
    }

    #[tokio::test]
    async fn request_voucher_and_redeem_block_machine_code_with_zero_outbound_requests() {
        let hits = Arc::new(AtomicUsize::new(0));
        let dir = std::env::temp_dir().join(format!("vm2-crag-block-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let trust = Arc::new(FixedTrust {
            authority: PackageAuthority {
                public_key: ed25519_dalek::SigningKey::from_bytes(&[1u8; 32]).verifying_key(),
                key_id: "0".repeat(64),
                issuer_id: "1".repeat(64),
            },
            manifest: None,
        });
        let lic = FsLicense::new(
            FsLicenseConfig {
                project_root: dir.clone(),
                run_root: None,
                kin_data_dir: None,
                owner: Arc::new(default_slot_owner),
                list_vms: Arc::new(Vec::new),
                device_activation_url: DEVICE_ACTIVATION_URL.to_owned(),
            },
            HostEnv::system(),
            trust,
            Arc::new(CountingFetch(Arc::clone(&hits))),
        );
        let err = lic
            .request_voucher(
                "redeem",
                json!({ "redemption_code": "CRAGR1.abc", "machine_code": "CRAGM1.xyz" }),
            )
            .await
            .expect_err("redeem with machine_code must fail");
        assert_eq!(err.code, "machine_code_upload_disabled");
        assert_eq!(err.status, 403);

        // Even non-redeem action with disguised base64 copy is blocked before network send
        let disguised = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            br#"{"machine_id_hash":"0000"}"#,
        );
        let err2 = lic
            .request_voucher("resolve", json!({ "blob": disguised }))
            .await
            .expect_err("disguised machine_id_hash must fail");
        assert_eq!(err2.code, "machine_code_upload_disabled");
        assert_eq!(hits.load(Ordering::SeqCst), 0, "zero external HTTP calls allowed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
