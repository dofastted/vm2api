//! Slot identity collection — port of `vm/guest-identity.mjs` `collectSlotIdentity` (:221) with
//! `mergeGuestFingerprint` (:82), `mergeGuestHardware` (:45), the guest reader
//! (`vm/guest-identity-reader.mjs` `readGuestIdentity` :182, `READ_IDENTITY` script,
//! `normalizeGuestHardware` / `parseGuestHardware`), and the two post-steps it runs:
//! `applyOfficialFingerprintToVm` (identity/official-fingerprint.mjs:96) and
//! `syncNativeTelemetry` (vm-runtime.mjs:943 → `writeKernelConfig`, then `slotHost.syncRun`).
//!
//! The guest script is Node's text byte for byte (`READ_IDENTITY`); it runs in the slot through
//! vm2-slot's `run_in_slot` (KVM: `kin-guest-exec`), 64 KiB output cap, 5 s (KVM 20 s). The record
//! is read and written back whole (`atomicWriteJson`, 0600) like Node; device_id / session_id /
//! generated hostname / catalog kernel are never rotated here. Tests: `tests/identity_golden.rs`.

use crate::BoxFut;
use serde_json::Value;
use std::path::Path;
use vm2_slot::jscompat_local::json::{self as jsjson, JsObject, JsValue};
use vm2_slot::jscompat_local::path as jspath;
use vm2_slot::json_bridge::{from_serde, to_serde};

/// `GUEST_IDENTITY_SCHEMA`.
pub const GUEST_IDENTITY_SCHEMA: &str = "1";
const DMI_KEYS: [&str; 6] = [
    "manufacturer",
    "product",
    "version",
    "family",
    "serial",
    "uuid",
];
/// `OFFICIAL_STAINLESS` (identity/vm-identity.mjs:25).
const STAINLESS_LANG: &str = "js";
const STAINLESS_RUNTIME: &str = "node";
const STAINLESS_RUNTIME_VERSION: &str = "v26.12.1";
const STAINLESS_PACKAGE_VERSION: &str = "0.128.0";

/// `READ_IDENTITY` (guest-identity-reader.mjs:68), the script the guest runs (`sh -c`).
pub const READ_IDENTITY: &str = include_str!("shell/read_identity.sh");

fn text_or_null(v: Option<&JsValue>) -> JsValue {
    match v {
        None | Some(JsValue::Null) => JsValue::Null,
        Some(x) => {
            let t = x.to_js_string();
            let t = jsjson::js_trim(&t);
            if t.is_empty() {
                JsValue::Null
            } else {
                t.into()
            }
        }
    }
}

/// `Number.parseInt(String(v), 10)`: leading whitespace, sign, digits.
fn parse_int(s: &str) -> f64 {
    let t = jsjson::js_trim(s);
    let (neg, rest) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return f64::NAN;
    }
    let n: f64 = digits.parse().unwrap_or(f64::NAN);
    if neg { -n } else { n }
}

fn int_or_null(v: Option<&JsValue>) -> JsValue {
    let n = match v {
        None | Some(JsValue::Null) => return JsValue::Null,
        Some(JsValue::String(s)) if s.is_empty() => return JsValue::Null,
        Some(JsValue::Number(n)) => *n,
        Some(x) => parse_int(&x.to_js_string()),
    };
    if !n.is_finite() || n < 0.0 {
        return JsValue::Null;
    }
    JsValue::Number(n.trunc())
}

fn pick_text(next: Option<&JsValue>, prev: Option<&JsValue>) -> JsValue {
    match text_or_null(next) {
        JsValue::Null => text_or_null(prev),
        v => v,
    }
}

fn pick_int(next: Option<&JsValue>, prev: Option<&JsValue>) -> JsValue {
    match int_or_null(next) {
        JsValue::Null => int_or_null(prev),
        v => v,
    }
}

fn plain_obj(v: Option<&JsValue>) -> Option<&JsObject> {
    v.and_then(JsValue::as_object)
}

/// `normalizeGuestHardware(doc)`.
pub fn normalize_guest_hardware(doc: &JsValue) -> Option<JsObject> {
    let d = doc.as_object()?;
    let src = plain_obj(d.get("dmi"));
    let mut dmi = JsObject::new();
    for k in DMI_KEYS {
        let v = src
            .and_then(|s| s.get(k))
            .filter(|v| !v.is_null())
            .or_else(|| d.get(&format!("dmi_{k}")));
        dmi.set(k, text_or_null(v));
    }
    let mut o = JsObject::new();
    o.set("cpu_model", text_or_null(d.get("cpu_model")));
    o.set("cpu_cores", int_or_null(d.get("cpu_cores")));
    o.set("memory_bytes", int_or_null(d.get("memory_bytes")));
    o.set("root_disk", text_or_null(d.get("root_disk")));
    o.set("mac", text_or_null(d.get("mac")));
    o.set("dmi", dmi);
    o.set("shell", text_or_null(d.get("shell")));
    o.set("package_managers", text_or_null(d.get("package_managers")));
    o.set("runtimes", text_or_null(d.get("runtimes")));
    Some(o)
}

/// `parseGuestHardware(raw)`.
pub fn parse_guest_hardware(raw: &str) -> Option<JsObject> {
    let t = jsjson::js_trim(raw);
    if t.is_empty() {
        return None;
    }
    normalize_guest_hardware(&jsjson::parse(t).ok()?)
}

/// `mergeGuestHardware(prev, next, observedAt)`.
pub fn merge_guest_hardware(
    prev: Option<&JsValue>,
    next: &JsObject,
    observed_at: Option<&JsValue>,
) -> JsObject {
    let empty = JsObject::new();
    let p = plain_obj(prev).unwrap_or(&empty);
    let pd = plain_obj(p.get("dmi")).unwrap_or(&empty);
    let nd = plain_obj(next.get("dmi")).unwrap_or(&empty);
    let mut dmi = JsObject::new();
    for k in DMI_KEYS {
        dmi.set(k, pick_text(nd.get(k), pd.get(k)));
    }
    let mut o = JsObject::new();
    o.set(
        "cpu_model",
        pick_text(next.get("cpu_model"), p.get("cpu_model")),
    );
    o.set(
        "cpu_cores",
        pick_int(next.get("cpu_cores"), p.get("cpu_cores")),
    );
    o.set(
        "memory_bytes",
        pick_int(next.get("memory_bytes"), p.get("memory_bytes")),
    );
    o.set(
        "root_disk",
        pick_text(next.get("root_disk"), p.get("root_disk")),
    );
    o.set("mac", pick_text(next.get("mac"), p.get("mac")));
    o.set("dmi", dmi);
    for k in ["shell", "package_managers", "runtimes"] {
        o.set(k, pick_text(next.get(k), p.get(k)));
    }
    let obs = match pick_text(next.get("observed_at"), observed_at) {
        JsValue::Null => text_or_null(p.get("observed_at")),
        v => v,
    };
    o.set("observed_at", obs);
    o
}

fn stainless_arch(arch: &str) -> String {
    let a = arch.to_lowercase();
    match a.as_str() {
        "amd64" | "x86_64" | "x64" => "x64".into(),
        "arm64" | "aarch64" => "arm64".into(),
        "" => "x64".into(),
        _ => a,
    }
}

fn stainless_os(goos: &str) -> &'static str {
    match goos.to_lowercase().as_str() {
        "darwin" => "MacOS",
        "windows" => "Windows",
        _ => "Linux",
    }
}

/// `x || y || …` over JS values: the first truthy one (else the last).
fn or(vals: &[Option<&JsValue>]) -> JsValue {
    let mut last = JsValue::Null;
    for v in vals {
        match v {
            Some(x) if x.truthy() => return (*x).clone(),
            Some(x) => last = (*x).clone(),
            None => last = JsValue::Null,
        }
    }
    last
}

fn or_null(vals: &[Option<&JsValue>]) -> JsValue {
    match or(vals) {
        v if v.truthy() => v,
        _ => JsValue::Null,
    }
}

fn js_s(v: Option<&JsValue>) -> String {
    match v {
        None | Some(JsValue::Null) => String::new(),
        Some(x) if !x.truthy() => String::new(),
        Some(x) => x.to_js_string(),
    }
}

/// `isHostKernel(release)`: `/^(7\.0\.0-\d+-generic|.*\bhost\b)/i`.
pub fn is_host_kernel(release: &str) -> bool {
    let t = jsjson::js_trim(release).to_lowercase();
    if let Some(rest) = t.strip_prefix("7.0.0-") {
        let d: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if !d.is_empty() && rest[d.len()..].starts_with("-generic") {
            return true;
        }
    }
    let b = t.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    t.match_indices("host")
        .any(|(i, _)| (i == 0 || !word(b[i - 1])) && b.get(i + 4).is_none_or(|c| !word(*c)))
}

/// `mergeGuestFingerprint(prev, guest, { machineProfile })` (`now_iso` = `new Date().toISOString()`).
pub fn merge_guest_fingerprint(
    prev: &JsObject,
    guest: &JsObject,
    mp: Option<&JsObject>,
    now_iso: &str,
) -> JsObject {
    let g = |k: &str| guest.get(k);
    let p = |k: &str| prev.get(k);
    let m = |k: &str| mp.and_then(|m| m.get(k));
    let profile_os = or_null(&[m("os_family"), p("os_family")]);
    if profile_os.truthy() {
        let device = or(&[m("device_id"), p("device_id"), g("device_id")]);
        let device = if device.truthy() {
            device
        } else {
            JsValue::from("")
        };
        let machine = or_null(&[m("machine_id"), p("machine_id")]);
        let session = or(&[p("session_id"), g("session_id")]);
        let session = if session.truthy() {
            session
        } else {
            JsValue::from("")
        };
        let os = match or(&[m("stainless_os"), p("stainless_os")]) {
            v if v.truthy() => v,
            _ => stainless_os(&js_s(
                or(&[g("goos"), g("os"), p("stainless_os")]).as_some(),
            ))
            .into(),
        };
        let arch = match or(&[m("stainless_arch"), p("stainless_arch")]) {
            v if v.truthy() => v,
            _ => stainless_arch(&js_s(or(&[g("arch"), p("stainless_arch")]).as_some())).into(),
        };
        let hostname = or_null(&[m("hostname"), p("hostname"), g("hostname")]);
        let guest_host =
            if g("hostname").is_some_and(JsValue::truthy) && g("hostname") != Some(&hostname) {
                g("hostname").cloned().unwrap_or(JsValue::Null)
            } else {
                or_null(&[p("guest_hostname")])
            };
        let out_kernel = or_null(&[
            m("kernel_release"),
            p("kernel_release"),
            p("linux_kernel"),
            g("kernel_release"),
        ]);
        let guest_kernel = if g("kernel_release").is_some_and(JsValue::truthy)
            && g("kernel_release") != Some(&out_kernel)
        {
            g("kernel_release").cloned().unwrap_or(JsValue::Null)
        } else {
            or_null(&[p("guest_kernel_release")])
        };
        let mut n = prev.clone();
        n.set("device_id", device);
        if machine.truthy() {
            n.set("machine_id", machine);
        }
        n.set("session_id", session);
        n.set(
            "source",
            if p("source").and_then(JsValue::as_str) == Some("generated") {
                "generated"
            } else {
                "guest"
            },
        );
        n.set(
            "schema_version",
            or_some(g("schema_version"), GUEST_IDENTITY_SCHEMA),
        );
        n.set(
            "runtime_kind",
            or_null(&[g("runtime_kind"), p("runtime_kind")]),
        );
        n.set("os_family", profile_os.clone());
        n.set("platform", or_null(&[m("platform"), p("platform")]));
        n.set(
            "platform_raw",
            or(&[m("platform_raw"), p("platform_raw"), Some(&profile_os)]),
        );
        n.set("os_id", or_null(&[m("os_id"), p("os_id"), g("os_id")]));
        n.set(
            "os_pretty",
            or_null(&[m("os_pretty"), p("os_pretty"), g("os_pretty")]),
        );
        n.set("os_version", or_null(&[m("os_version"), p("os_version")]));
        n.set("arch", or(&[m("arch"), p("arch"), Some(&arch)]));
        n.set("hostname", hostname);
        n.set("guest_hostname", guest_host);
        n.set("kernel_release", out_kernel.clone());
        n.set("guest_kernel_release", guest_kernel);
        n.set("official_user_id", or_null(&[p("official_user_id")]));
        n.set(
            "guest_machine_id",
            or_null(&[p("guest_machine_id"), g("machine_id")]),
        );
        n.set(
            "timezone",
            or_null(&[p("timezone"), m("timezone"), g("timezone")]),
        );
        n.set("locale", or_null(&[p("locale"), m("locale"), g("locale")]));
        n.set(
            "worker_version",
            or_null(&[g("worker_version"), p("worker_version")]),
        );
        n.set("collected_at", or_some(g("collected_at"), now_iso));
        n.set("user_agent", or_null(&[p("user_agent")]));
        n.set("x_app", or_some(p("x_app"), "cli"));
        n.set("stainless_lang", STAINLESS_LANG);
        n.set("stainless_os", os);
        n.set("stainless_arch", arch);
        n.set("stainless_runtime", STAINLESS_RUNTIME);
        n.set("stainless_runtime_version", STAINLESS_RUNTIME_VERSION);
        n.set("stainless_package_version", STAINLESS_PACKAGE_VERSION);
        n.set("reset_at", or_null(&[p("reset_at")]));
        n.set("updated_at", now_iso);
        if profile_os.as_str() == Some("linux") {
            n.set(
                "linux_kernel",
                or(&[m("linux_kernel"), p("linux_kernel"), Some(&out_kernel)]),
            );
        } else {
            n.remove("linux_kernel");
        }
        n.remove("official_machine_id");
        if let Some(h) = plain_obj(p("hardware")) {
            n.set("hardware", h.clone());
        } else if let Some(h) = plain_obj(m("hardware")) {
            n.set("hardware", h.clone());
        }
        return n;
    }
    let official_machine = or_null(&[p("official_machine_id")]);
    let device = or(&[Some(&official_machine), p("device_id"), g("device_id")]);
    let device = if device.truthy() {
        device
    } else {
        JsValue::from("")
    };
    let session = or(&[p("session_id"), g("session_id")]);
    let session = if session.truthy() {
        session
    } else {
        JsValue::from("")
    };
    let arch = stainless_arch(&js_s(or(&[g("arch"), p("stainless_arch")]).as_some()));
    let os = stainless_os(&js_s(
        or(&[g("goos"), g("os"), p("stainless_os")]).as_some(),
    ));
    let keep_host =
        vm2_slot::identity::workstation::is_hostname(jsjson::js_trim(&js_s(p("hostname"))));
    let hostname = if keep_host {
        p("hostname").cloned().unwrap_or(JsValue::Null)
    } else {
        or_null(&[g("hostname"), p("hostname")])
    };
    let guest_host =
        if g("hostname").is_some_and(JsValue::truthy) && g("hostname") != Some(&hostname) {
            g("hostname").cloned().unwrap_or(JsValue::Null)
        } else {
            or_null(&[p("guest_hostname")])
        };
    let g_kernel = js_s(g("kernel_release"));
    let p_kernel = js_s(p("kernel_release"));
    let host_leak = is_host_kernel(&g_kernel);
    let out_kernel = if p("linux_kernel").is_some_and(JsValue::truthy) {
        p("linux_kernel").cloned().unwrap_or(JsValue::Null)
    } else if !host_leak && !g_kernel.is_empty() {
        g("kernel_release").cloned().unwrap_or(JsValue::Null)
    } else if !is_host_kernel(&p_kernel) && !p_kernel.is_empty() {
        p("kernel_release").cloned().unwrap_or(JsValue::Null)
    } else {
        or_null(&[g("kernel_release"), p("kernel_release")])
    };
    let guest_kernel = if !g_kernel.is_empty() && g("kernel_release") != Some(&out_kernel) {
        g("kernel_release").cloned().unwrap_or(JsValue::Null)
    } else {
        or_null(&[p("guest_kernel_release")])
    };
    let guest_machine = if p("guest_machine_id").is_some_and(JsValue::truthy) {
        p("guest_machine_id").cloned().unwrap_or(JsValue::Null)
    } else if g("machine_id").is_some_and(JsValue::truthy) {
        g("machine_id").cloned().unwrap_or(JsValue::Null)
    } else if p("machine_id").is_some_and(JsValue::truthy)
        && p("machine_id") != Some(&official_machine)
    {
        p("machine_id").cloned().unwrap_or(JsValue::Null)
    } else {
        JsValue::Null
    };
    let mut n = prev.clone();
    n.set("device_id", device);
    n.set("session_id", session);
    n.set(
        "source",
        if p("source").and_then(JsValue::as_str) == Some("generated") {
            "generated"
        } else {
            "guest"
        },
    );
    n.set(
        "schema_version",
        or_some(g("schema_version"), GUEST_IDENTITY_SCHEMA),
    );
    n.set(
        "runtime_kind",
        or_null(&[g("runtime_kind"), p("runtime_kind")]),
    );
    n.set("hostname", hostname);
    n.set("guest_hostname", guest_host);
    n.set("os_id", or_null(&[g("os_id"), p("os_id")]));
    n.set("os_pretty", or_null(&[g("os_pretty"), p("os_pretty")]));
    n.set("kernel_release", out_kernel);
    n.set("linux_kernel", or_null(&[p("linux_kernel")]));
    n.set("guest_kernel_release", guest_kernel);
    n.set(
        "official_machine_id",
        or_null(&[Some(&official_machine), p("official_machine_id")]),
    );
    n.set("official_user_id", or_null(&[p("official_user_id")]));
    n.set(
        "identity_source",
        if official_machine.truthy() {
            JsValue::from("official-cc-init")
        } else {
            or_null(&[p("identity_source")])
        },
    );
    n.set(
        "guest_machine_id",
        or_null(&[Some(&guest_machine), p("guest_machine_id")]),
    );
    n.set("timezone", or_null(&[p("timezone"), g("timezone")]));
    n.set("locale", or_null(&[p("locale"), g("locale")]));
    n.set(
        "worker_version",
        or_null(&[g("worker_version"), p("worker_version")]),
    );
    n.set("collected_at", or_some(g("collected_at"), now_iso));
    n.set("user_agent", or_null(&[p("user_agent")]));
    n.set("x_app", or_some(p("x_app"), "cli"));
    n.set("stainless_lang", STAINLESS_LANG);
    n.set("stainless_os", os);
    n.set("stainless_arch", arch);
    n.set("stainless_runtime", STAINLESS_RUNTIME);
    n.set("stainless_runtime_version", STAINLESS_RUNTIME_VERSION);
    n.set("stainless_package_version", STAINLESS_PACKAGE_VERSION);
    n.set("reset_at", or_null(&[p("reset_at")]));
    n.set("updated_at", now_iso);
    if let Some(gh) = g("hardware")
        .filter(|h| !h.is_null())
        .and_then(normalize_guest_hardware)
    {
        let mut next = gh;
        next.set(
            "observed_at",
            g("hardware")
                .and_then(|h| h.get("observed_at"))
                .cloned()
                .unwrap_or(JsValue::Null),
        );
        n.set(
            "hardware",
            merge_guest_hardware(p("hardware"), &next, g("collected_at")),
        );
    }
    if official_machine.truthy() {
        n.remove("machine_id");
    }
    n
}

fn or_some(v: Option<&JsValue>, dflt: &str) -> JsValue {
    match v {
        Some(x) if x.truthy() => x.clone(),
        _ => dflt.into(),
    }
}

trait AsSome {
    fn as_some(&self) -> Option<&JsValue>;
}
impl AsSome for JsValue {
    fn as_some(&self) -> Option<&JsValue> {
        Some(self)
    }
}

/// `readGuestIdentity` → the `{ ok, status, body }` answer from the guest script's stdout (NUL
/// separated, 11 fields with an empty tail). `collected_at` = `now_iso`.
pub fn guest_identity_answer(stdout: &str, runtime_kind: &str, now_iso: &str) -> Value {
    let fields: Vec<&str> = stdout.split('\0').collect();
    let bad = fields.last() != Some(&"")
        || fields.len() != 11
        || fields[0].is_empty()
        || fields[3].is_empty()
        || fields[4].is_empty();
    if bad {
        return serde_json::json!({ "ok": false, "status": 502, "body": { "error": { "code": "guest_identity_invalid", "message": "Guest returned incomplete identity data" } } });
    }
    let mut id = JsObject::new();
    id.set("schema_version", "1");
    id.set("runtime_kind", runtime_kind);
    id.set("hostname", fields[0]);
    id.set("os_id", fields[1]);
    id.set("os_pretty", fields[2]);
    id.set("os_version", fields[9]);
    id.set("kernel_release", fields[3]);
    id.set("arch", fields[4]);
    id.set("machine_id", fields[5]);
    id.set("timezone", fields[6]);
    // The slot env carries a guest-safe `C.UTF-8` (`vm2_slot::kind::guest_safe_locale`) where the
    // image lacks the slot's locale: that is the glibc fallback, not the slot's language tag.
    let locale = match fields[7]
        .to_ascii_lowercase()
        .replace(['-', '_'], "")
        .as_str()
    {
        "c" | "posix" | "c.utf8" => "",
        _ => fields[7],
    };
    id.set("locale", locale);
    id.set("goos", "linux");
    id.set("collected_at", now_iso);
    if let Some(mut hw) = parse_guest_hardware(fields[8]) {
        hw.set("observed_at", now_iso);
        id.set("hardware", hw);
    }
    serde_json::json!({ "ok": true, "status": 200, "body": { "identity": to_serde(&JsValue::Object(id)) } })
}

/// What `collectSlotIdentity` needs from the host.
pub trait IdentityHost: Send + Sync {
    /// `readGuestIdentity(slotExec(projectRoot, vm), '/internal/identity', { timeoutMs })` →
    /// `{ ok, status, body }`.
    fn read_guest<'a>(&'a self, vm: &'a Value, timeout_ms: u64) -> BoxFut<'a, Value>;
    /// `syncNativeTelemetry(current, projectRoot)` → `{ wrote, supported, enabled, changed?, error? }`
    /// (`Err` = it threw).
    fn sync_telemetry(&self, vm: &Value) -> Result<Value, String>;
    /// `slotHost(current).syncRun(current, slotDir)` (node slots push `run/`; local: nothing).
    fn sync_run<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Result<(), String>>;
    fn now_iso(&self) -> String;
}

fn read_json(path: &Path) -> Option<JsObject> {
    jsjson::parse(&std::fs::read_to_string(path).ok()?)
        .ok()?
        .as_object()
        .cloned()
}

/// `atomicWriteJson(file, obj, { mode })`: pretty JSON, tmp + rename.
fn atomic_write_json(file: &Path, v: &JsValue, mode: Option<u32>) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = file.parent().unwrap_or(Path::new("."));
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        vm2_slot::util::random_hex(4)?
    ));
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    if let Some(m) = mode {
        o.mode(m);
    }
    {
        use std::io::Write as _;
        let mut f = o.open(&tmp)?;
        f.write_all(jsjson::stringify_pretty(v).as_bytes())?;
    }
    std::fs::rename(&tmp, file).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// `applyOfficialFingerprintToVm(vmPath, homeDir)` → `{ wrote, official, leftover, replaced_device? }`.
pub fn apply_official_fingerprint_to_vm(vm_path: &Path, home: &Path, now_iso: &str) -> Value {
    let official = vm2_slot::official_cc::read_official_identity(home);
    let has_official = official.get("machine_id").is_some_and(JsValue::truthy)
        || official.get("user_id").is_some_and(JsValue::truthy);
    // discardLeftoverClaudeJson: reports a conflict, never removes.
    let nested = read_json(&home.join(".claude").join(".claude.json"));
    let leftover = match nested {
        None if !home.join(".claude").join(".claude.json").exists() => {
            serde_json::json!({ "removed": false, "conflict": false })
        }
        doc => {
            let doc = doc.unwrap_or_default();
            let canon = read_json(&home.join(".claude.json")).unwrap_or_default();
            let diff = |k: &str| {
                canon.get(k).is_some_and(JsValue::truthy)
                    && doc.get(k).is_some_and(JsValue::truthy)
                    && canon.get(k) != doc.get(k)
            };
            serde_json::json!({ "removed": false, "conflict": diff("machineID") || diff("userID") })
        }
    };
    // Node runs the read → reconcile → write below in one synchronous block; here the record lock
    // spans it (SLOTRISK), so no other vm.json writer lands between the read and the write.
    let vm_key = vm_path.to_string_lossy().into_owned();
    vm2_slot::vm_file::with_record_lock(&vm_key, || {
        apply_official_fingerprint_locked(vm_path, home, now_iso, &official, has_official, leftover)
    })
}

fn apply_official_fingerprint_locked(
    vm_path: &Path,
    home: &Path,
    now_iso: &str,
    official: &JsObject,
    has_official: bool,
    leftover: Value,
) -> Value {
    let Some(mut vm) = vm_path.exists().then(|| read_json(vm_path)).flatten() else {
        return serde_json::json!({ "wrote": false, "official": has_official, "leftover": leftover });
    };
    let prev = vm
        .get("fingerprint")
        .and_then(JsValue::as_object)
        .cloned()
        .unwrap_or_default();
    let mp = vm
        .get("machine_profile")
        .and_then(JsValue::as_object)
        .filter(|m| m.get("device_id").is_some_and(JsValue::truthy))
        .cloned();
    let next = if mp.is_some() || has_official {
        vm2_slot::official_cc::reconcile_fingerprint(&prev, official, mp.as_ref(), now_iso)
    } else {
        prev.clone()
    };
    let ident_path = home.join(".claude").join("kin-identity.json");
    let target = mp
        .as_ref()
        .and_then(|m| m.get("device_id"))
        .or_else(|| official.get("machine_id"))
        .filter(|v| v.truthy())
        .cloned();
    let mut identity_wrote = false;
    if let (true, Some(t)) = (ident_path.exists(), target.clone()) {
        if let Some(mut ident) = read_json(&ident_path) {
            if ident.get("device_id") != Some(&t) {
                ident.set("device_id", t);
                match &mp {
                    Some(m) => ident.set(
                        "user_id",
                        m.get("device_id").cloned().unwrap_or(JsValue::Null),
                    ),
                    None => {
                        if let Some(u) = official.get("user_id").filter(|v| v.truthy()) {
                            ident.set("user_id", u.clone());
                        }
                        ident.set("source", "official-cc-init");
                    }
                }
                if let Some(a) = official.get("account_uuid").filter(|v| v.truthy()) {
                    ident.set("account_uuid", a.clone());
                }
                ident.set("written_at", now_iso);
                identity_wrote =
                    atomic_write_json(&ident_path, &JsValue::Object(ident), None).is_ok();
            }
        }
    }
    let pick = |o: &JsObject| {
        let mut x = JsObject::new();
        for k in [
            "device_id",
            "official_machine_id",
            "official_user_id",
            "machine_id",
            "identity_source",
        ] {
            if let Some(v) = o.get(k) {
                x.set(k, v.clone());
            }
        }
        jsjson::stringify(&JsValue::Object(x))
    };
    let changed = pick(&prev) != pick(&next);
    if !changed && !identity_wrote {
        return serde_json::json!({ "wrote": false, "official": has_official, "leftover": leftover });
    }
    if changed {
        vm.set("fingerprint", next);
        vm.set("updated_at", now_iso);
        // Inside the caller's record lock (re-entrant); never moves the exit (SLOTRISK).
        let _ =
            vm2_slot::vm_file::write_record_keep_exit(&vm_path.to_string_lossy(), &vm, Some(0o600));
    }
    let replaced = target.is_some()
        && prev.get("device_id").is_some_and(JsValue::truthy)
        && prev.get("device_id") != target.as_ref();
    serde_json::json!({ "wrote": true, "official": has_official, "leftover": leftover, "replaced_device": replaced })
}

fn kind_of(vm: &JsValue) -> &'static str {
    match vm2_slot::kind::runtime_kind(vm) {
        vm2_slot::kind::RuntimeKind::Kvm => "kvm",
        vm2_slot::kind::RuntimeKind::Host => "host",
        vm2_slot::kind::RuntimeKind::Docker => "docker",
    }
}

fn cut300(s: &str) -> String {
    let u: Vec<u16> = s.encode_utf16().take(300).collect();
    String::from_utf16_lossy(&u)
}

/// `collectSlotIdentity(projectRoot, vm, { timeoutMs })`.
pub async fn collect_slot_identity(
    project_root: &Path,
    vm: &Value,
    host: &dyn IdentityHost,
    timeout_ms: Option<u64>,
) -> Value {
    let js = from_serde(vm);
    let Some(id) = js
        .get("id")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
    else {
        return serde_json::json!({ "ok": false, "error": "vm required" });
    };
    let kvm = vm2_slot::kind::is_kvm_runtime(&js);
    let ms = timeout_ms.unwrap_or(if kvm { 20_000 } else { 5_000 });
    let res = host.read_guest(vm, ms).await;
    if res.get("ok") != Some(&Value::Bool(true)) {
        let err = res.get("body").and_then(|b| b.get("error"));
        let message = err
            .and_then(|e| e.get("message"))
            .filter(|m| !m.is_null() && m.as_str() != Some(""))
            .or(err.filter(|e| !e.is_null() && e.as_str() != Some("")))
            .map(|m| match m {
                Value::String(s) => s.clone(),
                o => to_js_text(o),
            })
            .unwrap_or_else(|| {
                format!(
                    "identity status {}",
                    res.get("status").and_then(Value::as_f64).unwrap_or(0.0)
                )
            });
        let code = if res.get("status").and_then(Value::as_f64) == Some(404.0) {
            "worker_identity_unsupported".to_owned()
        } else {
            err.and_then(|e| e.get("code"))
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .unwrap_or("worker_identity_failed")
                .to_owned()
        };
        return serde_json::json!({ "ok": false, "id": id, "error": cut300(&message), "code": code });
    }
    let body = res.get("body").cloned().unwrap_or(Value::Null);
    let guest_v = match body.get("identity") {
        Some(i @ Value::Object(_)) => i.clone(),
        _ => body,
    };
    let mut guest = from_serde(&guest_v)
        .as_object()
        .cloned()
        .unwrap_or_default();
    let vm_path = project_root.join("vms").join(format!("{id}.json"));
    let now = host.now_iso();
    // Node reads vm.json after the guest answered and writes it in the same synchronous block;
    // the record lock spans that read → merge → write here (SLOTRISK).
    let vm_key = vm_path.to_string_lossy().into_owned();
    let merged = vm2_slot::vm_file::with_record_lock(&vm_key, || {
        let mut current = read_json(&vm_path).ok_or_else(|| "vm.json unreadable".to_owned())?;
        merge_guest_identity(&mut current, &mut guest, &now);
        vm2_slot::vm_file::write_record_keep_exit(&vm_key, &current, Some(0o600))
            .map_err(|e| e.to_string())?;
        Ok::<_, String>(current)
    });
    let mut current = match merged {
        Ok(c) => c,
        Err(e) => return serde_json::json!({ "ok": false, "id": id, "error": e }),
    };
    let home = project_root.join("vms").join(&id).join("cli-home");
    let _ = apply_official_fingerprint_to_vm(&vm_path, &home, &now);
    if let Some(c) = read_json(&vm_path) {
        current = c;
    }
    let cur = to_serde(&JsValue::Object(current.clone()));
    let fp = cur.get("fingerprint").cloned().unwrap_or(Value::Null);
    let kind = cur
        .get("runtime")
        .and_then(|r| r.get("type"))
        .cloned()
        .unwrap_or(Value::Null);
    let telemetry = host.sync_telemetry(&cur).and_then(|t| {
        if t.get("wrote") == Some(&Value::Bool(true)) {
            futures_block(host.sync_run(&cur))?;
        }
        Ok(t)
    });
    match telemetry {
        Ok(t) => {
            serde_json::json!({ "ok": true, "id": id, "fingerprint": fp, "runtime_kind": kind, "telemetry_sync": t })
        }
        Err(e) => {
            serde_json::json!({ "ok": false, "id": id, "fingerprint": fp, "runtime_kind": kind,
            "error": format!("telemetry sync failed: {}", cut300(&e)), "code": "telemetry_sync_failed" })
        }
    }
}

/// The record half of `collectSlotIdentity`: the guest answer merged into `fingerprint` and
/// `runtime` (`updated_at` stamped). Runs under the record lock on the record as on disk.
fn merge_guest_identity(current: &mut JsObject, guest: &mut JsObject, now: &str) {
    let cur_v = JsValue::Object(current.clone());
    if !guest.get("runtime_kind").is_some_and(JsValue::truthy) {
        guest.set("runtime_kind", kind_of(&cur_v));
    }
    let prev_fp = current
        .get("fingerprint")
        .and_then(JsValue::as_object)
        .cloned()
        .unwrap_or_default();
    let mp = current
        .get("machine_profile")
        .and_then(JsValue::as_object)
        .cloned();
    let fp = merge_guest_fingerprint(&prev_fp, guest, mp.as_ref(), now);
    let mut rt = current
        .get("runtime")
        .and_then(JsValue::as_object)
        .cloned()
        .unwrap_or_default();
    rt.set("type", kind_of(&cur_v));
    rt.set(
        "guest_hostname",
        or(&[fp.get("guest_hostname"), fp.get("hostname")]),
    );
    rt.set(
        "guest_os",
        fp.get("os_pretty").cloned().unwrap_or(JsValue::Null),
    );
    rt.set("guest_os_version", or_null(&[guest.get("os_version")]));
    rt.set("guest_platform", or_null(&[guest.get("goos")]));
    rt.set("guest_arch", or_null(&[guest.get("arch")]));
    rt.set(
        "guest_kernel",
        or(&[fp.get("guest_kernel_release"), fp.get("kernel_release")]),
    );
    rt.set(
        "identity_collected_at",
        fp.get("collected_at").cloned().unwrap_or(JsValue::Null),
    );
    current.set("fingerprint", fp);
    current.set("runtime", rt);
    current.set("updated_at", now);
}

fn futures_block<T>(f: BoxFut<'_, Result<T, String>>) -> Result<T, String> {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(f))
}

fn to_js_text(v: &Value) -> String {
    jsjson::stringify(&from_serde(v))
}

/// The slot dir's `cli-home` (for callers).
pub fn cli_home(project_root: &Path, id: &str) -> String {
    jspath::join(&[&project_root.to_string_lossy(), "vms", id, "cli-home"])
}

#[cfg(test)]
mod guest_locale_tests {
    use super::*;

    fn answer(locale: &str) -> Value {
        let stdout = [
            "h",
            "debian",
            "Debian 12",
            "6.1",
            "x86_64",
            "mid",
            "UTC",
            locale,
            "",
            "12",
            "",
        ]
        .join("\0");
        guest_identity_answer(&stdout, "docker", "2026-01-01T00:00:00.000Z")
    }

    /// The guest-safe `C.UTF-8` in the slot env never comes back as the slot's locale tag.
    #[test]
    fn guest_identity_answer_drops_the_c_locale_fallback() {
        for l in ["C.UTF-8", "C.utf8", "C", "POSIX"] {
            let a = answer(l);
            assert_eq!(a["ok"], true, "{a}");
            assert_eq!(a["body"]["identity"]["locale"], "", "{l}: {a}");
        }
        assert_eq!(
            answer("en_US.UTF-8")["body"]["identity"]["locale"],
            "en_US.UTF-8"
        );
    }
}
