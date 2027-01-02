use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use crate::env::SlotEnv;
use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};
use crate::jscompat_local::path as jspath;
use crate::kind::{ModeOpts, is_custom_kvm_mode, is_kvm_runtime, is_valid_slot_username};

use super::super::workstation::{TakenKeys, generate_workstation_fingerprint};
use super::{Computer, ComputerEnv, ComputerError, ensure_slot_computer, js_str};

#[derive(Clone, Debug, Default)]
pub struct SlotComputerOpts<'a> {
    pub timezone: Option<&'a JsValue>,
    pub locale: Option<&'a JsValue>,
    pub cpu_vendor: Option<String>,
    pub username: Option<&'a JsValue>,
    pub taken: Option<&'a TakenKeys>,
    pub os: Option<String>,
    /// New slot: never reuse an orphan directory left by a failed create.
    pub fresh: bool,
}

pub fn slot_computer_os(vm: &JsValue, explicit: Option<&str>) -> &'static str {
    let pick = |raw: Option<&str>| crate::machine_spec::normalize_computer_os(raw);
    if let Some(os) = pick(explicit) {
        return os;
    }
    if let Some(os) = pick(vm.get("target_computer_os").and_then(JsValue::as_str)) {
        return os;
    }
    if let Some(os) = pick(vm.get("computer_os").and_then(JsValue::as_str)) {
        return os;
    }
    if let Some(fam) = vm
        .get("machine_profile")
        .and_then(|p| p.get("os_family"))
        .and_then(JsValue::as_str)
    {
        if !js_trim(fam).is_empty() {
            return crate::machine_spec::computer_os_of_family(fam);
        }
    }
    "linux"
}

pub fn slot_computer_arch(vm: &JsValue) -> Option<String> {
    let raw = vm
        .get("computer_arch")
        .or_else(|| vm.get("target_computer_arch"))
        .and_then(JsValue::as_str)
        .map(|s| js_trim(s).to_lowercase())?;
    matches!(raw.as_str(), "any" | "arm64" | "x64").then_some(raw)
}

/// Returns `false` when an existing computer directory is misaligned with the slot's OS or
/// identity (missing SSOT `slot-machine-profile.json`, split-brain between `slot-machine-profile.json`
/// / `computer` and `vm.machine_profile` / `vm.machine`, wrong OS or explicit macOS arch, pre-fix
/// non-integer `dmi/id/chassis_type`, wrong `product_uuid` mode, or missing KVM `smbios-type3.bin`),
/// signalling `prepare_start` to rebuild the computer directory while preserving credentials.
pub fn is_computer_identity_aligned(vm: &JsObject, computer: &Computer) -> bool {
    let vm_v = JsValue::Object(vm.clone());
    let want_os = slot_computer_os(&vm_v, None);
    let want_family = crate::machine_spec::computer_os_family(want_os);
    if !computer.target_guest_os.is_empty() && computer.target_guest_os != want_os {
        return false;
    }
    if want_os == "macos" {
        let persona_json = jspath::join(&[&computer.dir, "macos_persona.json"]);
        if !Path::new(&persona_json).is_file() {
            return false;
        }
    }
    if computer.kvm {
        let type3_bin = jspath::join(&[&computer.dir, "smbios-type3.bin"]);
        if !Path::new(&type3_bin).is_file() {
            return false;
        }
    }
    for chassis_path in [
        jspath::join(&[&computer.dir, "system", "dmi", "id", "chassis_type"]),
        jspath::join(&[&computer.dir, "dmi", "id", "chassis_type"]),
    ] {
        if let Ok(raw) = fs::read_to_string(&chassis_path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
        }
    }
    for uuid_path in [
        jspath::join(&[&computer.dir, "system", "dmi", "id", "product_uuid"]),
        jspath::join(&[&computer.dir, "dmi", "id", "product_uuid"]),
    ] {
        if let Ok(meta) = fs::symlink_metadata(&uuid_path) {
            if meta.is_file() && meta.permissions().mode() & 0o777 != 0o400 {
                return false;
            }
        }
    }
    let Some(smp) = &computer.slot_machine_profile else {
        // Pre-SSOT legacy computer directory has no `slot-machine-profile.json`: rebuild so all
        // hardware, DMI, proc, and telemetry traits converge on a single source of truth.
        return false;
    };
    let smp_family = smp
        .get("os_family")
        .and_then(JsValue::as_str)
        .map(crate::machine_profile::normalize_os_family)
        .unwrap_or("");
    if !smp_family.is_empty() && smp_family != want_family {
        return false;
    }
    if want_os == "macos" {
        if let Some(want_arch) = slot_computer_arch(&vm_v).filter(|a| a == "arm64" || a == "x64") {
            let smp_arch = smp
                .get("arch")
                .and_then(JsValue::as_str)
                .map(js_trim)
                .unwrap_or("");
            if !smp_arch.is_empty() && smp_arch != want_arch {
                return false;
            }
        }
    }
    if let Some(JsValue::Object(mp)) = vm.get("machine_profile") {
        let mp_family = mp
            .get("os_family")
            .and_then(JsValue::as_str)
            .map(crate::machine_profile::normalize_os_family)
            .unwrap_or("");
        if !mp_family.is_empty() && mp_family != want_family {
            return false;
        }
        let mp_user = mp
            .get("username")
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("");
        if !mp_user.is_empty() && !computer.username.is_empty() && computer.username != mp_user {
            return false;
        }
        let smp_user = smp
            .get("username")
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("");
        if !mp_user.is_empty() && !smp_user.is_empty() && smp_user != mp_user {
            return false;
        }
        let mp_host = mp
            .get("hostname")
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("");
        let smp_host = smp
            .get("hostname")
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("");
        let display_host = smp
            .get("display_hostname")
            .or_else(|| mp.get("display_hostname"))
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("");
        let computer_host_matches = |comp_host: &str| {
            comp_host == mp_host
                || (!display_host.is_empty() && comp_host.eq_ignore_ascii_case(display_host))
                || (want_os == "macos"
                    && mp_host
                        .strip_suffix(".local")
                        .or_else(|| mp_host.strip_suffix(".LOCAL"))
                        .is_some_and(|base| comp_host.eq_ignore_ascii_case(base)))
        };
        if !mp_host.is_empty()
            && !computer.hostname.is_empty()
            && !computer_host_matches(&computer.hostname)
        {
            return false;
        }
        if !mp_host.is_empty() && !smp_host.is_empty() && smp_host != mp_host {
            return false;
        }
        let mp_home = mp
            .get("machine_home")
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("");
        let smp_home = smp
            .get("machine_home")
            .and_then(JsValue::as_str)
            .map(js_trim)
            .unwrap_or("");
        if !mp_home.is_empty() && !smp_home.is_empty() && smp_home != mp_home {
            return false;
        }
    }
    if let (Some(manifest), Some(JsValue::Object(machine))) =
        (&computer.manifest, vm.get("machine"))
    {
        if let (Some(JsValue::Object(t1)), Some(JsValue::Object(m_smbios))) = (
            manifest.get("smbios").and_then(|s| s.get("type1")),
            machine.get("smbios"),
        ) {
            let man_prod = t1
                .get("product")
                .and_then(JsValue::as_str)
                .map(js_trim)
                .unwrap_or("");
            let vm_prod = m_smbios
                .get("product")
                .and_then(JsValue::as_str)
                .map(js_trim)
                .unwrap_or("");
            if !man_prod.is_empty() && !vm_prod.is_empty() && man_prod != vm_prod {
                return false;
            }
        }
    }
    true
}

pub fn apply_computer_smbios_to_machine(vm: &mut JsObject, computer: &Computer) -> bool {
    let Some(manifest) = &computer.manifest else {
        return false;
    };
    let Some(JsValue::Object(smbios_src)) = manifest.get("smbios") else {
        return false;
    };
    let Some(JsValue::Object(t1)) = smbios_src.get("type1") else {
        return false;
    };
    let mut machine = match vm.get("machine") {
        Some(JsValue::Object(m)) => m.clone(),
        _ => JsObject::new(),
    };
    let mut smbios = match machine.get("smbios") {
        Some(JsValue::Object(s)) => s.clone(),
        _ => JsObject::new(),
    };
    let mut changed = false;
    for k in [
        "manufacturer",
        "product",
        "version",
        "family",
        "serial",
        "uuid",
    ] {
        if let Some(v) = t1.get(k).filter(|v| v.truthy()) {
            if smbios.get(k) != Some(v) {
                smbios.set(k, v.clone());
                changed = true;
            }
        }
    }
    if !computer.mac.is_empty()
        && machine.get("mac").and_then(JsValue::as_str) != Some(&computer.mac)
    {
        machine.set("mac", computer.mac.as_str());
        changed = true;
    }
    if changed {
        machine.set("smbios", smbios);
        vm.set("machine", machine);
    }
    changed
}

pub fn assign_computer_fingerprint(
    project_root: &str,
    vm: &JsValue,
    taken: &TakenKeys,
    now_iso: &str,
    cpu_vendor: Option<String>,
    fresh: bool,
    ce: &ComputerEnv<'_>,
) -> Result<(JsObject, Computer, Vec<String>), ComputerError> {
    let (computer, argv) = ensure_slot_computer(
        project_root,
        vm,
        &SlotComputerOpts {
            cpu_vendor,
            taken: Some(taken),
            fresh,
            ..SlotComputerOpts::default()
        },
        ce,
    )?;
    if taken.hostname.contains(&computer.hostname)
        || taken.guest_machine_id.contains(&computer.guest_machine_id)
        || (!computer.username.is_empty() && taken.username.contains(&computer.username))
    {
        return Err(ComputerError::new(
            None,
            "workstation fingerprint collision",
        ));
    }
    let mut out = generate_workstation_fingerprint(vm, taken, now_iso, ce.random)
        .map_err(|m| ComputerError::new(None, m))?;
    out.set("hostname", computer.hostname.as_str());
    out.set("guest_machine_id", computer.guest_machine_id.as_str());
    if !computer.target_guest_os.is_empty() {
        out.set(
            "os_family",
            crate::machine_spec::computer_os_family(&computer.target_guest_os),
        );
    }
    if let Some(smp) = &computer.slot_machine_profile {
        out = super::profile::project_profile_to_vm_fingerprint(
            &JsValue::Object(smp.clone()),
            Some(&JsValue::Object(out)),
        );
    } else if let Some(rel) = computer
        .kernel_profile
        .as_ref()
        .and_then(|k| k.get("release"))
        .filter(|v| v.truthy())
    {
        if computer.target_guest_os.is_empty() || computer.target_guest_os == "linux" {
            out.set("linux_kernel", js_trim(&rel.to_js_string()));
        }
    }
    if is_valid_slot_username(&JsValue::from(computer.username.as_str())) {
        out.set("username", computer.username.as_str());
        if is_kvm_runtime(vm) {
            out.set("kvm_custom_user", true);
            if is_custom_kvm_mode(vm, &ModeOpts::default(), ce.env) {
                out.set("guest_uid", 1000.0);
                out.set("guest_gid", 1000.0);
            }
        }
    }
    Ok((out, computer, argv))
}

pub fn remember_computer(
    vm: &mut JsObject,
    computer: &Computer,
    env: &SlotEnv,
) -> Option<RememberPatch> {
    if computer.hostname.is_empty() || !vm.get("id").is_some_and(JsValue::truthy) {
        return None;
    }
    let mut ssot_changed = false;
    if let Some(smp) = &computer.slot_machine_profile {
        if let Some(JsValue::Object(mut cur_mp)) = vm.get("machine_profile").cloned() {
            let before = jsjson::stringify(&JsValue::Object(cur_mp.clone()));
            crate::machine_profile::merge_computer_ssot_into_profile(&mut cur_mp, smp);
            let after = jsjson::stringify(&JsValue::Object(cur_mp.clone()));
            if before != after {
                vm.set("machine_profile", cur_mp.clone());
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
                    &JsValue::Object(cur_mp),
                    fp_base.as_ref(),
                );
                vm.set("fingerprint", fp);
                ssot_changed = true;
            }
        }
    }
    if apply_computer_smbios_to_machine(vm, computer) {
        ssot_changed = true;
    }
    let fp = match vm.get("fingerprint") {
        Some(JsValue::Object(o)) => o.clone(),
        _ => JsObject::new(),
    };
    let has_profile = matches!(
        vm.get("machine_profile"),
        Some(JsValue::Object(_) | JsValue::Array(_))
    );
    let truthy = |k: &str| fp.get(k).is_some_and(JsValue::truthy);
    let next_user = (!truthy("username")
        && !truthy("hostname")
        && !truthy("device_id")
        && is_valid_slot_username(&JsValue::from(computer.username.as_str())))
    .then(|| computer.username.clone());
    let vm_v = JsValue::Object(vm.clone());
    let guest_ids = next_user.is_some()
        && is_kvm_runtime(&vm_v)
        && is_custom_kvm_mode(&vm_v, &ModeOpts::default(), env)
        && !truthy("guest_uid")
        && !truthy("guest_gid");
    let host_matches = if has_profile {
        fp.get("computer_hostname").and_then(JsValue::as_str) == Some(computer.hostname.as_str())
    } else {
        fp.get("hostname").and_then(JsValue::as_str) == Some(computer.hostname.as_str())
    };
    let same = host_matches
        && js_trim(&js_str(fp.get("guest_machine_id"))).to_lowercase() == computer.guest_machine_id
        && next_user.is_none()
        && !ssot_changed;
    if same {
        return None;
    }
    let patch = RememberPatch {
        hostname: computer.hostname.clone(),
        guest_machine_id: computer.guest_machine_id.clone(),
        username: next_user,
        guest_ids,
        machine_profile: if ssot_changed {
            vm.get("machine_profile")
                .and_then(JsValue::as_object)
                .cloned()
        } else {
            None
        },
        machine: if ssot_changed {
            vm.get("machine").and_then(JsValue::as_object).cloned()
        } else {
            None
        },
    };
    let mut next = fp;
    patch.apply(&mut next, has_profile);
    vm.set("fingerprint", next);
    Some(patch)
}

pub fn remember_computer_in_project(
    project_root: &str,
    vm: &mut JsObject,
    computer: &Computer,
    env: &SlotEnv,
    now_iso: &str,
) -> std::io::Result<bool> {
    let had_profile = matches!(
        vm.get("machine_profile"),
        Some(JsValue::Object(_) | JsValue::Array(_))
    );
    let Some(patch) = remember_computer(vm, computer, env) else {
        return Ok(false);
    };
    let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
    let path = jspath::join(&[project_root, "vms", &format!("{id}.json")]);
    crate::vm_file::with_record_lock(&path, || {
        if !Path::new(&path).exists() {
            return Ok(true);
        }
        let text = fs::read_to_string(&path)?;
        let mut disk = match jsjson::parse(&text) {
            Ok(JsValue::Object(o)) => o,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "vm record is not a JSON object",
                ));
            }
        };
        patch.apply_to_disk(&mut disk, had_profile, now_iso);
        crate::vm_file::write_record_keep_exit(&path, &disk, Some(0o600))?;
        Ok(true)
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct RememberPatch {
    pub hostname: String,
    pub guest_machine_id: String,
    pub username: Option<String>,
    pub guest_ids: bool,
    pub machine_profile: Option<JsObject>,
    pub machine: Option<JsObject>,
}

impl RememberPatch {
    pub fn apply(&self, fp: &mut JsObject, profile_present: bool) {
        if profile_present {
            fp.set("computer_hostname", self.hostname.as_str());
        } else {
            fp.set("hostname", self.hostname.as_str());
        }
        fp.set("guest_machine_id", self.guest_machine_id.as_str());
        if let Some(u) = &self.username {
            fp.set("username", u.as_str());
        }
        if self.guest_ids {
            fp.set("guest_uid", 1000.0);
            fp.set("guest_gid", 1000.0);
        }
    }

    pub fn apply_to_disk(&self, disk: &mut JsObject, mem_has_profile: bool, now_iso: &str) {
        if let Some(mp) = &self.machine_profile {
            disk.set("machine_profile", mp.clone());
        }
        if let Some(m) = &self.machine {
            disk.set("machine", m.clone());
        }
        let disk_has_profile = mem_has_profile
            || matches!(
                disk.get("machine_profile"),
                Some(JsValue::Object(_) | JsValue::Array(_))
            );
        let mut fp = match disk.get("fingerprint") {
            Some(JsValue::Object(o)) => o.clone(),
            _ => JsObject::new(),
        };
        if let Some(mp) = &self.machine_profile {
            if mp
                .get("hardware")
                .is_some_and(|v| matches!(v, JsValue::Object(_)))
            {
                fp.remove("hardware");
            }
            fp = super::profile::project_profile_to_vm_fingerprint(
                &JsValue::Object(mp.clone()),
                Some(&JsValue::Object(fp)),
            );
        }
        self.apply(&mut fp, disk_has_profile);
        disk.set("fingerprint", fp);
        disk.set("updated_at", now_iso);
    }
}
