//! Slot kind, runtime kind, KVM mode and slot OS user — ports of
//! `vm/vm-kind.mjs`, `vm/runtime-kind.mjs`, the mode resolvers of
//! `vm/custom-os-runtime.mjs:46-114,285-295` and `vm/slot-identity.mjs`.

use crate::env::SlotEnv;
use crate::jscompat_local::json::{JsObject, JsValue, js_trim};

/// Container role label (`kin.vm.role`) for legacy Docker Codex slots (`vm/vm-runtime.mjs:742`).
pub const CODEX_SLOT_ROLE: &str = "codex";

/// `String(v || '')`: falsy → `""`, otherwise `String(v)`.
pub fn str_or_empty(v: Option<&JsValue>) -> String {
    match v {
        Some(v) if v.truthy() => v.to_js_string(),
        _ => String::new(),
    }
}

/// `String(v || '').trim()`.
pub fn trimmed(v: Option<&JsValue>) -> String {
    js_trim(&str_or_empty(v)).to_string()
}

fn label_of(vm: &JsValue, key: &str) -> String {
    trimmed(vm.get(key)).to_lowercase()
}

fn is_codex_label(v: &str) -> bool {
    matches!(
        v,
        "openai" | "codex" | "codex_vm" | "openai_oauth" | "gpt" | "chatgpt"
    )
}

fn is_claude_label(v: &str) -> bool {
    matches!(v, "anthropic" | "claude" | "claude_vm")
}

/// Credential platform of a slot record (`normalizeVmKind(vm).platform`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmKind {
    Claude,
    Codex,
}

impl VmKind {
    pub fn platform(self) -> &'static str {
        match self {
            VmKind::Claude => "anthropic",
            VmKind::Codex => "openai",
        }
    }

    pub fn family(self) -> &'static str {
        match self {
            VmKind::Claude => "claude",
            VmKind::Codex => "codex",
        }
    }
}

/// `normalizeVmKind(vm)`.
pub fn normalize_vm_kind(vm: &JsValue) -> VmKind {
    let platform = label_of(vm, "platform");
    let family = label_of(vm, "family");
    let mut kind = label_of(vm, "kind");
    if kind.is_empty() {
        kind = label_of(vm, "credential_kind");
    }
    if kind.is_empty() {
        kind = label_of(vm, "node_type");
    }
    if is_codex_label(&platform) || is_codex_label(&family) || is_codex_label(&kind) {
        return VmKind::Codex;
    }
    if is_claude_label(&platform) || is_claude_label(&family) || is_claude_label(&kind) {
        return VmKind::Claude;
    }
    if vm.get("codex_kernel") == Some(&JsValue::Bool(true))
        || (matches!(
            vm.get("codex"),
            Some(JsValue::Object(_) | JsValue::Array(_))
        ) && !vm.get("claude").is_some_and(JsValue::truthy))
    {
        return VmKind::Codex;
    }
    if label_of(vm, "inference_engine") == "codex" {
        return VmKind::Codex;
    }
    if trimmed(vm.get("runtime").and_then(|r| r.get("codex_kernel"))) == "1" {
        return VmKind::Codex;
    }
    VmKind::Claude
}

pub fn is_codex_vm(vm: &JsValue) -> bool {
    normalize_vm_kind(vm) == VmKind::Codex
}

/// `stampVmKind(vm, input = vm)` (`vm/vm-kind.mjs:61-75`).
pub fn stamp_vm_kind(vm: &mut JsObject, input: &JsValue) -> VmKind {
    let kind = normalize_vm_kind(input);
    vm.set("platform", kind.platform());
    vm.set("family", kind.family());
    match kind {
        VmKind::Codex => {
            vm.set("codex_kernel", true);
            if !matches!(vm.get("codex"), Some(JsValue::Object(_))) {
                vm.set("codex", JsObject::new());
            }
            vm.remove("claude");
        }
        VmKind::Claude => {
            if !matches!(vm.get("claude"), Some(JsValue::Object(_))) {
                vm.set("claude", JsObject::new());
            }
            vm.remove("codex");
            vm.remove("codex_kernel");
        }
    }
    kind
}

/// Slot hypervisor kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeKind {
    Docker,
    Kvm,
    Host,
}

impl RuntimeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RuntimeKind::Docker => "docker",
            RuntimeKind::Kvm => "kvm",
            RuntimeKind::Host => "host",
        }
    }
}

/// `normalizeRuntimeType(raw, fallback)`.
pub fn normalize_runtime_type(raw: &str) -> Option<RuntimeKind> {
    let s = js_trim(raw).to_lowercase();
    match s.as_str() {
        "kvm" | "qemu" | "libvirt" => Some(RuntimeKind::Kvm),
        "host" | "host-kernel" => Some(RuntimeKind::Host),
        "docker" => Some(RuntimeKind::Docker),
        _ => None,
    }
}

/// `runtimeKind(vm)`: `runtime.type || runtime_type`, default docker.
pub fn runtime_kind(vm: &JsValue) -> RuntimeKind {
    let mut raw = str_or_empty(vm.get("runtime").and_then(|r| r.get("type")));
    if raw.is_empty() {
        raw = str_or_empty(vm.get("runtime_type"));
    }
    normalize_runtime_type(&raw).unwrap_or(RuntimeKind::Docker)
}

pub fn is_kvm_runtime(vm: &JsValue) -> bool {
    runtime_kind(vm) == RuntimeKind::Kvm
}

pub fn is_host_runtime(vm: &JsValue) -> bool {
    runtime_kind(vm) == RuntimeKind::Host
}

pub fn is_host_codex_slot(vm: &JsValue) -> bool {
    is_codex_vm(vm) && is_host_runtime(vm)
}

/// `usesHostCodexRuntime(vm, { env })` (`vm/runtime-kind.mjs:44-49`).
/// Host-first Codex execution: all Codex slots run on the host Rust Codex kernel
/// without requiring a Docker/KVM container unless `KIN_CODEX_REQUIRE_VM=1` opts
/// legacy `docker`/`kvm` Codex slots back into container checks.
pub fn uses_host_codex_runtime(vm: &JsValue, env: &SlotEnv) -> bool {
    if !is_codex_vm(vm) {
        return false;
    }
    if is_host_runtime(vm) {
        return true;
    }
    env.trimmed("KIN_CODEX_REQUIRE_VM") != "1"
}

pub const CUSTOM_OS_DEFAULT_KERNEL: &str = "crag-debian13";
pub const CUSTOM_OS_DEBIAN13_KERNEL: &str = "debian-13";
pub const KVM_MODE_LEGACY: &str = "legacy";
pub const KVM_MODE_CUSTOM_EROFS: &str = "custom-erofs";

/// Per-call overrides the Node launchers pass to the mode resolvers
/// (`{ mode, kvmMode, runtimeMode, customOsRuntimeMode, kernel }`). `None` means
/// the key is absent (`??` falls through), and the env is consulted last.
#[derive(Clone, Debug, Default)]
pub struct ModeOpts {
    pub mode: Option<String>,
    pub kvm_mode: Option<String>,
    pub runtime_mode: Option<String>,
    pub custom_os_runtime_mode: Option<String>,
    pub kernel: Option<String>,
}

pub fn is_crag_debian13_kernel(kernel: &str) -> bool {
    let v = js_trim(kernel).to_lowercase();
    v == CUSTOM_OS_DEFAULT_KERNEL || v == CUSTOM_OS_DEBIAN13_KERNEL
}

/// The glibc locale a Linux guest of `kernel` can actually load for the slot's
/// `locale` (`vm.locale` stays the identity / persona language tag). Only the
/// `crag-debian13` image compiles `en_US.UTF-8`; the other catalog images ship
/// `C.UTF-8` alone, so any other value set as `LANG` / `LC_ALL` makes
/// `/bin/bash` print `setlocale: LC_ALL: cannot change locale` on every start.
pub fn guest_safe_locale(kernel: &str, locale: &str) -> String {
    let l = js_trim(locale);
    let norm = l.to_lowercase().replace(['-', '_'], "");
    match norm.as_str() {
        "c" | "posix" | "c.utf8" => l.to_string(),
        "enus.utf8" if is_crag_debian13_kernel(kernel) => l.to_string(),
        _ => "C.UTF-8".to_string(),
    }
}

/// `normalizeKvmMode`.
pub fn normalize_kvm_mode(raw: &str) -> &'static str {
    let v = js_trim(raw).to_lowercase().replace('_', "-");
    match v.as_str() {
        "custom-erofs" | "erofs" | "custom-os" => KVM_MODE_CUSTOM_EROFS,
        "legacy" | "qcow2" => KVM_MODE_LEGACY,
        _ => "",
    }
}

/// `normalizeCustomOsRuntimeMode`.
pub fn normalize_custom_os_runtime_mode(raw: &str) -> &'static str {
    let v = js_trim(raw).to_lowercase().replace('_', "-");
    match v.as_str() {
        "" => "",
        "custom-os" | "debian-13" | "debian13" | "crag-debian13" | "baked" => "custom-os",
        "legacy" => "legacy",
        _ => "",
    }
}

fn explicit_custom_os_runtime_mode(opts: &ModeOpts, env: &SlotEnv) -> &'static str {
    let raw = opts
        .runtime_mode
        .clone()
        .or_else(|| opts.custom_os_runtime_mode.clone())
        .or_else(|| env.get("KIN_OS_RUNTIME_MODE").map(str::to_string))
        .unwrap_or_default();
    normalize_custom_os_runtime_mode(&raw)
}

/// `resolveKvmMode({ ...opts, vm })`.
pub fn resolve_kvm_mode(vm: &JsValue, opts: &ModeOpts, env: &SlotEnv) -> &'static str {
    let explicit_raw = opts
        .mode
        .clone()
        .or_else(|| opts.kvm_mode.clone())
        .or_else(|| env.get("KIN_KVM_MODE").map(str::to_string))
        .unwrap_or_default();
    let explicit = normalize_kvm_mode(&explicit_raw);
    if !explicit.is_empty() {
        return explicit;
    }
    match explicit_custom_os_runtime_mode(opts, env) {
        "legacy" => return KVM_MODE_LEGACY,
        "custom-os" => return KVM_MODE_CUSTOM_EROFS,
        _ => {}
    }
    let kernel = opts
        .kernel
        .clone()
        .unwrap_or_else(|| str_or_empty(vm.get("kernel")));
    if is_crag_debian13_kernel(&kernel) {
        KVM_MODE_CUSTOM_EROFS
    } else {
        KVM_MODE_LEGACY
    }
}

pub fn is_custom_kvm_mode(vm: &JsValue, opts: &ModeOpts, env: &SlotEnv) -> bool {
    resolve_kvm_mode(vm, opts, env) == KVM_MODE_CUSTOM_EROFS
}

/// `isCustomOsSlot(vm, options)`.
pub fn is_custom_os_slot(vm: &JsValue, opts: &ModeOpts, env: &SlotEnv) -> bool {
    match explicit_custom_os_runtime_mode(opts, env) {
        "legacy" => return false,
        "custom-os" => return true,
        _ => {}
    }
    let kernel = opts
        .kernel
        .clone()
        .unwrap_or_else(|| str_or_empty(vm.get("kernel")));
    if is_crag_debian13_kernel(&kernel) {
        return true;
    }
    let runtime = vm.get("runtime");
    if let Some(rm) = runtime.and_then(|r| r.get("runtime_mode")) {
        // `vm.runtime.runtime_mode !== undefined` (null counts as present)
        return normalize_custom_os_runtime_mode(&str_or_empty(Some(rm))) == "custom-os";
    }
    runtime.and_then(|r| r.get("custom_os")) == Some(&JsValue::Bool(true))
        || runtime.and_then(|r| r.get("shared_store")) == Some(&JsValue::Bool(true))
        || vm.get("shared_store") == Some(&JsValue::Bool(true))
}

pub const DEFAULT_SLOT_USER: &str = "kincli";
pub const DEFAULT_SLOT_HOME: &str = "/home/kincli";

const RESERVED_SLOT_USERNAMES: &[&str] = &[
    "root",
    "daemon",
    "bin",
    "sys",
    "sync",
    "games",
    "man",
    "lp",
    "mail",
    "news",
    "uucp",
    "proxy",
    "www-data",
    "backup",
    "list",
    "irc",
    "_apt",
    "apt",
    "nobody",
    "nogroup",
    "systemd",
    "systemd-network",
    "systemd-resolve",
    "systemd-timesync",
    "systemd-journal",
    "messagebus",
    "sshd",
    "ssh",
    "tss",
    "polkitd",
    "chrony",
    "ntp",
    "postfix",
    "docker",
    "kvm",
    "libvirt",
    "qemu",
    "ubuntu",
    "debian",
    "fedora",
    "arch",
    "alpine",
    "centos",
    "sudo",
    "wheel",
    "staff",
    "adm",
    "shadow",
    "tty",
    "disk",
    "audio",
    "video",
    "plugdev",
    "netdev",
    "users",
    "kin",
    "kincli",
    "kinslot",
    "vm2api",
    "crag",
    "claude",
    "anthropic",
    "admin",
    "administrator",
    "user",
    "guest",
    "test",
    "tester",
    "demo",
    "default",
    "operator",
    "service",
    "sandbox",
    "container",
    "worker",
    "bot",
    "agent",
    "dev",
    "devbox",
];

/// `isValidSlotUsername`.
pub fn is_valid_slot_username(name: &JsValue) -> bool {
    let Some(name) = name.as_str() else {
        return false;
    };
    if js_trim(name) != name {
        return false;
    }
    let b = name.as_bytes();
    if !(3..=16).contains(&b.len())
        || !b[0].is_ascii_lowercase()
        || !b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
    {
        return false;
    }
    if name.ends_with('-')
        || name.ends_with('_')
        || name.contains("--")
        || name.starts_with("systemd-")
    {
        return false;
    }
    !RESERVED_SLOT_USERNAMES.contains(&name)
}

/// `slotUser(vm, mode)`.
///
/// Legacy 9p KVM slots created before persona-user support omit `fingerprint.kvm_custom_user`
/// and stay on `kincli` so existing guest overlays keep mounting `/home/kincli`; newly created
/// Legacy 9p KVM slots carry `fingerprint.kvm_custom_user = true` and adopt their `kin-computer`
/// persona username.
pub fn slot_user(vm: &JsValue, opts: &ModeOpts, env: &SlotEnv) -> String {
    if is_kvm_runtime(vm) && !is_custom_kvm_mode(vm, opts, env) {
        let legacy_custom_user = vm.get("fingerprint").and_then(|f| f.get("kvm_custom_user"))
            == Some(&JsValue::Bool(true));
        if !legacy_custom_user {
            return DEFAULT_SLOT_USER.into();
        }
    }
    match vm.get("fingerprint").and_then(|f| f.get("username")) {
        Some(raw) if is_valid_slot_username(raw) => {
            raw.as_str().unwrap_or(DEFAULT_SLOT_USER).to_string()
        }
        _ => DEFAULT_SLOT_USER.into(),
    }
}

/// A new fingerprint for a slot whose guest is kept: the runner's `KIN_SLOT_USER` was fixed when
/// it was created, so a legacy `kincli` guest must not be marked as a persona-user one.
pub fn keep_guest_user(prev: &JsObject, generated: &mut JsObject) {
    let custom = prev
        .get("fingerprint")
        .and_then(|f| f.get("kvm_custom_user"))
        == Some(&JsValue::Bool(true));
    if !custom {
        generated.remove("kvm_custom_user");
    }
}

pub fn slot_home(vm: &JsValue, opts: &ModeOpts, env: &SlotEnv) -> String {
    format!("/home/{}", slot_user(vm, opts, env))
}

pub fn slot_claude_dir(vm: &JsValue, opts: &ModeOpts, env: &SlotEnv) -> String {
    format!("{}/.claude", slot_home(vm, opts, env))
}

fn positive_uid_gid(v: Option<&JsValue>) -> Option<u32> {
    match v? {
        JsValue::Number(n) => {
            (n.fract() == 0.0 && *n > 0.0 && *n <= f64::from(0x7fff_ffffu32)).then_some(*n as u32)
        }
        JsValue::String(s) => {
            let t = js_trim(s);
            if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let n: f64 = t.parse().ok()?;
            (n > 0.0 && n <= f64::from(0x7fff_ffffu32)).then_some(n as u32)
        }
        _ => None,
    }
}

/// `slotGuestUidGid(vm, mode)`: explicit fingerprint ids, else kincli 999:987, custom 1000:1000.
pub fn slot_guest_uid_gid(vm: &JsValue, opts: &ModeOpts, env: &SlotEnv) -> (u32, u32) {
    let fp = vm.get("fingerprint");
    let uid = positive_uid_gid(fp.and_then(|f| f.get("guest_uid")));
    let gid = positive_uid_gid(fp.and_then(|f| f.get("guest_gid")));
    if let (Some(u), Some(g)) = (uid, gid) {
        return (u, g);
    }
    if slot_user(vm, opts, env) == DEFAULT_SLOT_USER {
        (999, 987)
    } else {
        (1000, 1000)
    }
}

#[cfg(test)]
mod slot_user_tests {
    use super::*;

    #[test]
    fn guest_safe_locale_keeps_only_locales_the_guest_image_compiles() {
        for k in ["ubuntu-24.04", "debian-12", "archlinux", "fedora-41", ""] {
            assert_eq!(guest_safe_locale(k, "en_US.UTF-8"), "C.UTF-8", "{k}");
            assert_eq!(guest_safe_locale(k, "zh_CN.UTF-8"), "C.UTF-8", "{k}");
            assert_eq!(guest_safe_locale(k, "C.UTF-8"), "C.UTF-8", "{k}");
            assert_eq!(guest_safe_locale(k, "C.utf8"), "C.utf8", "{k}");
            assert_eq!(guest_safe_locale(k, "POSIX"), "POSIX", "{k}");
        }
        for k in ["crag-debian13", "debian-13"] {
            assert_eq!(guest_safe_locale(k, "en_US.UTF-8"), "en_US.UTF-8", "{k}");
            assert_eq!(guest_safe_locale(k, "en_US.utf8"), "en_US.utf8", "{k}");
            assert_eq!(guest_safe_locale(k, "ja_JP.UTF-8"), "C.UTF-8", "{k}");
            assert_eq!(guest_safe_locale(k, "zh_CN.UTF-8"), "C.UTF-8", "{k}");
        }
    }

    #[test]
    fn slot_user_preserves_legacy_kincli_and_enables_new_kvm_custom_user() {
        let env = SlotEnv::default();
        let opts = ModeOpts::default();

        // Existing legacy 9p KVM slot (no kvm_custom_user flag): must stay `kincli`!
        let old_legacy = JsValue::Object(
            JsObject::new()
                .with(
                    "runtime",
                    JsValue::Object(JsObject::new().with("type", "kvm")),
                )
                .with("kernel", "ubuntu-24.04")
                .with(
                    "fingerprint",
                    JsValue::Object(JsObject::new().with("username", "alexchen")),
                ),
        );
        assert_eq!(slot_user(&old_legacy, &opts, &env), "kincli");

        // Newly created legacy 9p KVM slot (`kvm_custom_user: true`): uses persona username!
        let new_legacy = JsValue::Object(
            JsObject::new()
                .with(
                    "runtime",
                    JsValue::Object(JsObject::new().with("type", "kvm")),
                )
                .with("kernel", "ubuntu-24.04")
                .with(
                    "fingerprint",
                    JsValue::Object(
                        JsObject::new()
                            .with("username", "alexchen")
                            .with("kvm_custom_user", true),
                    ),
                ),
        );
        assert_eq!(slot_user(&new_legacy, &opts, &env), "alexchen");

        // A new fingerprint on the kept guest does not move its home.
        for (vm, user) in [(&old_legacy, "kincli"), (&new_legacy, "alexchen")] {
            let mut vm = vm.as_object().unwrap().clone();
            let mut generated = JsObject::new()
                .with("username", "alexchen")
                .with("kvm_custom_user", true);
            keep_guest_user(&vm, &mut generated);
            vm.set("fingerprint", generated);
            assert_eq!(slot_user(&JsValue::Object(vm), &opts, &env), user);
        }
    }
}
