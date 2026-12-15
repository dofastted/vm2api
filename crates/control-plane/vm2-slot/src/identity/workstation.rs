//! The control-plane half of a slot's computer identity —
//! identity/workstation-fingerprint.mjs (`takenFingerprintKeys` :31,
//! `generateWorkstationFingerprint` :55, `ensureGuestMachineIdFile` :128) and
//! the Linux workstation portrait of identity/workstation-profile.mjs
//! (`slotIndex` :65, `workstationFamily` :71, `workstationSkuId` :81,
//! `workstationKernel` :87).
//!
//! `device_id` stays a control-plane 64-hex value (never the SMBIOS UUID); the
//! hostname / machine-id drawn here are replaced by the kin-computer ones in
//! [`super::computer::assign_computer_fingerprint`]. Every draw goes through
//! [`MachineRandom`] in Node's order.

use crate::jscompat_local::json::{JsObject, JsValue, js_trim};
use crate::machine_profile::valid_timezone;
use crate::machine_spec::MachineRandom;

pub const STANDARD_LOCALE: &str = "en_US.UTF-8";

/// `HOSTNAME_RE` = `/^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/`.
pub fn is_hostname(s: &str) -> bool {
    let b = s.as_bytes();
    let ok = |c: &u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    match b.len() {
        0 => false,
        1 => ok(&b[0]),
        n if n <= 63 => {
            ok(&b[0]) && ok(&b[n - 1]) && b[1..n - 1].iter().all(|c| ok(c) || *c == b'-')
        }
        _ => false,
    }
}

fn is_hex_len(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|c| c.is_ascii_hexdigit())
}

/// `MACHINE_ID_RE` = `/^[0-9a-f]{32}$/i`.
pub fn is_machine_id(s: &str) -> bool {
    is_hex_len(s, 32)
}

/// `DEVICE_ID_RE` = `/^[0-9a-f]{64}$/i`.
pub fn is_device_id(s: &str) -> bool {
    is_hex_len(s, 64)
}

/// A JS `Set` of strings (insertion order kept: `--exclude-usernames` lists it).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeySet(Vec<String>);

impl KeySet {
    pub fn insert(&mut self, s: String) {
        if !self.contains(&s) {
            self.0.push(s);
        }
    }

    pub fn contains(&self, s: &str) -> bool {
        self.0.iter().any(|x| x == s)
    }

    pub fn iter(&self) -> impl Iterator<Item = &String> {
        self.0.iter()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromIterator<String> for KeySet {
    fn from_iter<I: IntoIterator<Item = String>>(iter: I) -> Self {
        let mut s = KeySet::default();
        for x in iter {
            s.insert(x);
        }
        s
    }
}

/// `takenFingerprintKeys(vms, { exceptId })`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TakenKeys {
    pub hostname: KeySet,
    pub device_id: KeySet,
    pub guest_machine_id: KeySet,
    pub username: KeySet,
}

pub fn taken_fingerprint_keys<'a>(
    vms: impl IntoIterator<Item = &'a JsValue>,
    except_id: Option<&str>,
) -> TakenKeys {
    let mut t = TakenKeys::default();
    let except = except_id.filter(|s| !s.is_empty());
    for vm in vms {
        if let (Some(e), Some(JsValue::String(id))) = (except, vm.get("id")) {
            if id == e {
                continue;
            }
        }
        let fp = vm.get("fingerprint").filter(|v| v.truthy());
        let field = |k: &str| {
            fp.and_then(|f| f.get(k))
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
        };
        if let Some(v) = field("hostname") {
            t.hostname.insert(v);
        }
        if let Some(v) = field("device_id") {
            t.device_id.insert(v);
        }
        if let Some(v) = field("guest_machine_id") {
            t.guest_machine_id.insert(v);
        }
        if let Some(v) = field("username") {
            t.username.insert(js_trim(&v).to_string());
        }
    }
    t
}

fn js_str(v: Option<&JsValue>) -> String {
    v.filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default()
}

/// `slotIndex(vm)`: `vm-<n>` or an all-digit id, else 0.
pub fn slot_index(vm: &JsValue) -> f64 {
    let raw = js_str(vm.get("id").filter(|v| v.truthy()).or(vm.get("vmId")));
    let raw = js_trim(&raw);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    // `/^vm-(\d+)$/i`, then `/^0*(\d+)$/` (= the whole all-digit id).
    let tail = raw
        .get(..3)
        .filter(|p| p.eq_ignore_ascii_case("vm-"))
        .map(|_| &raw[3..]);
    match tail {
        Some(t) if digits(t) => t.parse::<f64>().unwrap_or(0.0),
        _ if digits(raw) => raw.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// `workstationFamily(vm)`.
pub fn workstation_family(vm: &JsValue) -> &'static str {
    let fp = vm.get("fingerprint");
    let os_id = js_str(fp.and_then(|f| f.get("os_id"))).to_lowercase();
    let kernel = js_str(
        vm.get("kernel")
            .filter(|v| v.truthy())
            .or_else(|| fp.and_then(|f| f.get("os_pretty"))),
    )
    .to_lowercase();
    for fam in ["ubuntu", "debian", "arch", "fedora"] {
        if os_id == fam || kernel.contains(fam) {
            return fam;
        }
    }
    "ubuntu"
}

/// `workstationSkuId(vm)`.
pub fn workstation_sku_id(vm: &JsValue) -> &'static str {
    let n = slot_index(vm);
    if n == 0.0 || n % 2.0 == 0.0 {
        "2c4g"
    } else {
        "4c8g"
    }
}

fn family_kernels(family: &str) -> &'static [&'static str] {
    match family {
        "debian" => &["6.1.0-25-amd64", "6.1.0-28-amd64", "6.1.0-31-amd64"],
        "arch" => &["6.12.8-arch1-1", "6.12.10-arch1-1", "6.13.1-arch1-1"],
        "fedora" => &["6.11.8-300.fc41.x86_64", "6.11.10-300.fc41.x86_64"],
        _ => &[
            "6.8.0-47-generic",
            "6.8.0-51-generic",
            "6.8.0-52-generic",
            "6.8.0-54-generic",
        ],
    }
}

/// `workstationKernel(vm)`.
pub fn workstation_kernel(vm: &JsValue) -> &'static str {
    let list = family_kernels(workstation_family(vm));
    let n = slot_index(vm);
    let n = if n == 0.0 { 1.0 } else { n };
    list[(n % list.len() as f64) as usize]
}

/// `generateWorkstationFingerprint(vm, { taken, now })`.
pub fn generate_workstation_fingerprint(
    vm: &JsValue,
    taken: &TakenKeys,
    now_iso: &str,
    r: &dyn MachineRandom,
) -> Result<JsObject, String> {
    let family = workstation_family(vm);
    let mut hostname = String::new();
    let mut device_id = String::new();
    let mut guest_machine_id = String::new();
    let clash = |h: &str, d: &str, m: &str| {
        taken.hostname.contains(h)
            || taken.device_id.contains(d)
            || taken.guest_machine_id.contains(m)
    };
    for _ in 0..16 {
        hostname = format!("{family}-{}", hex::encode(r.bytes(2)));
        device_id = hex::encode(r.bytes(32));
        guest_machine_id = hex::encode(r.bytes(16));
        if !clash(&hostname, &device_id, &guest_machine_id) {
            break;
        }
    }
    if clash(&hostname, &device_id, &guest_machine_id) {
        return Err("workstation fingerprint collision".into());
    }
    let mut out = JsObject::new();
    out.set("hostname", hostname);
    out.set("guest_machine_id", guest_machine_id);
    out.set("device_id", device_id);
    out.set("session_id", r.uuid());
    out.set("sku", workstation_sku_id(vm));
    out.set("linux_kernel", workstation_kernel(vm));
    out.set("timezone", valid_timezone(&js_str(vm.get("timezone"))));
    let locale = js_trim(&js_str(vm.get("locale"))).to_string();
    out.set(
        "locale",
        if locale.is_empty() {
            STANDARD_LOCALE.to_string()
        } else {
            locale
        },
    );
    out.set("source", "generated");
    out.set("generated_at", now_iso);
    out.set("reset_at", now_iso);
    Ok(out)
}

/// `ensureGuestMachineIdFile(projectRoot, vm)`: `vms/<id>/machine-id` follows
/// the record (rewritten when its content differs). `Ok(None)` = nothing to do.
pub fn ensure_guest_machine_id_file(
    project_root: &str,
    vm: &JsValue,
) -> std::io::Result<Option<String>> {
    let id = js_trim(&js_str(
        vm.get("fingerprint")
            .and_then(|f| f.get("guest_machine_id")),
    ))
    .to_string();
    let vm_id = js_str(vm.get("id"));
    if !is_machine_id(&id) || vm_id.is_empty() || project_root.is_empty() {
        return Ok(None);
    }
    let dest = crate::jscompat_local::path::join(&[project_root, "vms", &vm_id, "machine-id"]);
    if let Ok(m) = std::fs::metadata(&dest) {
        if m.is_file() {
            if let Ok(text) = std::fs::read_to_string(&dest) {
                if js_trim(&text).to_lowercase() == id.to_lowercase() {
                    return Ok(Some(dest));
                }
            }
        }
    }
    crate::protocols::write_guest_machine_id(&dest, &id)?;
    Ok(Some(dest))
}
