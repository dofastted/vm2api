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
    hmac_hex, is_known_legacy_os_family, is_non_linux_home_path, to_posix_locale, valid_timezone,
};

use super::workstation::{STANDARD_LOCALE, is_device_id};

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
    next.remove("macos_persona");
    let lk = p("linux_kernel")
        .filter(|v| v.truthy())
        .or(p("kernel_release"));
    put(&mut next, "linux_kernel", lk);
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

/// `isCompleteProfile(profile)`: requires a valid Linux profile with Linux paths.
pub fn is_complete_profile(profile: Option<&JsValue>) -> bool {
    let Some(p) = profile.filter(|v| is_object_like(Some(v))) else {
        return false;
    };
    p.get("schema").and_then(JsValue::as_str) == Some(SLOT_MACHINE_PROFILE_SCHEMA)
        && p.get("os_family").and_then(JsValue::as_str) == Some("linux")
        && p.get("stainless_os")
            .and_then(JsValue::as_str)
            .is_none_or(|s| s == "Linux")
        && is_device_id(&string_or_empty(p.get("device_id")))
        && matches!(p.get("machine_home"), Some(JsValue::String(s)) if !s.is_empty() && !is_non_linux_home_path(s))
        && p.get("work_root")
            .and_then(JsValue::as_str)
            .is_none_or(|s| !is_non_linux_home_path(s))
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

/// The `os_family` a slot's computer system pins its machine profile to: `"linux"` whenever
/// `target_computer_os` or `computer_os` is present (including retired legacy `macos`/`windows`/
/// `auto` values), or `""` for pre-choice legacy slots.
pub fn record_computer_os_family(vm: &JsObject) -> &'static str {
    let chosen = |k: &str| {
        crate::machine_spec::coerce_legacy_computer_os(vm.get(k).and_then(JsValue::as_str))
    };
    chosen("target_computer_os")
        .or_else(|| chosen("computer_os"))
        .map(crate::machine_spec::computer_os_family)
        .unwrap_or("")
}

/// Transparently coerce retired 3-OS fields on a persisted `vms/*.json` record to Linux and
/// strip stale `fingerprint.macos_persona` / non-Linux paths. Returns `true` if modified.
fn coerce_legacy_vm_os_fields(vm: &mut JsObject) -> bool {
    let mut changed = false;
    if vm
        .get("machine_profile_mode")
        .and_then(JsValue::as_str)
        .is_some_and(|m| js_trim(m).eq_ignore_ascii_case("3os"))
    {
        vm.set("machine_profile_mode", "linux");
        changed = true;
    }
    for k in ["computer_os", "target_computer_os"] {
        if let Some(raw) = vm.get(k).and_then(JsValue::as_str) {
            if raw != "linux" && crate::machine_spec::coerce_legacy_computer_os(Some(raw)).is_some()
            {
                vm.set(k, "linux");
                changed = true;
            }
        }
    }
    if let Some(JsValue::Object(fp)) = vm.get_mut("fingerprint") {
        if fp.remove("macos_persona").is_some() {
            changed = true;
        }
        if fp
            .get("os_family")
            .and_then(JsValue::as_str)
            .is_some_and(|f| f != "linux")
        {
            fp.set("os_family", "linux");
            changed = true;
        }
        if fp
            .get("machine_home")
            .and_then(JsValue::as_str)
            .is_some_and(is_non_linux_home_path)
        {
            fp.remove("machine_home");
            changed = true;
        }
    }
    changed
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
    _env: &SlotEnv,
) -> Ensured {
    let legacy_fields_coerced = coerce_legacy_vm_os_fields(vm);
    let vm_v = JsValue::Object(vm.clone());
    if !should_enable_3os_machine_profile(&vm_v, opts) {
        return Ensured {
            changed: legacy_fields_coerced,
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
    let ex_ephemeral = ex("ephemeral").is_some_and(JsValue::truthy);
    if complete
        && !force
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
        let mut changed = legacy_fields_coerced;
        if !tz.is_empty() && Some(tz.as_str()) != profile.get("timezone").and_then(JsValue::as_str)
        {
            profile.set("timezone", tz);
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
    let input = ProfileInput {
        account_uuid: hint_uuid,
        email: hint_email,
        reseed_nonce: next_nonce,
        fallback_seed,
        pepper: pepper.to_string(),
        os_family: "linux".to_string(),
        three_os: false,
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
    // Transparently coercing a legacy non-Linux profile on disk: keep its stable identity
    // fields (`device_id`, `account_key`, seeds) when the account did not change and no reseed
    // was requested so existing VMs migrate to Linux without identity churn.
    let coercing_legacy_non_linux = ex_obj
        && !force
        && !account_changed
        && (!has_real_account || !ex_ephemeral)
        && (ex("os_family")
            .and_then(JsValue::as_str)
            .is_some_and(|f| f != "linux")
            || ex("machine_home")
                .and_then(JsValue::as_str)
                .is_some_and(is_non_linux_home_path));
    if coercing_legacy_non_linux {
        for k in [
            "device_id",
            "machine_id",
            "cwd_seed",
            "tool_id_seed",
            "session_id_seed",
        ] {
            let val = string_or_empty(ex(k)).to_lowercase();
            if is_device_id(&val) {
                profile.set(k, val);
            }
        }
        if !has_real_account {
            let ak = string_or_empty(ex("account_key")).to_lowercase();
            if is_device_id(&ak) {
                profile.set("account_key", ak);
            }
        }
        if let Some(JsValue::Object(ex_git)) = ex("git_persona") {
            let seed = string_or_empty(ex_git.get("feistel_seed")).to_lowercase();
            if is_device_id(&seed) {
                if let Some(JsValue::Object(g)) = profile.get_mut("git_persona") {
                    g.set("feistel_seed", seed);
                }
            }
        }
    }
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
///
/// Legacy `darwin`/`win32` profiles (or profiles with macOS/Windows paths) are transparently
/// coerced to a clean Linux profile while preserving `device_id`, `account_key`, `reseed_nonce`,
/// `timezone`, `locale`, and seeds.
pub fn restore_slot_machine_profile(
    imported: &JsValue,
    hints: &JsValue,
    opts: &JsValue,
    pepper: &str,
) -> Option<JsObject> {
    let JsValue::Object(src) = imported else {
        return None;
    };
    let raw_os = match src.get("os_family") {
        Some(JsValue::String(s)) => js_trim(s).to_lowercase(),
        _ => String::new(),
    };
    if !is_known_legacy_os_family(&raw_os) {
        return None;
    }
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
    let account_uuid = string_nullish(nullish(&[
        h("accountUuid"),
        h("account_uuid"),
        Some(&empty),
    ]));
    let email = string_nullish(nullish(&[h("email"), Some(&empty)]));
    let (root, account_key, ephemeral, nonce) =
        compute_root_key(&account_uuid, &email, &nonce, &fallback, pepper);
    let Some(JsValue::Object(cloned)) = clone_safe(imported, 0) else {
        return None;
    };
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
    let locale = {
        let loc = to_posix_locale(&string_nullish(cloned.get("locale")));
        if loc.is_empty() {
            STANDARD_LOCALE.to_string()
        } else {
            loc
        }
    };
    let pick = |c: &(bool, bool, String), label: &str| {
        if c.0 {
            c.2.clone()
        } else {
            hmac_hex(&root, label)
        }
    };
    let needs_linux_coerce = raw_os != "linux"
        || is_non_linux_home_path(&home)
        || cloned
            .get("work_root")
            .and_then(JsValue::as_str)
            .is_some_and(is_non_linux_home_path)
        || cloned
            .get("claude_config_dir")
            .and_then(JsValue::as_str)
            .is_some_and(is_non_linux_home_path);
    if needs_linux_coerce {
        let mut out = derive_slot_machine_profile(&ProfileInput {
            account_uuid,
            email,
            reseed_nonce: nonce.clone(),
            fallback_seed: fallback,
            pepper: pepper.to_string(),
            os_family: "linux".to_string(),
            three_os: false,
            timezone_hint: tz.clone(),
            locale: locale.clone(),
            observed_at: o("now").filter(|v| v.truthy()).map(JsValue::to_js_string),
        });
        out.set("schema", SLOT_MACHINE_PROFILE_SCHEMA);
        out.set("ephemeral", ephemeral);
        out.set("account_key", account_key);
        out.set("reseed_nonce", nonce);
        out.set("device_id", device_id.as_str());
        out.set("machine_id", pick(&mid, "machine-id-v1"));
        out.set("timezone", tz);
        out.set("locale", locale);
        out.set("cwd_seed", pick(&cwd, "cwd-mapper-seed-v1"));
        out.set("tool_id_seed", pick(&tool, "tool-id-feistel-seed-v1"));
        out.set("session_id_seed", pick(&sess, "session-id-seed-v1"));
        let mut g = match out.get("git_persona") {
            Some(JsValue::Object(base)) => base.clone(),
            _ => JsObject::new(),
        };
        for gk in ["name", "email", "handle"] {
            if let Some(JsValue::String(v)) = prev_git.get(gk) {
                if !js_trim(v).is_empty() {
                    g.set(gk, js_trim(v));
                }
            }
        }
        g.set("feistel_seed", pick(&git, "git-commit-feistel-seed-v1"));
        out.set("git_persona", g);
        return Some(out);
    }
    let or_default = |k: &str, d: &str| -> JsValue {
        cloned
            .get(k)
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or_else(|| JsValue::from(d))
    };
    let claude_dir = or_default("claude_config_dir", &format!("{home}/.claude"));
    let work_root = or_default("work_root", &format!("{home}/work"));
    let mut out = cloned;
    out.set("schema", SLOT_MACHINE_PROFILE_SCHEMA);
    out.set("ephemeral", ephemeral);
    out.set("account_key", account_key);
    out.set("reseed_nonce", nonce);
    out.set("os_family", "linux");
    out.set("platform", "linux");
    out.set("platform_raw", "linux");
    out.set("deployment_environment", "unknown-linux");
    out.set("stainless_os", "Linux");
    out.set("path_sep", "/");
    out.set("machine_home", home.as_str());
    out.set("claude_config_dir", claude_dir);
    out.set("work_root", work_root);
    out.set("device_id", device_id.as_str());
    out.set("machine_id", pick(&mid, "machine-id-v1"));
    out.set("timezone", tz);
    out.set("locale", locale);
    out.set("cwd_seed", pick(&cwd, "cwd-mapper-seed-v1"));
    out.set("tool_id_seed", pick(&tool, "tool-id-feistel-seed-v1"));
    out.set("session_id_seed", pick(&sess, "session-id-seed-v1"));
    let mut g = prev_git;
    g.set("feistel_seed", pick(&git, "git-commit-feistel-seed-v1"));
    out.set("git_persona", g);
    Some(out)
}
