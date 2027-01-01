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

pub trait PepperSource: Send + Sync {
    fn pepper(&self) -> String;
}

pub struct FixedPepper(pub String);

impl PepperSource for FixedPepper {
    fn pepper(&self) -> String {
        self.0.clone()
    }
}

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

pub struct SlotIdentity {
    pub project_root: String,
    pub tool: Arc<dyn ComputerTool>,
    pub random: Arc<dyn MachineRandom>,
    pub env: SlotEnv,
    pub pepper: Arc<dyn PepperSource>,
    pub clock: Arc<dyn Clock>,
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

    pub fn live_records(&self) -> Vec<JsValue> {
        let dir = crate::jscompat_local::path::join(&[&self.project_root, "vms"]);
        crate::vm_file::scan_vm_records(&dir)
            .0
            .into_iter()
            .map(|(_, o)| JsValue::Object(o))
            .collect()
    }

    pub fn assign(&self, vm: &JsValue, taken: &TakenKeys) -> Result<JsObject, ComputerError> {
        self.assign_with(vm, taken, false)
    }

    /// With `fresh = true`, rebuilds rather than reusing an orphan dir from a failed create.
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

    pub fn ensure_computer(&self, vm: &JsValue) -> Result<Computer, ComputerError> {
        ensure_slot_computer(
            &self.project_root,
            vm,
            &SlotComputerOpts::default(),
            &self.computer_env(),
        )
        .map(|(c, _)| c)
    }

    pub fn capabilities(&self) -> Option<serde_json::Value> {
        self.tool.capabilities()
    }

    pub fn prepare_start(
        &self,
        vm: &mut JsObject,
    ) -> Result<(Computer, Option<String>), ComputerError> {
        let vm_snapshot = JsValue::Object(vm.clone());
        let mut computer = self.ensure_computer(&vm_snapshot)?;
        if !super::computer::is_computer_identity_aligned(vm, &computer) && self.tool.exists() {
            let (rebuilt, _) = ensure_slot_computer(
                &self.project_root,
                &vm_snapshot,
                &SlotComputerOpts {
                    fresh: true,
                    ..SlotComputerOpts::default()
                },
                &self.computer_env(),
            )?;
            computer = rebuilt;
        }
        let target_os = super::computer::slot_computer_os(&JsValue::Object(vm.clone()), None);
        if target_os != "macos" {
            super::computer::scrub_retired_persona_files(std::path::Path::new(&computer.dir));
        }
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

    fn overlay_computer_ssot(&self, vm: &mut JsObject, preserve_tz: Option<&str>) -> bool {
        let Some(id) = vm.get("id").and_then(JsValue::as_str).map(str::to_owned) else {
            return false;
        };
        let dir = super::computer::fingerprint_dir(&self.project_root, &id);
        let mut changed = false;
        if let Some(smp) = super::computer::read_slot_machine_profile_json(&dir) {
            if let Some(JsValue::Object(mut mp)) = vm.get("machine_profile").cloned() {
                let before = crate::jscompat_local::json::stringify(&JsValue::Object(mp.clone()));
                crate::machine_profile::merge_computer_ssot_into_profile(&mut mp, &smp);
                if let Some(tz) = preserve_tz.filter(|t| !t.is_empty()) {
                    mp.set("timezone", tz);
                }
                let after = crate::jscompat_local::json::stringify(&JsValue::Object(mp.clone()));
                if before != after {
                    vm.set("machine_profile", mp.clone());
                    let fp_base = if smp
                        .get("hardware")
                        .is_some_and(|v| matches!(v, JsValue::Object(_)))
                    {
                        vm.get("fingerprint").cloned().map(|mut v| {
                            if let JsValue::Object(ref mut o) = v {
                                o.remove("hardware");
                            }
                            v
                        })
                    } else {
                        vm.get("fingerprint").cloned()
                    };
                    let fp = super::profile::project_profile_to_vm_fingerprint(
                        &JsValue::Object(mp),
                        fp_base.as_ref(),
                    );
                    vm.set("fingerprint", fp);
                    changed = true;
                }
            }
        }
        if let Some(manifest) = super::computer::read_hardware_manifest_json(&dir) {
            let c = super::computer::Computer {
                manifest: Some(manifest),
                ..Default::default()
            };
            if super::computer::apply_computer_smbios_to_machine(vm, &c) {
                changed = true;
            }
        }
        changed
    }

    pub fn ensure_profile(
        &self,
        vm: &mut JsObject,
        hints: &JsValue,
        opts: &JsValue,
    ) -> super::profile::Ensured {
        let had_complete = super::profile::is_complete_profile(vm.get("machine_profile"));
        let force_reseed = opts.get("forceReseed").is_some_and(JsValue::truthy);
        let mut ensured =
            ensure_vm_slot_machine_profile(vm, hints, opts, &self.pepper.pepper(), &self.env);
        if (!had_complete || force_reseed) && ensured.profile.is_some() {
            let hint_tz = hints
                .get("timezoneHint")
                .or_else(|| hints.get("timezone"))
                .and_then(JsValue::as_str)
                .map(crate::machine_profile::valid_timezone)
                .filter(|t| !t.is_empty());
            if self.overlay_computer_ssot(vm, hint_tz.as_deref()) {
                ensured.profile = vm
                    .get("machine_profile")
                    .and_then(JsValue::as_object)
                    .cloned();
                ensured.changed = true;
            }
        }
        ensured
    }
}

impl IdentitySource for SlotIdentity {
    fn computer_pack(&self, prev: &JsObject) -> Result<JsObject, StepError> {
        let except = prev.get("id").and_then(JsValue::as_str);
        let live = self.live_records();
        let taken = taken_fingerprint_keys(live.iter(), except);
        self.assign(&JsValue::Object(prev.clone()), &taken)
            .map_err(|e| {
                // Refusals from pinned spec / unsupported kin-computer flags are 409 slot-state conflicts, not 500s.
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
        self.identity.overlay_computer_ssot(vm, None);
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

    fn builtin_backup_enabled(&self) -> bool {
        match self.identity.capabilities() {
            Some(caps) => caps
                .get("builtin_backup_enabled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            None => {
                let raw = self.identity.env.trimmed("KIN_COMPUTER_BUNDLE_BACKUP");
                !matches!(
                    raw.to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
            }
        }
    }

    fn builtin_supports_os(&self, os: &str) -> bool {
        super::computer::tool_builtin_supports_os(
            self.identity.tool.as_ref(),
            &self.identity.env,
            os,
        )
    }
}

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
        if let Some(src) = source {
            probe.assign(src);
        }
        let live = self.identity.live_records();
        let taken = taken_fingerprint_keys(live.iter(), None);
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

    #[test]
    fn prepare_start_auto_rebuilds_misaligned_legacy_slot_and_preserves_credentials() {
        struct RebuildTool(std::sync::Mutex<Vec<Vec<String>>>);
        impl ComputerTool for RebuildTool {
            fn bin(&self) -> String {
                "/fake/kin-computer".into()
            }
            fn exists(&self) -> bool {
                true
            }
            fn create_flags(&self) -> Option<std::collections::BTreeSet<String>> {
                Some(
                    [
                        "--runtime",
                        "--vm-id",
                        "--out",
                        "--os",
                        "--arch",
                        "--algorithm",
                        "--username",
                        "--tz",
                        "--locale",
                        "--theme",
                        "--telemetry",
                        "--cpu-vendor",
                        "--os-family",
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                )
            }
            fn run(&self, argv: &[String], _timeout_ms: u64) -> Result<(), String> {
                self.0.lock().unwrap().push(argv.to_vec());
                let out = argv
                    .windows(2)
                    .find(|w| w[0] == "--out")
                    .map(|w| w[1].clone())
                    .unwrap();
                let out_p = std::path::Path::new(&out);
                fs::create_dir_all(out_p.join("system/etc")).unwrap();
                fs::create_dir_all(out_p.join("system/dmi/id")).unwrap();
                fs::create_dir_all(out_p.join("system/hardware")).unwrap();
                fs::write(out_p.join("system/etc/hostname"), "aligned-host\n").unwrap();
                fs::write(
                    out_p.join("system/etc/machine-id"),
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
                )
                .unwrap();
                fs::write(out_p.join("system/hardware/mac"), "00:1b:21:aa:bb:cc\n").unwrap();
                fs::write(out_p.join("system/dmi/id/chassis_type"), "3\n").unwrap();
                let uuid_p = out_p.join("system/dmi/id/product_uuid");
                fs::write(&uuid_p, "11111111-2222-4333-8444-555555555555\n").unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&uuid_p, fs::Permissions::from_mode(0o400)).unwrap();
                }
                fs::write(
                    out_p.join("identity.json"),
                    r#"{"target_guest_os":"linux","hostname":"aligned-host","machine_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","username":"alice","home_dir":"/home/alice"}"#,
                )
                .unwrap();
                fs::write(
                    out_p.join("slot-machine-profile.json"),
                    r#"{"schema":"kin-slot-machine-profile/1","os_family":"linux","platform":"linux","platform_raw":"linux","stainless_os":"Linux","arch":"x64","hostname":"aligned-host","guest_machine_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","username":"alice","machine_home":"/home/alice","claude_config_dir":"/home/alice/.claude","ls_owner":"alice","ls_group":"alice","path_sep":"/","package_managers":"npm","runtimes":"node"}"#,
                )
                .unwrap();
                fs::write(
                    out_p.join("slot-hardware-manifest.json"),
                    r#"{"smbios":{"type1":{"manufacturer":"Standard PC Systems","product":"Workstation WS-500","version":"1.0","family":"Workstation","serial":"SN123","uuid":"11111111-2222-4333-8444-555555555555"}}}"#,
                )
                .unwrap();
                Ok(())
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-auto-rebuild-{}-{}",
            std::process::id(),
            crate::util::random_hex(4).unwrap()
        ));
        let root = tmp.to_string_lossy().to_string();
        let fp = tmp.join("vms/vm-77/kvm/fingerprint");
        let cred_dir = tmp.join("vms/vm-77/claude");
        fs::create_dir_all(fp.join("system/etc")).unwrap();
        fs::create_dir_all(fp.join("system/dmi/id")).unwrap();
        fs::create_dir_all(fp.join("system/hardware")).unwrap();
        fs::create_dir_all(&cred_dir).unwrap();
        // Existing valid OAuth credentials MUST survive computer auto-rebuild untouched.
        let cred_json =
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-keep-me","refreshToken":"rt-keep"}}"#;
        fs::write(cred_dir.join(".credentials.json"), cred_json).unwrap();
        // Seed a misaligned legacy computer dir (text chassis_type, wrong username, no slot-machine-profile.json).
        fs::write(fp.join("system/etc/hostname"), "legacy-host\n").unwrap();
        fs::write(
            fp.join("system/etc/machine-id"),
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n",
        )
        .unwrap();
        fs::write(fp.join("system/hardware/mac"), "00:1b:21:11:22:33\n").unwrap();
        fs::write(fp.join("system/dmi/id/chassis_type"), "Desktop\n").unwrap();
        fs::write(
            fp.join("identity.json"),
            r#"{"target_guest_os":"linux","hostname":"legacy-host","machine_id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","username":"staleuser"}"#,
        )
        .unwrap();

        let clock = Arc::new(crate::util::SystemClock);
        let mut vm = JsObject::new()
            .with("id", "vm-77")
            .with("target_computer_os", "linux")
            .with("computer_source", "synthetic")
            .with("runtime", JsObject::new().with("type", "docker"))
            .with(
                "fingerprint",
                JsObject::new()
                    .with("device_id", "dev-77-keep")
                    .with("username", "alice")
                    .with("hostname", "legacy-host"),
            )
            .with(
                "machine_profile",
                JsObject::new()
                    .with("os_family", "linux")
                    .with("device_id", "dev-77-keep")
                    .with("username", "wronguser")
                    .with("hostname", "wrong-host")
                    .with("machine_home", "/home/wronguser")
                    .with("claude_config_dir", "/home/wronguser/.claude"),
            );
        crate::vm_file::VmStore::new(root.clone(), clock.clone())
            .write("vm-77", &vm)
            .unwrap();

        let tool = Arc::new(RebuildTool(std::sync::Mutex::new(Vec::new())));
        let ident = SlotIdentity {
            project_root: root.clone(),
            tool: tool.clone(),
            pepper: Arc::new(FixedPepper("pepper".into())),
            random: Arc::new(crate::machine_spec::SystemRandom),
            clock: clock.clone(),
            env: SlotEnv::empty(),
            cpuinfo_path: "/nonexistent/cpuinfo".into(),
        };

        let (comp1, _mid) = ident.prepare_start(&mut vm).unwrap();
        assert_eq!(
            tool.0.lock().unwrap().len(),
            1,
            "misaligned legacy slot must trigger 1 rebuild"
        );
        assert_eq!(comp1.hostname, "aligned-host");
        assert_eq!(
            fs::read_to_string(cred_dir.join(".credentials.json")).unwrap(),
            cred_json,
            "stored OAuth credentials must remain intact after auto-rebuild"
        );
        let saved = crate::vm_file::VmStore::new(root.clone(), clock)
            .read("vm-77")
            .unwrap()
            .unwrap();
        let saved_mp = saved.get("machine_profile").unwrap();
        assert_eq!(
            saved_mp.get("hostname").and_then(JsValue::as_str),
            Some("aligned-host")
        );
        assert_eq!(
            saved_mp.get("username").and_then(JsValue::as_str),
            Some("alice")
        );
        assert_eq!(
            saved_mp.get("claude_config_dir").and_then(JsValue::as_str),
            Some("/home/alice/.claude")
        );
        assert_eq!(
            saved_mp.get("device_id").and_then(JsValue::as_str),
            Some("dev-77-keep")
        );

        // Second prepare_start MUST be idempotent (0 additional rebuilds)!
        let _ = ident.prepare_start(&mut vm).unwrap();
        assert_eq!(
            tool.0.lock().unwrap().len(),
            1,
            "aligned slot must NOT rebuild again on next start"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(
                fp.join("system/dmi/id/product_uuid"),
                fs::Permissions::from_mode(0o600),
            );
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn identity_create_env_reflects_tool_backup_capability() {
        struct CapsTool(Option<serde_json::Value>);
        impl ComputerTool for CapsTool {
            fn bin(&self) -> String {
                "/fake/kin-computer".into()
            }
            fn exists(&self) -> bool {
                true
            }
            fn create_flags(&self) -> Option<std::collections::BTreeSet<String>> {
                None
            }
            fn capabilities(&self) -> Option<serde_json::Value> {
                self.0.clone()
            }
            fn run(&self, _argv: &[String], _timeout_ms: u64) -> Result<(), String> {
                Ok(())
            }
        }
        struct DummyHost;
        impl CreateEnv for DummyHost {
            fn probe_kvm<'a>(&'a self) -> BoxFut<'a, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
            fn local_crag_supported(&self) -> bool {
                false
            }
            fn preflight_kernels(&self, _vm: &JsObject) -> Result<(), String> {
                Ok(())
            }
            fn computer_pack(
                &self,
                _probe: &JsObject,
                _live: &[JsObject],
            ) -> Result<JsObject, (String, String)> {
                Ok(JsObject::new())
            }
            fn ensure_slot(
                &self,
                _id: &str,
                _display_name: Option<&str>,
                _created_at: &str,
            ) -> Option<(String, f64)> {
                None
            }
            fn picked_proxy_state(
                &self,
                _proxy_id: &str,
                _owner: Option<&str>,
                _role: &str,
            ) -> Option<bool> {
                None
            }
            fn random(&self) -> &dyn MachineRandom {
                &crate::machine_spec::SystemRandom
            }
        }

        let make_env = |caps: Option<serde_json::Value>, env: SlotEnv| IdentityCreateEnv {
            identity: Arc::new(SlotIdentity {
                project_root: "/tmp".into(),
                tool: Arc::new(CapsTool(caps)),
                pepper: Arc::new(FixedPepper("pepper".into())),
                random: Arc::new(crate::machine_spec::SystemRandom),
                clock: Arc::new(crate::util::SystemClock),
                env,
                cpuinfo_path: "/nonexistent/cpuinfo".into(),
            }),
            host: Arc::new(DummyHost),
        };

        assert!(
            !make_env(
                Some(serde_json::json!({
                    "builtin_backup_enabled": false,
                    "builtin_counts": { "linux": 0, "macos": 0, "windows": 0 }
                })),
                SlotEnv::empty(),
            )
            .builtin_backup_enabled()
        );
        let enabled_env = make_env(
            Some(serde_json::json!({
                "builtin_backup_enabled": true,
                "builtin_counts": { "linux": 38, "macos": 23, "windows": 0 }
            })),
            SlotEnv::empty(),
        );
        assert!(enabled_env.builtin_backup_enabled());
        assert!(enabled_env.builtin_supports_os("linux"));
        assert!(enabled_env.builtin_supports_os("macos"));
        assert!(!enabled_env.builtin_supports_os("windows"));
        assert!(
            !make_env(
                None,
                SlotEnv::empty().with("KIN_COMPUTER_BUNDLE_BACKUP", "0"),
            )
            .builtin_backup_enabled()
        );
        let legacy_env = make_env(None, SlotEnv::empty());
        assert!(legacy_env.builtin_backup_enabled());
        assert!(legacy_env.builtin_supports_os("windows"));
        assert!(crate::env::SLOT_ENV_KEYS.contains(&"KIN_COMPUTER_BIN"));
        assert!(crate::env::SLOT_ENV_KEYS.contains(&"KIN_COMPUTER_BUNDLE_BACKUP"));

        // Real executable probe: KinComputer::from_env honors both KIN_COMPUTER_BIN and KIN_COMPUTER_BUNDLE_BACKUP.
        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-caps-env-{}-{}",
            std::process::id(),
            crate::util::random_hex(4).unwrap()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let fake_bin = tmp.join("fake-kin-computer.sh");
        fs::write(
            &fake_bin,
            "#!/bin/sh\nif [ \"$KIN_COMPUTER_BUNDLE_BACKUP\" = \"0\" ]; then\n  echo '{\"builtin_backup_enabled\":false,\"builtin_counts\":{\"linux\":0,\"macos\":0,\"windows\":0}}'\nelse\n  echo '{\"builtin_backup_enabled\":true,\"builtin_counts\":{\"linux\":38,\"macos\":23,\"windows\":0}}'\nfi\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let bin_str = fake_bin.to_string_lossy().to_string();
        let caps_off = super::super::computer::probe_kin_computer_capabilities(
            &SlotEnv::empty()
                .with("KIN_COMPUTER_BIN", &bin_str)
                .with("KIN_COMPUTER_BUNDLE_BACKUP", "0"),
            "/nonexistent/root",
        )
        .unwrap();
        assert_eq!(caps_off["builtin_backup_enabled"], false);
        let caps_on = super::super::computer::probe_kin_computer_capabilities(
            &SlotEnv::empty()
                .with("KIN_COMPUTER_BIN", &bin_str)
                .with("KIN_COMPUTER_BUNDLE_BACKUP", "1"),
            "/nonexistent/root",
        )
        .unwrap();
        assert_eq!(caps_on["builtin_backup_enabled"], true);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn prepare_start_auto_rebuilds_legacy_slot_with_synthetic_when_builtin_backup_disabled() {
        struct OssBackupDisabledTool(std::sync::Mutex<Vec<Vec<String>>>);
        impl ComputerTool for OssBackupDisabledTool {
            fn bin(&self) -> String {
                "/fake/oss-kin-computer".into()
            }
            fn exists(&self) -> bool {
                true
            }
            fn create_flags(&self) -> Option<std::collections::BTreeSet<String>> {
                Some(
                    [
                        "--runtime",
                        "--vm-id",
                        "--out",
                        "--os",
                        "--arch",
                        "--algorithm",
                        "--username",
                        "--tz",
                        "--locale",
                        "--theme",
                        "--telemetry",
                        "--cpu-vendor",
                        "--os-family",
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                )
            }
            fn capabilities(&self) -> Option<serde_json::Value> {
                Some(serde_json::json!({
                    "schema_version": 1,
                    "builtin_backup_enabled": false,
                    "builtin_counts": {
                        "linux": 0,
                        "macos": 0,
                        "macos_arm64": 0,
                        "macos_x64": 0,
                        "windows": 0
                    }
                }))
            }
            fn run(&self, argv: &[String], _timeout_ms: u64) -> Result<(), String> {
                self.0.lock().unwrap().push(argv.to_vec());
                let is_synthetic = argv
                    .windows(2)
                    .any(|w| w[0] == "--algorithm" && w[1] == "synthetic");
                let has_user_input = argv.iter().any(|a| {
                    matches!(
                        a.as_str(),
                        "--spec-file"
                            | "--linux-corpus"
                            | "--macos-corpus"
                            | "--windows-corpus"
                            | "--pc-corpus"
                    )
                });
                if !is_synthetic && !has_user_input {
                    return Err(
                        "builtin_backup_disabled: built-in real-machine DB is disabled; pass --algorithm synthetic or a user corpus/spec"
                            .into(),
                    );
                }
                let out = argv
                    .windows(2)
                    .find(|w| w[0] == "--out")
                    .map(|w| w[1].clone())
                    .unwrap();
                let out_p = std::path::Path::new(&out);
                fs::create_dir_all(out_p.join("system/etc")).unwrap();
                fs::create_dir_all(out_p.join("system/dmi/id")).unwrap();
                fs::create_dir_all(out_p.join("system/hardware")).unwrap();
                fs::write(out_p.join("system/etc/hostname"), "oss-aligned-host\n").unwrap();
                fs::write(
                    out_p.join("system/etc/machine-id"),
                    "cccccccccccccccccccccccccccccccc\n",
                )
                .unwrap();
                fs::write(out_p.join("system/hardware/mac"), "00:1b:21:cc:dd:ee\n").unwrap();
                fs::write(out_p.join("system/dmi/id/chassis_type"), "3\n").unwrap();
                let uuid_p = out_p.join("system/dmi/id/product_uuid");
                fs::write(&uuid_p, "22222222-3333-4444-8555-666666666666\n").unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&uuid_p, fs::Permissions::from_mode(0o400)).unwrap();
                }
                fs::write(
                    out_p.join("identity.json"),
                    r#"{"target_guest_os":"linux","hostname":"oss-aligned-host","machine_id":"cccccccccccccccccccccccccccccccc","username":"alice","home_dir":"/home/alice"}"#,
                )
                .unwrap();
                fs::write(
                    out_p.join("slot-machine-profile.json"),
                    r#"{"schema":"kin-slot-machine-profile/1","os_family":"linux","platform":"linux","platform_raw":"linux","stainless_os":"Linux","arch":"x64","hostname":"oss-aligned-host","guest_machine_id":"cccccccccccccccccccccccccccccccc","username":"alice","machine_home":"/home/alice","claude_config_dir":"/home/alice/.claude","ls_owner":"alice","ls_group":"alice","path_sep":"/","package_managers":"npm","runtimes":"node"}"#,
                )
                .unwrap();
                fs::write(
                    out_p.join("slot-hardware-manifest.json"),
                    r#"{"smbios":{"type1":{"manufacturer":"Standard PC Systems","product":"Workstation WS-500","version":"1.0","family":"Workstation","serial":"SN789","uuid":"22222222-3333-4444-8555-666666666666"}}}"#,
                )
                .unwrap();
                Ok(())
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-oss-legacy-rebuild-{}-{}",
            std::process::id(),
            crate::util::random_hex(4).unwrap()
        ));
        let root = tmp.to_string_lossy().to_string();
        let clock = Arc::new(crate::util::SystemClock);
        let tool = Arc::new(OssBackupDisabledTool(std::sync::Mutex::new(Vec::new())));
        let ident = SlotIdentity {
            project_root: root.clone(),
            tool: tool.clone(),
            pepper: Arc::new(FixedPepper("pepper".into())),
            random: Arc::new(crate::machine_spec::SystemRandom),
            clock: clock.clone(),
            env: SlotEnv::empty(),
            cpuinfo_path: "/nonexistent/cpuinfo".into(),
        };

        // Test both pre-M2 legacy shapes: omitted computer_source AND explicit "builtin".
        for (idx, (vm_id, source)) in [("vm-leg-omit", None), ("vm-leg-bi", Some("builtin"))]
            .into_iter()
            .enumerate()
        {
            let fp = tmp.join(format!("vms/{vm_id}/kvm/fingerprint"));
            let cred_dir = tmp.join(format!("vms/{vm_id}/cli-home/.claude"));
            fs::create_dir_all(fp.join("system/etc")).unwrap();
            fs::create_dir_all(fp.join("system/dmi/id")).unwrap();
            fs::create_dir_all(fp.join("system/hardware")).unwrap();
            fs::create_dir_all(&cred_dir).unwrap();
            let cred_json = r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-legacy-keep"}}"#;
            fs::write(cred_dir.join(".credentials.json"), cred_json).unwrap();
            // Seed pre-SSOT legacy computer dir (missing slot-machine-profile.json).
            fs::write(fp.join("system/etc/hostname"), "legacy-old\n").unwrap();
            fs::write(
                fp.join("system/etc/machine-id"),
                "dddddddddddddddddddddddddddddddd\n",
            )
            .unwrap();
            fs::write(fp.join("system/hardware/mac"), "00:1b:21:11:11:11\n").unwrap();
            fs::write(
                fp.join("identity.json"),
                r#"{"target_guest_os":"linux","hostname":"legacy-old","machine_id":"dddddddddddddddddddddddddddddddd","username":"alice"}"#,
            )
            .unwrap();

            let mut vm = JsObject::new()
                .with("id", vm_id)
                .with("target_computer_os", "linux")
                .with("runtime", JsObject::new().with("type", "docker"))
                .with(
                    "fingerprint",
                    JsObject::new()
                        .with("device_id", format!("dev-{vm_id}"))
                        .with("username", "alice")
                        .with("hostname", "legacy-old"),
                )
                .with(
                    "machine_profile",
                    JsObject::new()
                        .with("os_family", "linux")
                        .with("device_id", format!("dev-{vm_id}"))
                        .with("username", "alice")
                        .with("hostname", "legacy-old")
                        .with("machine_home", "/home/alice")
                        .with("claude_config_dir", "/home/alice/.claude"),
                );
            if let Some(src) = source {
                vm.set("computer_source", src);
            }
            crate::vm_file::VmStore::new(root.clone(), clock.clone())
                .write(vm_id, &vm)
                .unwrap();

            let (comp, _mid) = ident
                .prepare_start(&mut vm)
                .expect("legacy misaligned slot must auto-rebuild with --algorithm synthetic when backup disabled");
            assert_eq!(comp.hostname, "oss-aligned-host");
            assert_eq!(
                fs::read_to_string(cred_dir.join(".credentials.json")).unwrap(),
                cred_json,
                "credentials must survive OSS auto-rebuild"
            );
            let calls = tool.0.lock().unwrap();
            assert_eq!(calls.len(), idx + 1);
            assert!(
                calls[idx]
                    .windows(2)
                    .any(|w| w[0] == "--algorithm" && w[1] == "synthetic"),
                "OSS auto-rebuild must pass --algorithm synthetic, got {:?}",
                calls[idx]
            );
            drop(calls);

            // Second prepare_start must be idempotent (0 additional rebuilds).
            let _ = ident.prepare_start(&mut vm).unwrap();
            assert_eq!(tool.0.lock().unwrap().len(), idx + 1);
        }

        // Direct ensure_computer_dir with algorithm=None (e.g., native.rs / Host Codex / Gemini)
        // also falls back to --algorithm synthetic, whereas explicit real_db stays fail-closed.
        let ce = ident.computer_env();
        let native_out = tmp.join("native-ok").to_string_lossy().to_string();
        let (_c, native_argv) = super::super::computer::ensure_computer_dir(
            &super::super::computer::ComputerDirOpts {
                seed_id: "env-native-1".into(),
                out_dir: native_out,
                runtime: "docker".into(),
                os: "linux".into(),
                ..Default::default()
            },
            &ce,
        )
        .expect("direct ensure_computer_dir with algorithm=None should use --algorithm synthetic when backup disabled");
        assert!(
            native_argv
                .windows(2)
                .any(|w| w[0] == "--algorithm" && w[1] == "synthetic")
        );

        let real_db_out = tmp.join("real-db-fail").to_string_lossy().to_string();
        let err = super::super::computer::ensure_computer_dir(
            &super::super::computer::ComputerDirOpts {
                seed_id: "env-real-db".into(),
                out_dir: real_db_out,
                runtime: "docker".into(),
                os: "linux".into(),
                algorithm: Some("real_db".into()),
                ..Default::default()
            },
            &ce,
        )
        .expect_err("explicit --algorithm real_db must fail closed when backup disabled");
        assert!(err.message.contains("builtin_backup_disabled"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for vm_id in ["vm-leg-omit", "vm-leg-bi"] {
                let _ = fs::set_permissions(
                    tmp.join(format!(
                        "vms/{vm_id}/kvm/fingerprint/system/dmi/id/product_uuid"
                    )),
                    fs::Permissions::from_mode(0o600),
                );
            }
            let _ = fs::set_permissions(
                tmp.join("native-ok/system/dmi/id/product_uuid"),
                fs::Permissions::from_mode(0o600),
            );
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ensure_profile_converges_on_computer_ssot_after_clear_or_import() {
        let tmp =
            std::env::temp_dir().join(format!("vm2-ensure-profile-ssot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let fp = tmp.join("vms/vm-ssot-1/kvm/fingerprint");
        fs::create_dir_all(&fp).unwrap();
        fs::write(
            fp.join("slot-machine-profile.json"),
            r#"{"os_family":"darwin","arch":"arm64","hostname":"Ava-MacBook-Pro.local","display_hostname":"ava-macbook-pro","username":"avachen","machine_home":"/Users/avachen","timezone":"America/Los_Angeles","hardware":{"product_name":"Mac14,6","cpu_brand":"Apple M2 Max"}}"#,
        )
        .unwrap();
        fs::write(
            fp.join("slot-hardware-manifest.json"),
            r#"{"smbios":{"type1":{"manufacturer":"Apple Inc.","product":"Mac14,6","version":"1.0","family":"MacBook Pro","serial":"C02TEST12345","uuid":"11111111-2222-4333-8444-555555555555"}}}"#,
        )
        .unwrap();

        let ident = SlotIdentity::new(
            tmp.to_string_lossy().to_string(),
            Arc::new(UnusedTool),
            Arc::new(crate::machine_spec::SystemRandom),
            SlotEnv::empty(),
            Arc::new(FixedPepper("test-pepper".into())),
            Arc::new(crate::util::FixedClock(1_700_000_000_000)),
        );
        // Simulate a slot whose machine_profile was removed (clear-credential or fresh stateless import).
        let mut vm = JsObject::new()
            .with("id", "vm-ssot-1")
            .with("computer_os", "macos")
            .with("target_computer_os", "macos")
            .with("computer_arch", "arm64")
            .with("machine_profile_opt_in", true);
        let hints = JsObject::new()
            .with("accountUuid", "acct-relogin-1")
            .with("timezoneHint", "Europe/Berlin");
        let ensured = ident.ensure_profile(&mut vm, &JsValue::Object(hints), &JsValue::Null);
        assert!(ensured.changed);
        let mp = vm
            .get("machine_profile")
            .and_then(JsValue::as_object)
            .expect("machine_profile created");
        assert_eq!(
            mp.get("hostname").and_then(JsValue::as_str),
            Some("Ava-MacBook-Pro.local")
        );
        assert_eq!(
            mp.get("username").and_then(JsValue::as_str),
            Some("avachen")
        );
        assert_eq!(
            mp.get("timezone").and_then(JsValue::as_str),
            Some("Europe/Berlin"),
            "explicit timezoneHint must not be clobbered by computer SSOT default"
        );
        assert_eq!(
            vm.get("machine")
                .and_then(|m| m.get("smbios"))
                .and_then(|s| s.get("product"))
                .and_then(JsValue::as_str),
            Some("Mac14,6")
        );
        let fp_hw = vm
            .get("fingerprint")
            .and_then(|f| f.get("hardware"))
            .and_then(JsValue::as_object)
            .expect("fingerprint.hardware");
        assert_eq!(
            fp_hw.get("product_name").and_then(JsValue::as_str),
            Some("Mac14,6")
        );
        assert!(
            !fp_hw.contains_key("model_id") && !fp_hw.contains_key("cpu_model"),
            "fingerprint.hardware must not retain stale pre-SSOT keys: {fp_hw:?}"
        );
        let _ = fs::remove_dir_all(&tmp);
    }
}
