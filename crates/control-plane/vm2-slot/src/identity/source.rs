//! The production identity of the slot lifecycle: [`SlotIdentity`] implements
//! `lifecycle::remove::IdentitySource` (traits reset), and overlays the
//! identity half of the create route's `CreateEnv` ([`IdentityCreateEnv`])
//! and of the package import's `PackageIdentity` ([`IdentityPackage`]); the
//! host checks / registry / seeding parts of those two ports stay with the
//! wrapped implementation (vm2d glue, S6c).
//!
//! The installation pepper comes from a [`PepperSource`]
//! (`resolveMachineProfilePepper`: `KIN_MACHINE_PROFILE_PEPPER`, else the PG
//! `settings.slot_machine_profile_pepper` row created once with 32 random
//! bytes — the store layer owns that row).

use std::sync::Arc;

use crate::env::SlotEnv;
use crate::jscompat_local::json::{JsObject, JsValue};
use crate::lifecycle::create::CreateEnv;
use crate::lifecycle::remove::IdentitySource;
use crate::lifecycle::{BoxFut, StepError};
use crate::machine_spec::{MachineRandom, normalize_vm_config, resolve_machine_spec};
use crate::package_import::{PackageIdentity, PkgError};
use crate::util::{Clock, iso_from_ms};

use super::computer::{
    Computer, ComputerEnv, ComputerError, ComputerTool, SlotComputerOpts,
    assign_computer_fingerprint, ensure_slot_computer,
};
use super::profile::{
    ensure_vm_slot_machine_profile, project_profile_to_vm_fingerprint, restore_slot_machine_profile,
};
use super::workstation::{TakenKeys, taken_fingerprint_keys};

/// `resolveMachineProfilePepper()` as resolved by the store layer.
pub trait PepperSource: Send + Sync {
    fn pepper(&self) -> String;
}

/// A pepper known up front (env `KIN_MACHINE_PROFILE_PEPPER`, tests).
pub struct FixedPepper(pub String);

impl PepperSource for FixedPepper {
    fn pepper(&self) -> String {
        self.0.clone()
    }
}

/// `KIN_MACHINE_PROFILE_PEPPER` when set, else `fallback` (the settings row).
pub struct EnvPepper {
    pub env: SlotEnv,
    pub fallback: Arc<dyn PepperSource>,
}

impl PepperSource for EnvPepper {
    fn pepper(&self) -> String {
        let e = self.env.trimmed("KIN_MACHINE_PROFILE_PEPPER");
        if e.is_empty() {
            self.fallback.pepper()
        } else {
            e
        }
    }
}

/// Slot identity on one project root.
pub struct SlotIdentity {
    pub project_root: String,
    pub tool: Arc<dyn ComputerTool>,
    pub random: Arc<dyn MachineRandom>,
    pub env: SlotEnv,
    pub pepper: Arc<dyn PepperSource>,
    pub clock: Arc<dyn Clock>,
    /// `/proc/cpuinfo` (KVM `--cpu-vendor` detection).
    pub cpuinfo_path: String,
}

fn step_error(e: ComputerError, fallback_code: &str, status: u16) -> StepError {
    StepError::new(
        status,
        e.code.as_deref().unwrap_or(fallback_code),
        &e.message,
    )
}

impl SlotIdentity {
    pub fn new(
        project_root: impl Into<String>,
        tool: Arc<dyn ComputerTool>,
        random: Arc<dyn MachineRandom>,
        env: SlotEnv,
        pepper: Arc<dyn PepperSource>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            project_root: project_root.into(),
            tool,
            random,
            env,
            pepper,
            clock,
            cpuinfo_path: "/proc/cpuinfo".into(),
        }
    }

    fn computer_env(&self) -> ComputerEnv<'_> {
        ComputerEnv {
            tool: self.tool.as_ref(),
            random: self.random.as_ref(),
            env: &self.env,
            cpuinfo_path: &self.cpuinfo_path,
        }
    }

    fn now_iso(&self) -> String {
        iso_from_ms(self.clock.now_ms())
    }

    /// `listVms(projectRoot)` as JS values.
    pub fn live_records(&self) -> Vec<JsValue> {
        let dir = crate::jscompat_local::path::join(&[&self.project_root, "vms"]);
        crate::vm_file::scan_vm_records(&dir)
            .0
            .into_iter()
            .map(|(_, o)| JsValue::Object(o))
            .collect()
    }

    /// `assignComputerFingerprint(projectRoot, vm, { taken })`.
    pub fn assign(&self, vm: &JsValue, taken: &TakenKeys) -> Result<JsObject, ComputerError> {
        self.assign_with(vm, taken, false)
    }

    /// [`Self::assign`] for a new slot (`fresh`): a directory left under its id by an older
    /// failed create is rebuilt, never reused.
    pub fn assign_with(
        &self,
        vm: &JsValue,
        taken: &TakenKeys,
        fresh: bool,
    ) -> Result<JsObject, ComputerError> {
        assign_computer_fingerprint(
            &self.project_root,
            vm,
            taken,
            &self.now_iso(),
            None,
            fresh,
            &self.computer_env(),
        )
        .map(|(pack, _, _)| pack)
    }

    /// `ensureSlotComputer(projectRoot, vm)` for the start path (the MAC and
    /// hostname of `SlotFacts`); creates the computer once when missing.
    pub fn ensure_computer(&self, vm: &JsValue) -> Result<Computer, ComputerError> {
        ensure_slot_computer(
            &self.project_root,
            vm,
            &SlotComputerOpts::default(),
            &self.computer_env(),
        )
        .map(|(c, _)| c)
    }

    /// The start path's identity step (vm-runtime.mjs:2177-2203):
    /// `ensureSlotComputer` + `rememberComputer` (record and `vms/<id>.json`) +
    /// `syncSlotIdentityTimezoneAndPreset` (best effort, as Node's `try {} catch {}`),
    /// then `ensureGuestMachineIdFile`. Returns the computer (MAC / hostname for
    /// `SlotFacts`) and the machine-id file path. The Docker custom-user
    /// `runtime-etc/{passwd,group}` is written while building the container args
    /// (`projection::ensure_docker_slot_passwd_files`, needs the runtime uid:gid).
    pub fn prepare_start(
        &self,
        vm: &mut JsObject,
    ) -> Result<(Computer, Option<String>), ComputerError> {
        let computer = self.ensure_computer(&JsValue::Object(vm.clone()))?;
        super::computer::scrub_retired_persona_files(std::path::Path::new(&computer.dir));
        super::computer::remember_computer_in_project(
            &self.project_root,
            vm,
            &computer,
            &self.env,
            &self.now_iso(),
        )
        .map_err(|e| ComputerError {
            code: None,
            message: e.to_string(),
        })?;
        let _ = super::projection::sync_slot_identity_timezone_and_preset(
            &self.project_root,
            &JsValue::Object(vm.clone()),
            &super::projection::PresetOpts::default(),
        );
        let mid = super::workstation::ensure_guest_machine_id_file(
            &self.project_root,
            &JsValue::Object(vm.clone()),
        )
        .map_err(|e| ComputerError {
            code: None,
            message: e.to_string(),
        })?;
        Ok((computer, mid))
    }

    /// `restoreSlotMachineProfile(imported, hints, { fallbackSeed })`.
    pub fn restore_profile(
        &self,
        imported: &JsValue,
        hints: &JsValue,
        fallback_seed: &str,
    ) -> Option<JsObject> {
        let opts = JsObject::new().with("fallbackSeed", fallback_seed);
        restore_slot_machine_profile(
            imported,
            hints,
            &JsValue::Object(opts),
            &self.pepper.pepper(),
        )
    }

    /// `ensureVmSlotMachineProfile(vm, hints, opts)`.
    pub fn ensure_profile(
        &self,
        vm: &mut JsObject,
        hints: &JsValue,
        opts: &JsValue,
    ) -> super::profile::Ensured {
        ensure_vm_slot_machine_profile(vm, hints, opts, &self.pepper.pepper(), &self.env)
    }
}

impl IdentitySource for SlotIdentity {
    fn computer_pack(&self, prev: &JsObject) -> Result<JsObject, StepError> {
        let except = prev.get("id").and_then(JsValue::as_str);
        let live = self.live_records();
        let taken = taken_fingerprint_keys(live.iter(), except);
        self.assign(&JsValue::Object(prev.clone()), &taken)
            .map_err(|e| {
                // A refusal of the slot's source (pinned copy, kin-computer flags) is a conflict
                // with the slot's state, not a server fault.
                let status = match e.code.as_deref() {
                    Some("computer_spec_snapshot_missing")
                    | Some("kin_computer_custom_corpus_unsupported") => 409,
                    _ => 500,
                };
                step_error(e, "computer_create_failed", status)
            })
    }

    fn preflight_rebuild(&self, prev: &JsObject) -> Result<(), StepError> {
        let vm = JsValue::Object(prev.clone());
        let input = super::custom_spec::slot_computer_input(&self.project_root, &self.env, &vm)
            .map_err(|e| StepError::new(e.status, e.code, &e.message))?;
        let Some(input) = input else {
            return Ok(());
        };
        if !self.tool.exists() {
            return Err(StepError::new(
                409,
                "computer_service_missing",
                super::computer::SERVICE_MISSING_MESSAGE,
            ));
        }
        let flags = self.tool.create_flags();
        let missing: Vec<&str> = input
            .required_flags()
            .into_iter()
            .filter(|f| !flags.as_ref().is_some_and(|set| set.contains(*f)))
            .collect();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(StepError::new(
                409,
                "kin_computer_custom_corpus_unsupported",
                &super::computer::CUSTOM_CORPUS_UNSUPPORTED_MESSAGE
                    .replace("{flags}", &missing.join(" ")),
            ))
        }
    }

    fn regenerate_machine(&self, machine: Option<&JsObject>) -> JsObject {
        let m = machine.map(|o| JsValue::Object(o.clone()));
        crate::machine_spec::regenerate_machine_identity(m.as_ref(), self.random.as_ref())
    }

    fn project_profile(&self, profile: &JsObject, fingerprint: &JsObject) -> JsObject {
        project_profile_to_vm_fingerprint(
            &JsValue::Object(profile.clone()),
            Some(&JsValue::Object(fingerprint.clone())),
        )
    }

    fn rotate_machine_profile(
        &self,
        prev: &JsObject,
        reseed_nonce: &str,
        timezone: &JsValue,
        locale: Option<&JsValue>,
    ) -> JsObject {
        super::rotated_machine_profile(
            prev,
            reseed_nonce,
            timezone,
            locale,
            &self.pepper.pepper(),
            &self.env,
        )
    }

    fn nonce_hex(&self) -> String {
        hex::encode(self.random.bytes(8))
    }

    fn ensure_codex_identity(
        &self,
        id: &str,
        _vm: &JsObject,
        explicit_geo: Option<&JsValue>,
        proxy_geo: Option<&JsValue>,
        proxy_ip: Option<&str>,
    ) -> Result<Option<JsObject>, StepError> {
        let out_dir =
            crate::jscompat_local::path::join(&[&self.project_root, "data", "computers", id]);
        let proxy_geo = proxy_geo.cloned();
        let bound_ip_str = proxy_ip
            .map(|s| crate::jscompat_local::json::js_trim(s).to_string())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
        let mut opts = JsObject::new();
        opts.set("provider", "codex");
        opts.set("platform", "linux");
        opts.set("fingerprintRev", 1.0);
        if let Some(ref ip) = bound_ip_str {
            opts.set("boundIp", ip.as_str());
            opts.set("requestIp", ip.as_str());
        }
        if let Some(ref g) = proxy_geo {
            if g.truthy() {
                opts.set("proxyGeo", g.clone());
            }
        }
        if let Some(g) = explicit_geo {
            if g.truthy() {
                opts.set("explicitGeo", g.clone());
            }
        }
        let now_iso = self.now_iso();
        let args = super::native::CreateIdentityArgs::from_js(&out_dir, id, &JsValue::Object(opts));
        match super::native::create_unified_computer_identity(&args, &self.computer_env(), &now_iso)
        {
            Ok(res) => Ok(res.get("profile").and_then(JsValue::as_object).cloned()),
            Err(e) if e.code.as_deref() == Some("computer_service_missing") => {
                match super::native::init_host_codex_computer_identity(
                    &self.project_root,
                    id,
                    bound_ip_str.as_deref(),
                    proxy_geo.as_ref(),
                    explicit_geo,
                    1.0,
                    &now_iso,
                ) {
                    Ok(res) => Ok(res.get("profile").and_then(JsValue::as_object).cloned()),
                    Err(err) => {
                        let _ = std::fs::remove_dir_all(&out_dir);
                        Err(step_error(err, "computer_create_failed", 400))
                    }
                }
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&out_dir);
                Err(step_error(e, "computer_create_failed", 400))
            }
        }
    }
}

/// The create route's `CreateEnv` with the computer identity and the machine
/// draws from [`SlotIdentity`]; host checks and the slot-code registry from `host`.
pub struct IdentityCreateEnv {
    pub identity: Arc<SlotIdentity>,
    pub host: Arc<dyn CreateEnv>,
}

impl CreateEnv for IdentityCreateEnv {
    fn probe_kvm<'a>(&'a self) -> BoxFut<'a, Result<(), String>> {
        self.host.probe_kvm()
    }

    fn local_crag_supported(&self) -> bool {
        self.host.local_crag_supported()
    }

    fn preflight_kernels(&self, vm: &JsObject) -> Result<(), String> {
        self.host.preflight_kernels(vm)
    }

    fn computer_pack(
        &self,
        probe: &JsObject,
        live: &[JsObject],
    ) -> Result<JsObject, (String, String)> {
        let live: Vec<JsValue> = live.iter().map(|o| JsValue::Object(o.clone())).collect();
        let taken = taken_fingerprint_keys(live.iter(), None);
        self.identity
            .assign_with(&JsValue::Object(probe.clone()), &taken, true)
            .map_err(|e| (e.code.unwrap_or_default(), e.message))
    }

    fn slot_dir_exists(&self, id: &str) -> bool {
        crate::vm_file::is_valid_vm_id(id)
            && std::path::Path::new(&self.identity.project_root)
                .join("vms")
                .join(id)
                .exists()
    }

    fn discard_computer(&self, id: &str, slot_dir_existed: bool) {
        if !crate::vm_file::is_valid_vm_id(id) {
            return;
        }
        let slot = std::path::Path::new(&self.identity.project_root)
            .join("vms")
            .join(id);
        if slot_dir_existed {
            let _ = std::fs::remove_dir_all(super::computer::fingerprint_dir(
                &self.identity.project_root,
                id,
            ));
        } else {
            let _ = std::fs::remove_dir_all(slot);
        }
    }

    fn ensure_slot(
        &self,
        id: &str,
        display_name: Option<&str>,
        created_at: &str,
    ) -> Option<(String, f64)> {
        self.host.ensure_slot(id, display_name, created_at)
    }

    fn ensure_slot_for_provider(
        &self,
        id: &str,
        provider: &str,
        display_name: Option<&str>,
        created_at: &str,
    ) -> Option<(String, f64)> {
        self.host
            .ensure_slot_for_provider(id, provider, display_name, created_at)
    }

    fn sync_slot_display_name(&self, id: &str, provider: &str, display_name: &str) {
        self.host.sync_slot_display_name(id, provider, display_name)
    }

    fn release_slot(&self, id: &str, provider: &str) {
        self.host.release_slot(id, provider)
    }

    fn ensure_profile(&self, vm: &mut JsObject) {
        super::profile::ensure_new_slot_machine_profile(
            vm,
            &self.identity.pepper.pepper(),
            &self.identity.env,
        );
    }

    fn picked_proxy_state(&self, proxy_id: &str, owner: Option<&str>, role: &str) -> Option<bool> {
        self.host.picked_proxy_state(proxy_id, owner, role)
    }

    fn random(&self) -> &dyn MachineRandom {
        self.identity.random.as_ref()
    }

    fn computer_specs(&self) -> Option<super::custom_spec::ComputerSpecStore> {
        Some(super::custom_spec::ComputerSpecStore::new(
            super::custom_spec::computer_specs_root(
                &self.identity.project_root,
                &self.identity.env,
            ),
        ))
    }
}

/// The package import's `PackageIdentity` with the computer identity, machine
/// spec and 3-OS profile from [`SlotIdentity`]; kernel capability, `.claude.json`
/// sync, home seeding, slot codes and lifecycle events from `rest`.
pub struct IdentityPackage {
    pub identity: Arc<SlotIdentity>,
    pub rest: Arc<dyn PackageIdentity>,
}

impl PackageIdentity for IdentityPackage {
    fn computer_pack(
        &self,
        id: &str,
        kernel: &str,
        timezone: &JsValue,
        locale: &JsValue,
        runtime: &str,
        computer_os: Option<&str>,
        source: Option<&JsObject>,
    ) -> Result<JsObject, PkgError> {
        let mut probe = JsObject::new();
        probe.set("id", id);
        probe.set("kernel", kernel);
        probe.set("timezone", timezone.clone());
        probe.set("locale", locale.clone());
        probe.set("runtime", JsObject::new().with("type", runtime));
        if let Some(os) = computer_os {
            probe.set("computer_os", os);
            probe.set("target_computer_os", os);
        }
        // A package's custom spec / database copy, already pinned for this slot.
        if let Some(src) = source {
            probe.assign(src);
        }
        let live = self.identity.live_records();
        let taken = taken_fingerprint_keys(live.iter(), None);
        // A new slot of the import: an orphan directory under its id is rebuilt, never reused.
        self.identity
            .assign_with(&JsValue::Object(probe), &taken, true)
            .map_err(|e| PkgError {
                status: match e.code.as_deref() {
                    Some("computer_spec_snapshot_missing")
                    | Some("kin_computer_custom_corpus_unsupported") => 409,
                    _ => 500,
                },
                code: e.code.unwrap_or_else(|| "computer_create_failed".into()),
                message: e.message,
            })
    }

    fn computer_specs(&self) -> Option<super::custom_spec::ComputerSpecStore> {
        Some(super::custom_spec::ComputerSpecStore::new(
            super::custom_spec::computer_specs_root(
                &self.identity.project_root,
                &self.identity.env,
            ),
        ))
    }

    fn machine_spec(&self, runtime: &str) -> JsObject {
        // vm-package.mjs: `resolveMachineSpec({ config: normalizeVmConfig(), runtime })` (defaults).
        let cfg = normalize_vm_config(None);
        resolve_machine_spec(&cfg, None, runtime, self.identity.random.as_ref()).unwrap_or_default()
    }

    fn restore_machine_profile(
        &self,
        imported: &JsObject,
        account_uuid: Option<&str>,
        email: Option<&str>,
        timezone_hint: Option<&str>,
        fallback_seed: &str,
    ) -> Option<JsObject> {
        let mut hints = JsObject::new();
        hints.set(
            "accountUuid",
            account_uuid.map(JsValue::from).unwrap_or(JsValue::Null),
        );
        hints.set("email", email.map(JsValue::from).unwrap_or(JsValue::Null));
        if let Some(tz) = timezone_hint {
            hints.set("timezoneHint", tz);
        }
        self.identity.restore_profile(
            &JsValue::Object(imported.clone()),
            &JsValue::Object(hints),
            fallback_seed,
        )
    }

    fn project_profile(&self, profile: &JsObject, fingerprint: &JsObject) -> JsObject {
        IdentitySource::project_profile(self.identity.as_ref(), profile, fingerprint)
    }

    fn ensure_profile(&self, vm: &mut JsObject, account_uuid: Option<&str>, email: Option<&str>) {
        // vm-package.mjs:1974: timezoneHint = proxy geo timezone || vm.timezone || undefined.
        let mut hints = JsObject::new();
        hints.set(
            "accountUuid",
            account_uuid.map(JsValue::from).unwrap_or(JsValue::Null),
        );
        hints.set("email", email.map(JsValue::from).unwrap_or(JsValue::Null));
        let tz = vm
            .get("proxy")
            .and_then(|p| p.get("geo"))
            .and_then(|g| g.get("timezone"))
            .filter(|v| v.truthy())
            .or_else(|| vm.get("timezone").filter(|v| v.truthy()))
            .cloned();
        if let Some(tz) = tz {
            hints.set("timezoneHint", tz);
        }
        let _ = self.identity.ensure_profile(
            vm,
            &JsValue::Object(hints),
            &JsValue::Object(JsObject::new()),
        );
    }

    fn kernel_supports_profile(&self, vm: &JsObject) -> bool {
        self.rest.kernel_supports_profile(vm)
    }

    fn sync_claude_profile(&self, vm: &JsObject, wipe_account_state: bool) {
        self.rest.sync_claude_profile(vm, wipe_account_state)
    }

    fn seed_fresh_home(&self, vm: &JsObject) {
        self.rest.seed_fresh_home(vm)
    }

    fn ensure_slot(&self, id: &str, display_name: Option<&str>) -> Option<(String, f64)> {
        self.rest.ensure_slot(id, display_name)
    }

    fn ensure_slot_for_provider(
        &self,
        id: &str,
        provider: &str,
        display_name: Option<&str>,
    ) -> Option<(String, f64)> {
        self.rest
            .ensure_slot_for_provider(id, provider, display_name)
    }

    fn lifecycle(&self, event: JsObject) {
        self.rest.lifecycle(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    struct UnusedTool;
    impl ComputerTool for UnusedTool {
        fn bin(&self) -> String {
            "/nonexistent/kin-computer".into()
        }
        fn exists(&self) -> bool {
            false
        }
        fn create_flags(&self) -> Option<std::collections::BTreeSet<String>> {
            None
        }
        fn run(&self, _argv: &[String], _timeout_ms: u64) -> Result<(), String> {
            Err("unexpected tool call".into())
        }
    }

    #[test]
    fn prepare_start_scrubs_retired_persona_files_while_preserving_identity() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-prepare-start-scrub-{}-{}",
            std::process::id(),
            crate::util::random_hex(4).unwrap()
        ));
        let root = tmp.to_string_lossy().to_string();
        let fp = tmp.join("vms/vm-66/kvm/fingerprint");
        fs::create_dir_all(fp.join("persona/usr/local/bin")).unwrap();
        fs::create_dir_all(fp.join("system/etc")).unwrap();
        fs::create_dir_all(fp.join("system/hardware")).unwrap();
        fs::create_dir_all(fp.join("system/dmi/id")).unwrap();
        fs::write(fp.join("macos_persona.json"), r#"{"model":"Mac15,3"}"#).unwrap();
        fs::write(fp.join("SystemVersion.plist"), "<plist/>").unwrap();
        fs::write(fp.join("persona/usr/local/bin/sw_vers"), "#!/bin/sh\n").unwrap();
        fs::write(fp.join("system/etc/hostname"), "pc-66\n").unwrap();
        fs::write(
            fp.join("system/etc/machine-id"),
            "0123456789abcdef0123456789abcdef\n",
        )
        .unwrap();
        fs::write(fp.join("system/hardware/mac"), "aa:bb:cc:dd:ee:66\n").unwrap();
        fs::write(
            fp.join("identity.json"),
            r#"{"hostname":"pc-66","machine_id":"0123456789abcdef0123456789abcdef"}"#,
        )
        .unwrap();

        let clock = Arc::new(crate::util::SystemClock);
        let mut vm = JsObject::new()
            .with("id", "vm-66")
            .with("runtime", JsObject::new().with("type", "docker"))
            .with(
                "fingerprint",
                JsObject::new()
                    .with("device_id", "dev-66-keep")
                    .with("hostname", "pc-66")
                    .with("guest_machine_id", "0123456789abcdef0123456789abcdef"),
            );
        crate::vm_file::VmStore::new(root.clone(), clock.clone())
            .write("vm-66", &vm)
            .unwrap();

        let ident = SlotIdentity {
            project_root: root,
            tool: Arc::new(UnusedTool),
            pepper: Arc::new(FixedPepper("pepper".into())),
            random: Arc::new(crate::machine_spec::SystemRandom),
            clock,
            env: SlotEnv::empty(),
            cpuinfo_path: "/nonexistent/cpuinfo".into(),
        };

        let (computer, _mid) = ident.prepare_start(&mut vm).unwrap();
        assert_eq!(computer.hostname, "pc-66");
        assert!(!Path::new(&fp.join("macos_persona.json")).exists());
        assert!(!Path::new(&fp.join("SystemVersion.plist")).exists());
        assert!(!Path::new(&fp.join("persona")).exists());
        assert!(fp.join("identity.json").is_file());
        assert_eq!(
            vm.get("fingerprint")
                .and_then(|f| f.get("device_id"))
                .and_then(JsValue::as_str),
            Some("dev-66-keep")
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
