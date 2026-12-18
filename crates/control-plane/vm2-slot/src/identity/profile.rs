//! 3-OS machine profile on a slot record — identity/slot-machine-profile.mjs:
//! `isLegacySlotWithoutMachineProfile` (:163), `shouldEnable3OsMachineProfile`
//! (:179), `projectProfileToVmFingerprint` (:1496), `isCompleteProfile`,
//! `ensureVmSlotMachineProfile` (:1616), `cloneSafeProfileValue`,
//! `exportPortableSlotMachineProfile`, `restoreSlotMachineProfile` (:1778).
//! The derivation itself is [`crate::machine_profile`].
//!
//! Hints and options are taken as the JS objects Node receives (`JsValue`),
//! with `undefined` = absent key and `null` kept distinct, because the
//! `??` chains of the Node code treat them differently.

use crate::env::SlotEnv;
use crate::jscompat_local::json::{JsObject, JsValue, js_number_to_string, js_trim};
use crate::machine_profile::{
    ProfileInput, SLOT_MACHINE_PROFILE_SCHEMA, compute_root_key, derive_slot_machine_profile,
    hmac_hex, normalize_os_family, three_os_opt_in, to_posix_locale, valid_timezone,
};

use super::workstation::{STANDARD_LOCALE, is_device_id};

const OS_FAMILIES: [&str; 3] = ["darwin", "win32", "linux"];

/// `a ?? b ?? …`: the first operand that is neither `undefined` nor `null`, else
/// the last operand as it is (`null` stays `null`, missing stays missing).
pub(crate) fn nullish<'a>(chain: &[Option<&'a JsValue>]) -> Option<&'a JsValue> {
    for v in chain.iter().flatten() {
        if !v.is_null() {
            return Some(v);
        }
    }
    chain.last().copied().flatten()
}

/// `String(v ?? '')`.
pub(crate) fn string_nullish(v: Option<&JsValue>) -> String {
    match v {
        None | Some(JsValue::Null) => String::new(),
        Some(v) => v.to_js_string(),
    }
}

/// `String(v || '')`.
pub(crate) fn string_or_empty(v: Option<&JsValue>) -> String {
    v.filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default()
}

/// `v && typeof v === 'object'` (arrays included).
fn is_object_like(v: Option<&JsValue>) -> bool {
    matches!(v, Some(JsValue::Object(_) | JsValue::Array(_)))
}

/// `{ ...v }` for an object-ish value (arrays spread their indexes).
fn spread(v: Option<&JsValue>) -> JsObject {
    match v {
        Some(JsValue::Object(o)) => o.clone(),
        Some(JsValue::Array(a)) => {
            let mut o = JsObject::new();
            for (i, x) in a.iter().enumerate() {
                o.set(i.to_string(), x.clone());
            }
            o
        }
        _ => JsObject::new(),
    }
}

/// `next[k] = v` where `v` may be `undefined` (then the key drops out of JSON).
fn put(next: &mut JsObject, k: &str, v: Option<&JsValue>) {
    match v {
        Some(v) => next.set(k, v.clone()),
        None => {
            next.remove(k);
        }
    }
}

/// `projectProfileToVmFingerprint(profile, existingFingerprint)`.
pub fn project_profile_to_vm_fingerprint(
    profile: &JsValue,
    existing: Option<&JsValue>,
) -> JsObject {
    let prev = spread(existing.filter(|v| is_object_like(Some(v))));
    let profile = match profile {
        JsValue::Object(_) | JsValue::Array(_) => profile,
        _ => return prev,
    };
    let prev_gmid = js_trim(&string_or_empty(prev.get("guest_machine_id"))).to_string();
    let prev_hw = spread(prev.get("hardware").filter(|v| is_object_like(Some(v))));
    let mut hw = prev_hw.clone();
    for (k, v) in spread(profile.get("hardware").filter(|v| is_object_like(Some(v)))).iter() {
        hw.set(k, v.clone());
    }
    if let Some(JsValue::String(mac)) = prev_hw.get("mac") {
        let t = js_trim(mac);
        if !t.is_empty() {
            hw.set("mac", t);
        }
    }
    let mut next = prev.clone();
    let p = |k: &str| profile.get(k);
    put(&mut next, "persona_username", p("username"));
    for k in [
        "machine_home",
        "os_family",
        "platform",
        "platform_raw",
        "os_id",
        "os_pretty",
        "os_version",
        "kernel_release",
    ] {
        put(&mut next, k, p(k));
    }
    put(&mut next, "guest_kernel_release", p("kernel_release"));
    for k in [
        "arch",
        "stainless_os",
        "stainless_arch",
        "hostname",
        "display_hostname",
        "device_id",
        "machine_id",
    ] {
        put(&mut next, k, p(k));
    }
    let gmid = if !prev_gmid.is_empty() {
        JsValue::from(prev_gmid)
    } else {
        p("guest_machine_id")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or(JsValue::Null)
    };
    next.set("guest_machine_id", gmid);
    for k in [
        "timezone",
        "locale",
        "shell",
        "terminal",
        "package_managers",
        "runtimes",
    ] {
        put(&mut next, k, p(k));
    }
    next.set("hardware", hw);
    if p("os_family").and_then(JsValue::as_str) == Some("linux") {
        let lk = p("linux_kernel")
            .filter(|v| v.truthy())
            .or(p("kernel_release"));
        put(&mut next, "linux_kernel", lk);
    } else {
        next.remove("linux_kernel");
    }
    if !prev.contains_key("username") {
        next.remove("username");
    }
    next
}

/// `isLegacySlotWithoutMachineProfile(vm)`.
pub fn is_legacy_slot_without_machine_profile(vm: &JsValue) -> bool {
    if !matches!(vm, JsValue::Object(_) | JsValue::Array(_)) {
        return false;
    }
    if vm
        .get("machine_profile")
        .is_some_and(|v| is_object_like(Some(v)))
    {
        return false;
    }
    if vm.get("machine_profile_opt_in") == Some(&JsValue::Bool(true))
        || vm.get("machine_profile_mode").and_then(JsValue::as_str) == Some("3os")
    {
        return false;
    }
    // A slot created with a computer system choice is never a legacy slot: its profile
    // follows that system even when the record has no profile yet.
    if let JsValue::Object(o) = vm {
        if !record_computer_os_family(o).is_empty() {
            return false;
        }
    }
    let Some(fp) = vm.get("fingerprint").filter(|v| is_object_like(Some(v))) else {
        return false;
    };
    ["device_id", "machine_id", "hostname"]
        .iter()
        .any(|k| matches!(fp.get(k), Some(JsValue::String(s)) if !js_trim(s).is_empty()))
}

/// `shouldEnable3OsMachineProfile(vm, options)`.
pub fn should_enable_3os_machine_profile(vm: &JsValue, opts: &JsValue) -> bool {
    let t = |k: &str| opts.get(k) == Some(&JsValue::Bool(true));
    if t("optIn") || t("allowLegacyMigration") || t("forceReseed") {
        return true;
    }
    if !matches!(vm, JsValue::Object(_) | JsValue::Array(_)) {
        return true;
    }
    if vm
        .get("machine_profile")
        .is_some_and(|v| is_object_like(Some(v)))
    {
        return true;
    }
    if vm.get("machine_profile_opt_in") == Some(&JsValue::Bool(true))
        || vm.get("machine_profile_mode").and_then(JsValue::as_str) == Some("3os")
    {
        return true;
    }
    !is_legacy_slot_without_machine_profile(vm)
}

fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn str_of_len(v: Option<&JsValue>, n: usize) -> bool {
    matches!(v, Some(JsValue::String(s)) if js_len(s) == n)
}

/// `isCompleteProfile(profile)`.
pub fn is_complete_profile(profile: Option<&JsValue>) -> bool {
    let Some(p) = profile.filter(|v| is_object_like(Some(v))) else {
        return false;
    };
    p.get("schema").and_then(JsValue::as_str) == Some(SLOT_MACHINE_PROFILE_SCHEMA)
        && p.get("os_family")
            .and_then(JsValue::as_str)
            .is_some_and(|f| OS_FAMILIES.contains(&f))
        && is_device_id(&string_or_empty(p.get("device_id")))
        && matches!(p.get("machine_home"), Some(JsValue::String(s)) if !s.is_empty())
        && str_of_len(p.get("tool_id_seed"), 64)
        && str_of_len(p.get("session_id_seed"), 64)
        && str_of_len(p.get("cwd_seed"), 64)
        && str_of_len(p.get("git_persona").and_then(|g| g.get("feistel_seed")), 64)
}

/// `Number.parseInt(s, 10)` (NaN when no digits).
fn parse_int10(s: &str) -> f64 {
    let t = s.trim_start_matches(crate::jscompat_local::json::is_js_whitespace);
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

/// The `os_family` a slot's computer system pins its machine profile to:
/// `target_computer_os`, else a concrete (non-`auto`) `computer_os`; empty for
/// slots created before the choice existed (their profile keeps its own draw).
pub fn record_computer_os_family(vm: &JsObject) -> &'static str {
    let concrete = |k: &str| {
        crate::machine_spec::normalize_computer_os(vm.get(k).and_then(JsValue::as_str))
            .filter(|os| *os != "auto")
    };
    concrete("target_computer_os")
        .or_else(|| concrete("computer_os"))
        .map(crate::machine_spec::computer_os_family)
        .unwrap_or("")
}

/// macOS major version → marketing name (public release names).
fn macos_release_name(version: &str) -> &'static str {
    match version.split('.').next().unwrap_or("") {
        "11" => "Big Sur",
        "12" => "Monterey",
        "13" => "Ventura",
        "14" => "Sonoma",
        "15" => "Sequoia",
        "26" => "Tahoe",
        _ => "",
    }
}

/// Align a `darwin` machine profile with the Apple computer `kin-computer` stamped
/// (`vm.fingerprint.macos_persona`, see `computer::macos_persona_summary`), so the
/// profile and the computer tell one story: OS release,
/// kernel, CPU architecture, hostname, hardware and (when the computer names its
/// user) the `/Users/<user>` home. Returns whether the profile changed.
pub fn merge_macos_persona_into_profile(profile: &mut JsObject, persona: &JsObject) -> bool {
    if profile.get("os_family").and_then(JsValue::as_str) != Some("darwin") {
        return false;
    }
    let before = profile.clone();
    let text = |o: &JsObject, keys: &[&str]| -> String {
        keys.iter()
            .find_map(|k| match o.get(k) {
                Some(JsValue::String(s)) if !js_trim(s).is_empty() => Some(js_trim(s).to_string()),
                Some(JsValue::Number(n)) if *n > 0.0 => Some(js_number_to_string(*n)),
                _ => None,
            })
            .unwrap_or_default()
    };
    let kernel = text(persona, &["darwin_kernel_release", "kernel_release"]);
    if !kernel.is_empty() {
        profile.set("kernel_release", kernel.as_str());
        profile.set("os_version", format!("Darwin {kernel}"));
    }
    let version = text(persona, &["macos_product_version", "product_version"]);
    if !version.is_empty() {
        let name = macos_release_name(&version);
        profile.set(
            "os_pretty",
            if name.is_empty() {
                format!("macOS {version}")
            } else {
                format!("macOS {name} {version}")
            },
        );
    }
    // Current `kin-computer` keys first (`chip_brand`, `cores_total`, `ssd_model`,
    // `serial_number`), then the older summary names.
    let cpu = text(
        persona,
        &["cpu_brand", "chip_brand", "cpu_brand_string", "cpu_model"],
    );
    let arch = match text(persona, &["arch"]).as_str() {
        a @ ("x64" | "arm64") => a.to_string(),
        _ if cpu.is_empty() => String::new(),
        _ if cpu.starts_with("Apple") => "arm64".into(),
        _ => "x64".into(),
    };
    if !arch.is_empty() {
        profile.set("arch", arch.as_str());
        profile.set("stainless_arch", arch.as_str());
    }
    let host = text(persona, &["computer_hostname"]);
    if super::workstation::is_hostname(&host) {
        profile.set("hostname", host.as_str());
    }
    let user = text(persona, &["computer_username"]);
    if crate::kind::is_valid_slot_username(&JsValue::from(user.as_str())) {
        let home = format!("/Users/{user}");
        profile.set("username", user.as_str());
        profile.set("ls_owner", user.as_str());
        profile.set("claude_config_dir", format!("{home}/.claude"));
        profile.set("work_root", format!("{home}/work"));
        profile.set("machine_home", home);
    }
    let terminal = text(persona, &["terminal", "term_program"]);
    if !terminal.is_empty() {
        profile.set("terminal", terminal.as_str());
    }
    let mut hw = match profile.get("hardware") {
        Some(JsValue::Object(h)) => h.clone(),
        _ => JsObject::new(),
    };
    let mut dmi = match hw.get("dmi") {
        Some(JsValue::Object(d)) => d.clone(),
        _ => JsObject::new(),
    };
    for (hk, pk) in [
        ("model_id", &["model_identifier", "model_id"][..]),
        ("model_name", &["marketing_name", "model_name"][..]),
        (
            "cpu_model",
            &["cpu_brand", "chip_brand", "cpu_brand_string", "cpu_model"][..],
        ),
        ("root_disk", &["disk_model", "ssd_model", "root_disk"][..]),
        (
            "serial",
            &["serial_number", "serial_number_12", "serial"][..],
        ),
        ("board_serial", &["mlb"][..]),
        ("smc_version", &["smc_version"][..]),
        ("hardware_uuid", &["hardware_uuid"][..]),
        ("board_name", &["board_id", "board_name"][..]),
        ("bios_version", &["boot_rom_version", "bios_version"][..]),
    ] {
        let v = text(persona, pk);
        if !v.is_empty() {
            hw.set(hk, v.as_str());
        }
    }
    let cores = ["physical_cores", "cores_total"].iter().find_map(|k| {
        persona
            .get(k)
            .and_then(JsValue::as_f64)
            .filter(|n| *n > 0.0)
    });
    if let Some(n) = cores {
        hw.set("cpu_cores", n);
    }
    if let Some(gb) = persona
        .get("ram_gb")
        .and_then(JsValue::as_f64)
        .filter(|n| *n > 0.0)
    {
        hw.set("memory_gb", gb);
        hw.set("memory_bytes", gb * 1024f64.powi(3));
    }
    let mac = text(persona, &["en0_mac"]).to_lowercase();
    if !mac.is_empty() {
        hw.set("mac", mac);
    }
    if !arch.is_empty() && !cpu.is_empty() && arch == "x64" {
        // An Intel Mac ships a discrete AMD GPU, not an "Apple M… GPU".
        if hw
            .get("gpu_model")
            .and_then(JsValue::as_str)
            .is_some_and(|g| g.starts_with("Apple"))
        {
            hw.set("gpu_model", "AMD Radeon Pro 5300M");
        }
    }
    for (dk, hk) in [
        ("product", "model_id"),
        ("version", "model_name"),
        ("serial", "serial"),
        ("uuid", "hardware_uuid"),
    ] {
        if let Some(v) = hw.get(hk).cloned() {
            dmi.set(dk, v);
        }
    }
    hw.set("dmi", dmi);
    profile.set("hardware", hw);
    *profile != before
}

/// [`merge_macos_persona_into_profile`] with the record's `fingerprint.macos_persona`.
fn merge_record_persona(vm: &JsObject, profile: &mut JsObject) -> bool {
    match vm.get("fingerprint").and_then(|f| f.get("macos_persona")) {
        Some(JsValue::Object(p)) => merge_macos_persona_into_profile(profile, p),
        _ => false,
    }
}

/// What `ensureVmSlotMachineProfile` returns.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ensured {
    pub profile: Option<JsObject>,
    pub changed: bool,
    pub account_changed: bool,
    pub legacy_preserved: bool,
}

/// `ensureVmSlotMachineProfile(vm, accountHints, options)` with the resolved
/// installation pepper (`options.pepper` is not read: callers resolve it).
pub fn ensure_vm_slot_machine_profile(
    vm: &mut JsObject,
    hints: &JsValue,
    opts: &JsValue,
    pepper: &str,
    env: &SlotEnv,
) -> Ensured {
    let vm_v = JsValue::Object(vm.clone());
    if !should_enable_3os_machine_profile(&vm_v, opts) {
        return Ensured {
            legacy_preserved: true,
            ..Ensured::default()
        };
    }
    let h = |k: &str| hints.get(k);
    let o = |k: &str| opts.get(k);
    let existing = vm.get("machine_profile").cloned();
    let ex = |k: &str| existing.as_ref().and_then(|e| e.get(k));
    let oauth = vm.get("oauth");
    let hint_uuid = js_trim(&string_nullish(nullish(&[
        h("accountUuid"),
        h("account_uuid"),
        vm.get("account_uuid"),
        oauth.and_then(|x| x.get("account_uuid")),
    ])))
    .to_lowercase();
    let hint_email = crate::machine_profile::normalize_email(&string_nullish(nullish(&[
        h("email"),
        vm.get("email"),
        oauth.and_then(|x| x.get("email")),
    ])));
    let has_real_account = !hint_uuid.is_empty() || !hint_email.is_empty();
    let explicit_nonce = nullish(&[
        o("reseedNonce"),
        o("reseed_nonce"),
        h("reseedNonce"),
        h("reseed_nonce"),
    ]);
    let vm_nonce = match vm.get("profile_reseed_nonce") {
        Some(JsValue::String(s)) if !js_trim(s).is_empty() => js_trim(s).to_string(),
        _ => String::new(),
    };
    let mut next_nonce = match explicit_nonce {
        Some(v) => js_trim(&v.to_js_string()).to_string(),
        None => match ex("reseed_nonce").filter(|v| !v.is_null()) {
            Some(v) => v.to_js_string(),
            None => vm_nonce,
        },
    };
    let force = o("forceReseed").is_some_and(JsValue::truthy);
    if force && explicit_nonce.is_none() {
        let prev = parse_int10(if next_nonce.is_empty() {
            "0"
        } else {
            &next_nonce
        });
        next_nonce = if prev.is_finite() {
            js_number_to_string(prev + 1.0)
        } else {
            format!("{next_nonce}-r1")
        };
    }
    let fallback_seed = string_nullish(nullish(&[
        o("fallbackSeed"),
        h("fallbackSeed"),
        vm.get("id"),
        vm.get("vmId"),
        Some(&JsValue::String("slot-default".into())),
    ]));
    let (_, account_key, _, _) =
        compute_root_key(&hint_uuid, &hint_email, &next_nonce, &fallback_seed, pepper);
    let complete = is_complete_profile(existing.as_ref());
    let explicit_os = normalize_os_family(&string_nullish(nullish(&[
        o("osFamily"),
        o("os_family"),
        h("osFamily"),
        h("os_family"),
    ])));
    // The slot's chosen computer system pins the family (legacy slots: none).
    let record_os = record_computer_os_family(vm);
    let record_os_differs =
        !record_os.is_empty() && ex("os_family").and_then(JsValue::as_str) != Some(record_os);
    let ex_ephemeral = ex("ephemeral").is_some_and(JsValue::truthy);
    if complete
        && !force
        && explicit_os.is_empty()
        && !record_os_differs
        && (!has_real_account
            || (!ex_ephemeral
                && ex("account_key").and_then(JsValue::as_str) == Some(account_key.as_str())))
    {
        let mut profile = match &existing {
            Some(JsValue::Object(p)) => p.clone(),
            other => spread(other.as_ref()),
        };
        let tz = valid_timezone(&string_or_empty(nullish(&[
            h("timezoneHint"),
            h("timezone"),
        ])));
        let mut changed = false;
        if !tz.is_empty() && Some(tz.as_str()) != profile.get("timezone").and_then(JsValue::as_str)
        {
            profile.set("timezone", tz);
            vm.set("machine_profile", profile.clone());
            changed = true;
        }
        if merge_record_persona(vm, &mut profile) {
            vm.set("machine_profile", profile.clone());
            changed = true;
        }
        let persona = vm
            .get("fingerprint")
            .and_then(|f| f.get("persona_username"));
        if changed || persona != profile.get("username") {
            let fp = project_profile_to_vm_fingerprint(
                &JsValue::Object(profile.clone()),
                vm.get("fingerprint"),
            );
            vm.set("fingerprint", fp);
        }
        return Ensured {
            profile: Some(profile),
            changed,
            ..Ensured::default()
        };
    }
    let ex_obj = is_object_like(existing.as_ref());
    let account_changed = ex_obj
        && ex("account_key").is_some_and(JsValue::truthy)
        && !ex_ephemeral
        && has_real_account
        && ex("account_key").and_then(JsValue::as_str) != Some(account_key.as_str());
    let preserved_os = if !explicit_os.is_empty() {
        explicit_os
    } else if !record_os.is_empty() {
        record_os
    } else if !force
        && !account_changed
        && existing.as_ref().is_some_and(JsValue::truthy)
        && !ex_ephemeral
    {
        normalize_os_family(&string_nullish(ex("os_family")))
    } else {
        ""
    };
    // The opt-in object `is3OsDistributionOptInEnabled` sees.
    let mut flags = JsObject::new();
    // `(vm.machine_profile_mode === '3os' || hints.enable3Os === true || undefined)`
    let implied = (vm.get("machine_profile_mode").and_then(JsValue::as_str) == Some("3os")
        || h("enable3Os") == Some(&JsValue::Bool(true)))
    .then_some(JsValue::Bool(true));
    if let Some(e) = nullish(&[
        o("enable3Os"),
        o("enable_3os"),
        o("optIn"),
        implied.as_ref(),
    ]) {
        flags.set("enable3Os", e.clone());
    }
    if let Some(c) = nullish(&[o("capabilities"), h("capabilities"), vm.get("capabilities")]) {
        flags.set("capabilities", c.clone());
    }
    if let Some(w) = nullish(&[o("workerStatus"), h("workerStatus")]) {
        flags.set("workerStatus", w.clone());
    }
    let input = ProfileInput {
        account_uuid: hint_uuid,
        email: hint_email,
        reseed_nonce: next_nonce,
        fallback_seed,
        pepper: pepper.to_string(),
        os_family: preserved_os.to_string(),
        three_os: three_os_opt_in(&JsValue::Object(flags), env),
        timezone_hint: string_or_empty(nullish(&[
            h("timezoneHint"),
            h("timezone"),
            vm.get("timezone"),
            ex("timezone"),
        ])),
        locale: string_nullish(nullish(&[h("locale"), vm.get("locale"), ex("locale")])),
        observed_at: o("now").filter(|v| v.truthy()).map(JsValue::to_js_string),
    };
    let mut profile = derive_slot_machine_profile(&input);
    merge_record_persona(vm, &mut profile);
    vm.set("machine_profile", profile.clone());
    let fp =
        project_profile_to_vm_fingerprint(&JsValue::Object(profile.clone()), vm.get("fingerprint"));
    vm.set("fingerprint", fp);
    Ensured {
        profile: Some(profile),
        changed: true,
        account_changed,
        legacy_preserved: false,
    }
}

/// The machine profile of a new Claude slot that chose a computer system, drawn when the
/// slot is created (account-less, `fallbackSeed` = the slot id, the record's timezone as
/// hint) so its first kernel.json carries the profile. Slots without a computer system
/// choice are left alone (`None`).
pub fn ensure_new_slot_machine_profile(
    vm: &mut JsObject,
    pepper: &str,
    env: &SlotEnv,
) -> Option<JsObject> {
    if record_computer_os_family(vm).is_empty() {
        return None;
    }
    let mut hints = JsObject::new();
    if let Some(tz) = vm.get("timezone").filter(|v| v.truthy()).cloned() {
        hints.set("timezoneHint", tz);
    }
    let ensured = ensure_vm_slot_machine_profile(
        vm,
        &JsValue::Object(hints),
        &JsValue::Object(JsObject::new()),
        pepper,
        env,
    );
    if ensured.profile.is_some() {
        vm.set("machine_profile_opt_in", true);
    }
    ensured.profile
}

/// `cloneSafeProfileValue(value)` (= `cloneSafeIdentityValue`): plain JSON
/// values up to depth 8, prototype keys dropped. `None` = `undefined`.
pub fn clone_safe(value: &JsValue, depth: usize) -> Option<JsValue> {
    if depth > 8 {
        return None;
    }
    Some(match value {
        JsValue::Array(a) => {
            JsValue::Array(a.iter().filter_map(|x| clone_safe(x, depth + 1)).collect())
        }
        JsValue::Object(o) => {
            let mut out = JsObject::new();
            for (k, v) in o.iter() {
                if matches!(k, "__proto__" | "constructor" | "prototype") {
                    continue;
                }
                if let Some(c) = clone_safe(v, depth + 1) {
                    out.set(k, c);
                }
            }
            JsValue::Object(out)
        }
        other => other.clone(),
    })
}

fn drop_linux_keys(o: &mut JsObject) {
    let keys: Vec<String> = o
        .keys()
        .filter(|k| k.starts_with("linux_"))
        .map(str::to_string)
        .collect();
    for k in keys {
        o.remove(&k);
    }
}

/// `exportPortableSlotMachineProfile(profile)`.
pub fn export_portable_slot_machine_profile(profile: &JsValue) -> Option<JsObject> {
    let JsValue::Object(_) = profile else {
        return None;
    };
    let Some(JsValue::Object(mut c)) = clone_safe(profile, 0) else {
        return None;
    };
    c.remove("account_key");
    if c.get("os_family").and_then(JsValue::as_str) != Some("linux") {
        drop_linux_keys(&mut c);
    }
    Some(c)
}

/// `optionalHex64(value)` → `(present, valid, value)`.
fn optional_hex64(v: Option<&JsValue>) -> (bool, bool, String) {
    match v {
        None | Some(JsValue::Null) => (false, true, String::new()),
        Some(JsValue::String(s)) if s.is_empty() => (false, true, String::new()),
        Some(JsValue::String(s)) => {
            let c = js_trim(s).to_lowercase();
            if is_device_id(&c) {
                (true, true, c)
            } else {
                (true, false, String::new())
            }
        }
        Some(_) => (true, false, String::new()),
    }
}

/// `restoreSlotMachineProfile(imported, accountHints, options)` with the
/// resolved pepper. `None` when the structural checks fail.
pub fn restore_slot_machine_profile(
    imported: &JsValue,
    hints: &JsValue,
    opts: &JsValue,
    pepper: &str,
) -> Option<JsObject> {
    let JsValue::Object(src) = imported else {
        return None;
    };
    let os = match src.get("os_family") {
        Some(JsValue::String(s)) => js_trim(s).to_lowercase(),
        _ => String::new(),
    };
    let os = OS_FAMILIES.iter().find(|f| **f == os).copied()?;
    let device_id = match src.get("device_id") {
        Some(JsValue::String(s)) => js_trim(s).to_lowercase(),
        _ => String::new(),
    };
    if !is_device_id(&device_id) {
        return None;
    }
    let home = match src.get("machine_home") {
        Some(JsValue::String(s)) => js_trim(s).to_string(),
        _ => String::new(),
    };
    if home.is_empty()
        || js_len(&home) > 260
        || home.chars().any(|c| (c as u32) < 0x20 || c == '\x7f')
    {
        return None;
    }
    let mid = optional_hex64(src.get("machine_id"));
    let cwd = optional_hex64(src.get("cwd_seed"));
    let tool = optional_hex64(src.get("tool_id_seed"));
    let sess = optional_hex64(src.get("session_id_seed"));
    let git = optional_hex64(src.get("git_persona").and_then(|g| g.get("feistel_seed")));
    if !(mid.1 && cwd.1 && tool.1 && sess.1 && git.1) {
        return None;
    }
    let h = |k: &str| hints.get(k);
    let o = |k: &str| opts.get(k);
    let explicit = nullish(&[
        o("reseedNonce"),
        o("reseed_nonce"),
        h("reseedNonce"),
        h("reseed_nonce"),
    ]);
    let nonce = match explicit {
        Some(v) => js_trim(&v.to_js_string()).to_string(),
        None => js_trim(&string_nullish(src.get("reseed_nonce"))).to_string(),
    };
    let device_v = JsValue::String(device_id.clone());
    let fallback = string_nullish(nullish(&[
        o("fallbackSeed"),
        h("fallbackSeed"),
        Some(&device_v),
    ]));
    let empty = JsValue::String(String::new());
    let (root, account_key, ephemeral, nonce) = compute_root_key(
        &string_nullish(nullish(&[
            h("accountUuid"),
            h("account_uuid"),
            Some(&empty),
        ])),
        &string_nullish(nullish(&[h("email"), Some(&empty)])),
        &nonce,
        &fallback,
        pepper,
    );
    let Some(JsValue::Object(mut cloned)) = clone_safe(imported, 0) else {
        return None;
    };
    if os != "linux" {
        drop_linux_keys(&mut cloned);
    }
    let prev_git = match cloned.get("git_persona") {
        Some(JsValue::Object(g)) => g.clone(),
        _ => JsObject::new(),
    };
    let mut tz = valid_timezone(&string_or_empty(cloned.get("timezone")));
    if tz.is_empty() {
        tz = valid_timezone(&string_or_empty(nullish(&[
            h("timezoneHint"),
            h("timezone"),
        ])));
    }
    if tz.is_empty() {
        tz = "America/New_York".into();
    }
    let or_default = |k: &str, d: &str| -> JsValue {
        cloned
            .get(k)
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or_else(|| JsValue::from(d))
    };
    let platform = or_default(
        "platform",
        match os {
            "darwin" => "macos",
            "win32" => "windows",
            _ => "linux",
        },
    );
    let deployment = or_default(
        "deployment_environment",
        match os {
            "darwin" => "unknown-darwin",
            "win32" => "unknown-win32",
            _ => "unknown-linux",
        },
    );
    let sep = or_default("path_sep", if os == "win32" { "\\" } else { "/" });
    let sep_s = sep.to_js_string();
    let claude_dir = or_default("claude_config_dir", &format!("{home}{sep_s}.claude"));
    let work_root = or_default("work_root", &format!("{home}{sep_s}work"));
    let locale = to_posix_locale(&string_nullish(cloned.get("locale")));
    let pick = |c: &(bool, bool, String), label: &str| {
        if c.0 {
            c.2.clone()
        } else {
            hmac_hex(&root, label)
        }
    };
    let mut out = cloned.clone();
    out.set("schema", SLOT_MACHINE_PROFILE_SCHEMA);
    out.set("ephemeral", ephemeral);
    out.set("account_key", account_key);
    out.set("reseed_nonce", nonce);
    out.set("os_family", os);
    out.set("platform", platform);
    out.set("platform_raw", os);
    out.set("deployment_environment", deployment);
    out.set("path_sep", sep);
    out.set("machine_home", home.as_str());
    out.set("claude_config_dir", claude_dir);
    out.set("work_root", work_root);
    out.set("device_id", device_id.as_str());
    out.set("machine_id", pick(&mid, "machine-id-v1"));
    out.set("timezone", tz);
    out.set(
        "locale",
        if locale.is_empty() {
            STANDARD_LOCALE.to_string()
        } else {
            locale
        },
    );
    out.set("cwd_seed", pick(&cwd, "cwd-mapper-seed-v1"));
    out.set("tool_id_seed", pick(&tool, "tool-id-feistel-seed-v1"));
    out.set("session_id_seed", pick(&sess, "session-id-seed-v1"));
    let mut g = prev_git;
    g.set("feistel_seed", pick(&git, "git-commit-feistel-seed-v1"));
    out.set("git_persona", g);
    Some(out)
}
