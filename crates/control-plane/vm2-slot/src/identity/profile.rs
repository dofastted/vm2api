use crate::env::SlotEnv;
use crate::jscompat_local::json::{JsObject, JsValue, js_number_to_string, js_trim};
use crate::machine_profile::{
    ProfileInput, SLOT_MACHINE_PROFILE_SCHEMA, compute_root_key, derive_slot_machine_profile,
    hmac_hex, is_known_legacy_os_family, is_non_linux_home_path, normalize_os_family,
    sanitize_official_package_managers, sanitize_official_runtimes, to_posix_locale,
    valid_timezone,
};

use super::workstation::{STANDARD_LOCALE, is_device_id};

pub(crate) fn nullish<'a>(chain: &[Option<&'a JsValue>]) -> Option<&'a JsValue> {
    for v in chain.iter().flatten() {
        if !v.is_null() {
            return Some(v);
        }
    }
    chain.last().copied().flatten()
}

pub(crate) fn string_nullish(v: Option<&JsValue>) -> String {
    match v {
        None | Some(JsValue::Null) => String::new(),
        Some(v) => v.to_js_string(),
    }
}

pub(crate) fn string_or_empty(v: Option<&JsValue>) -> String {
    v.filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default()
}

fn is_object_like(v: Option<&JsValue>) -> bool {
    matches!(v, Some(JsValue::Object(_) | JsValue::Array(_)))
}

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

fn put(next: &mut JsObject, k: &str, v: Option<&JsValue>) {
    match v {
        Some(v) => next.set(k, v.clone()),
        None => {
            next.remove(k);
        }
    }
}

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
        "boot_id",
        "kernel_version",
    ] {
        put(&mut next, k, p(k));
    }
    next.set("hardware", hw);
    let os_family = p("os_family")
        .and_then(JsValue::as_str)
        .map(normalize_os_family)
        .unwrap_or("linux");
    if os_family == "darwin" {
        if let Some(mp) = p("macos_persona").filter(|v| is_object_like(Some(v))) {
            next.set("macos_persona", mp.clone());
        }
        next.remove("linux_kernel");
        next.remove("windows_current_build");
    } else if os_family == "win32" {
        next.remove("macos_persona");
        next.remove("linux_kernel");
        put(
            &mut next,
            "windows_current_build",
            p("windows_current_build"),
        );
    } else {
        next.remove("macos_persona");
        next.remove("windows_current_build");
        let lk = p("linux_kernel")
            .filter(|v| v.truthy())
            .or(p("kernel_release"));
        put(&mut next, "linux_kernel", lk);
    }
    if !prev.contains_key("username") {
        next.remove("username");
    }
    next
}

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
    // Slots with an explicit computer OS choice are never treated as pre-profile legacy slots.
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

pub fn is_complete_profile(profile: Option<&JsValue>) -> bool {
    let Some(p) = profile.filter(|v| is_object_like(Some(v))) else {
        return false;
    };
    let os = p
        .get("os_family")
        .and_then(JsValue::as_str)
        .map(normalize_os_family)
        .unwrap_or("");
    if os.is_empty() {
        return false;
    }
    let home = p
        .get("machine_home")
        .and_then(JsValue::as_str)
        .map(js_trim)
        .unwrap_or("");
    let home_ok = match os {
        "darwin" => home.starts_with("/Users/"),
        "win32" => {
            let b = home.as_bytes();
            b.len() >= 10 && b[0].is_ascii_alphabetic() && b[1] == b':'
        }
        _ => !home.is_empty() && !is_non_linux_home_path(home),
    };
    let stainless_ok = matches!(
        (os, p.get("stainless_os").and_then(JsValue::as_str)),
        ("darwin", Some("MacOS") | None)
            | ("win32", Some("Windows") | None)
            | ("linux", Some("Linux") | None)
    );
    p.get("schema").and_then(JsValue::as_str) == Some(SLOT_MACHINE_PROFILE_SCHEMA)
        && stainless_ok
        && is_device_id(&string_or_empty(p.get("device_id")))
        && home_ok
        && str_of_len(p.get("tool_id_seed"), 64)
        && str_of_len(p.get("session_id_seed"), 64)
        && str_of_len(p.get("cwd_seed"), 64)
        && str_of_len(p.get("git_persona").and_then(|g| g.get("feistel_seed")), 64)
}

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

pub fn record_computer_os_family(vm: &JsObject) -> &'static str {
    let chosen =
        |k: &str| crate::machine_spec::normalize_computer_os(vm.get(k).and_then(JsValue::as_str));
    chosen("target_computer_os")
        .or_else(|| chosen("computer_os"))
        .map(crate::machine_spec::computer_os_family)
        .unwrap_or("")
}

fn coerce_legacy_vm_os_fields(vm: &mut JsObject) -> bool {
    let mut changed = false;
    for k in ["computer_os", "target_computer_os"] {
        if let Some(raw) = vm.get(k).and_then(JsValue::as_str).map(str::to_owned) {
            if let Some(canon) = crate::machine_spec::normalize_computer_os(Some(&raw)) {
                if raw != canon {
                    vm.set(k, canon);
                    changed = true;
                }
            }
        }
    }
    let slot_family = record_computer_os_family(vm);
    if slot_family != "darwin" {
        if let Some(JsValue::Object(fp)) = vm.get_mut("fingerprint") {
            let fp_os = fp
                .get("os_family")
                .and_then(JsValue::as_str)
                .map(normalize_os_family)
                .unwrap_or("");
            if !slot_family.is_empty() && fp_os != "darwin" && fp.remove("macos_persona").is_some()
            {
                changed = true;
            }
        }
    }
    changed
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ensured {
    pub profile: Option<JsObject>,
    pub changed: bool,
    pub account_changed: bool,
    pub legacy_preserved: bool,
}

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
    let desired_os = {
        let rec = record_computer_os_family(vm);
        if !rec.is_empty() {
            rec.to_string()
        } else {
            let ex_os = normalize_os_family(&string_or_empty(ex("os_family")));
            if !ex_os.is_empty() {
                ex_os.to_string()
            } else {
                "linux".to_string()
            }
        }
    };
    let desired_arch = js_trim(&string_or_empty(nullish(&[
        vm.get("computer_arch"),
        ex("arch"),
    ])))
    .to_lowercase();
    let input = ProfileInput {
        account_uuid: hint_uuid,
        email: hint_email,
        reseed_nonce: next_nonce,
        fallback_seed,
        pepper: pepper.to_string(),
        os_family: desired_os.clone(),
        arch: desired_arch,
        three_os: true,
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
    // Avoid post-login machine swap: when an existing slot already has a complete computer
    // identity and logs into an account (ephemeral -> bound, or account change) without
    // forceReseed, keep the slot's existing computer OS/hardware/hostname/username/home/kernel
    // and only update the account-bound cryptographic seeds!
    if complete && !force {
        if let Some(JsValue::Object(prev)) = &existing {
            let prev_os = normalize_os_family(&string_or_empty(prev.get("os_family")));
            if prev_os == desired_os {
                let mut kept = prev.clone();
                for k in [
                    "ephemeral",
                    "account_key",
                    "reseed_nonce",
                    "device_id",
                    "machine_id",
                    "cwd_seed",
                    "tool_id_seed",
                    "session_id_seed",
                ] {
                    if let Some(v) = profile.get(k) {
                        kept.set(k, v.clone());
                    }
                }
                if let Some(JsValue::Object(new_git)) = profile.get("git_persona") {
                    let mut g = match kept.get("git_persona") {
                        Some(JsValue::Object(old_g)) => old_g.clone(),
                        _ => new_git.clone(),
                    };
                    if let Some(seed) = new_git.get("feistel_seed") {
                        g.set("feistel_seed", seed.clone());
                    }
                    kept.set("git_persona", g);
                }
                let tz = valid_timezone(&string_or_empty(nullish(&[
                    h("timezoneHint"),
                    h("timezone"),
                ])));
                if !tz.is_empty() {
                    kept.set("timezone", tz);
                }
                profile = kept;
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
    let os_family = normalize_os_family(&raw_os);
    if os_family.is_empty() {
        return None;
    }
    let or_default = |k: &str, d: &str| -> JsValue {
        cloned
            .get(k)
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or_else(|| JsValue::from(d))
    };
    let (platform, platform_raw, deploy, stainless_os, path_sep) = match os_family {
        "darwin" => ("macos", "darwin", "unknown-darwin", "MacOS", "/"),
        "win32" => ("windows", "win32", "unknown-win32", "Windows", "\\"),
        _ => ("linux", "linux", "unknown-linux", "Linux", "/"),
    };
    let claude_dir = or_default("claude_config_dir", &format!("{home}{path_sep}.claude"));
    let work_root = or_default("work_root", &format!("{home}{path_sep}work"));
    let mut out = cloned;
    out.set("schema", SLOT_MACHINE_PROFILE_SCHEMA);
    out.set("ephemeral", ephemeral);
    out.set("account_key", account_key);
    out.set("reseed_nonce", nonce);
    out.set("os_family", os_family);
    out.set("platform", platform);
    out.set("platform_raw", platform_raw);
    out.set("deployment_environment", deploy);
    out.set("stainless_os", stainless_os);
    out.set("path_sep", path_sep);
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
    if let Some(pm) = out
        .get("package_managers")
        .and_then(JsValue::as_str)
        .map(str::to_owned)
    {
        out.set("package_managers", sanitize_official_package_managers(&pm));
    }
    if let Some(rt) = out
        .get("runtimes")
        .and_then(JsValue::as_str)
        .map(str::to_owned)
    {
        out.set("runtimes", sanitize_official_runtimes(&rt));
    }
    if os_family != "linux" {
        out.remove("linux_distro_id");
        out.remove("linux_distro_version");
        out.remove("linux_kernel");
    }
    let mut g = prev_git;
    g.set("feistel_seed", pick(&git, "git-commit-feistel-seed-v1"));
    out.set("git_persona", g);
    Some(out)
}
