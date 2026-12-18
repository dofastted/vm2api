//! Files projected into a slot's computer directory that the earlier
//! packages left open — identity/slot-computer.mjs:
//! `sanitizeSlotPresetObject` (:537) + `syncSlotIdentityTimezoneAndPreset`
//! (:624: `system/etc/claude-code/managed-settings.d/10-slot-preset.json`,
//! `system/etc/{timezone,localtime}`), `renderSlotPasswdGroupContent` (:343) +
//! `ensureDockerSlotPasswdFiles` (:484: `runtime-etc/{passwd,group}` of a
//! custom-username Docker slot, bound `:ro` over `/etc/passwd` / `/etc/group`).
//!
//! Every file is written the Node way: temp + rename, mode 0644, directories
//! 0755 (an existing timezone / localtime file is rewritten in place so a
//! single-file bind mount keeps its inode).

use std::fs;
use std::path::Path;

use crate::env::SlotEnv;
use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};
use crate::jscompat_local::path as jspath;
use crate::kind::{
    DEFAULT_SLOT_USER, ModeOpts, guest_safe_locale, is_kvm_runtime, is_valid_slot_username,
    slot_home, slot_user, str_or_empty,
};
use crate::machine_profile::valid_timezone;

use super::computer::fingerprint_dir;
use super::profile::{nullish, string_nullish, string_or_empty};
use super::unified::{
    ZONEINFO_ROOT, overwrite_in_place_or_create, sync_computer_system_timezone,
    write_file_atomic_mode_644,
};
use super::workstation::STANDARD_LOCALE;

pub const FORBIDDEN_PRESET_ENV_KEYS: [&str; 13] = [
    "CLAUDE_CODE_ATTRIBUTION_HEADER",
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_GATEWAY_HINT_HEADERS",
    "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
    "CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS",
    "DISABLE_AUTOUPDATER",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_UNIX_SOCKET",
];
const ALLOWED_PRESET_ENV_KEYS: [&str; 5] =
    ["TZ", "LANG", "LC_ALL", "DISABLE_TELEMETRY", "DO_NOT_TRACK"];

/// `sanitizeSlotPresetObject(existing, { timezone, locale, telemetryEnabled })`.
pub fn sanitize_slot_preset_object(
    existing: Option<&JsValue>,
    timezone: &str,
    locale: &str,
    telemetry_enabled: Option<bool>,
) -> JsObject {
    let base = match existing {
        Some(JsValue::Object(o)) => o.clone(),
        _ => JsObject::new(),
    };
    let theme = match base.get("theme") {
        Some(JsValue::String(s)) if !js_trim(s).is_empty() => js_trim(s).to_string(),
        _ => "dark".to_string(),
    };
    let prev_env = match base.get("env") {
        Some(JsValue::Object(o)) => o.clone(),
        _ => JsObject::new(),
    };
    let mut env = JsObject::new();
    for (k, v) in prev_env.iter() {
        if FORBIDDEN_PRESET_ENV_KEYS.contains(&k) || !ALLOWED_PRESET_ENV_KEYS.contains(&k) {
            continue;
        }
        if (k == "DISABLE_TELEMETRY" || k == "DO_NOT_TRACK") && v.as_str() != Some("1") {
            continue;
        }
        if let JsValue::String(s) = v {
            if !js_trim(s).is_empty() {
                env.set(k, s.as_str());
            }
        }
    }
    env.set("TZ", timezone);
    env.set("LANG", locale);
    env.set("LC_ALL", locale);
    match telemetry_enabled {
        Some(true) => {
            env.remove("DISABLE_TELEMETRY");
            env.remove("DO_NOT_TRACK");
        }
        Some(false) => {
            env.set("DISABLE_TELEMETRY", "1");
            env.set("DO_NOT_TRACK", "1");
        }
        None => {
            if !prev_env.contains_key("DISABLE_TELEMETRY")
                && !prev_env.contains_key("DO_NOT_TRACK")
                && prev_env.is_empty()
            {
                env.set("DISABLE_TELEMETRY", "1");
                env.set("DO_NOT_TRACK", "1");
            }
        }
    }
    let mut out = JsObject::new();
    out.set("theme", theme);
    out.set("env", env);
    out
}

fn safe_tz(zone: &str) -> bool {
    !zone.is_empty()
        && zone.split('/').all(|seg| {
            !seg.is_empty()
                && seg
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'+' | b'-'))
        })
}

/// Options of [`sync_slot_identity_timezone_and_preset`] (`opts` in Node).
#[derive(Clone, Debug, Default)]
pub struct PresetOpts<'a> {
    pub timezone: Option<&'a JsValue>,
    pub locale: Option<&'a JsValue>,
    pub telemetry_enabled: Option<bool>,
    /// `opts.zoneinfoRoot || '/usr/share/zoneinfo'`.
    pub zoneinfo_root: Option<String>,
}

/// `syncSlotIdentityTimezoneAndPreset(projectRoot, vm, opts)`.
pub fn sync_slot_identity_timezone_and_preset(
    project_root: &str,
    vm: &JsValue,
    opts: &PresetOpts<'_>,
) -> JsObject {
    let mut out = JsObject::new();
    let id = vm
        .get("id")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string);
    let Some(id) = id.filter(|_| !project_root.is_empty()) else {
        out.set("ok", false);
        out.set("skipped", true);
        out.set("reason", "vm_required");
        return out;
    };
    let fp = vm.get("fingerprint");
    let mp = vm.get("machine_profile");
    let zone = valid_timezone(&string_or_empty(nullish(&[
        opts.timezone,
        vm.get("timezone"),
        fp.and_then(|f| f.get("timezone")),
        mp.and_then(|m| m.get("timezone")),
    ])));
    if zone.is_empty() || !safe_tz(&zone) || zone.contains("..") {
        out.set("ok", false);
        out.set("skipped", true);
        out.set("reason", "invalid_timezone");
        return out;
    }
    let empty = JsValue::String(String::new());
    let locale = js_trim(&string_nullish(nullish(&[
        opts.locale,
        vm.get("locale"),
        fp.and_then(|f| f.get("locale")),
        mp.and_then(|m| m.get("locale")),
        Some(&empty),
    ])))
    .to_string();
    let locale = if locale.is_empty() {
        STANDARD_LOCALE.to_string()
    } else {
        locale
    };
    let comp = fingerprint_dir(project_root, &id);
    let preset_dir = jspath::join(&[&comp, "system", "etc", "claude-code", "managed-settings.d"]);
    let preset_path = jspath::join(&[&preset_dir, "10-slot-preset.json"]);
    let prev_raw = fs::read(&preset_path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let existing = jsjson::parse(&prev_raw).ok();
    let telemetry = opts.telemetry_enabled.or_else(|| {
        match vm
            .get("seed_policy")
            .and_then(|p| p.get("telemetry_disabled"))
        {
            Some(JsValue::Bool(b)) => Some(!*b),
            _ => None,
        }
    });
    // The preset's `LANG` / `LC_ALL` override the guest process env, so they carry the
    // locale the guest image can load; `locale` (returned below) stays the slot's tag.
    let env_locale = guest_safe_locale(&str_or_empty(vm.get("kernel")), &locale);
    let next = sanitize_slot_preset_object(existing.as_ref(), &zone, &env_locale, telemetry);
    let next_raw = format!("{}\n", jsjson::stringify_pretty(&JsValue::Object(next)));
    let preset_changed = prev_raw != next_raw;
    if preset_changed || !Path::new(&preset_path).exists() {
        let _ = super::mkdir_p_755(&preset_dir);
        let _ = fs::set_permissions(
            &preset_dir,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        );
        let _ = write_file_atomic_mode_644(&preset_path, next_raw.as_bytes());
    }
    // A macOS computer's managed settings also live where Claude Code looks on a Mac
    // (`/Library/Application Support/ClaudeCode`, mounted read-only from `system/Library`).
    if Path::new(&jspath::join(&[&comp, "macos_persona.json"])).is_file() {
        let mac_dir = jspath::join(&[
            &comp,
            "system",
            "Library",
            "Application Support",
            "ClaudeCode",
            "managed-settings.d",
        ]);
        let mac_path = jspath::join(&[&mac_dir, "10-slot-preset.json"]);
        if fs::read(&mac_path).ok().as_deref() != Some(next_raw.as_bytes()) {
            let _ = super::mkdir_p_755(&mac_dir);
            let _ = write_file_atomic_mode_644(&mac_path, next_raw.as_bytes());
        }
    }
    let zoneinfo = opts
        .zoneinfo_root
        .clone()
        .filter(|z| !z.is_empty())
        .unwrap_or_else(|| ZONEINFO_ROOT.to_string());
    let tz = sync_computer_system_timezone(&comp, &zone, &zoneinfo);
    let flag = |k: &str| tz.get(k) == Some(&JsValue::Bool(true));
    let running_docker =
        vm.get("status").and_then(JsValue::as_str) == Some("running") && !is_kvm_runtime(vm);
    out.set("ok", true);
    out.set("timezone", zone);
    out.set("locale", locale);
    out.set("presetPath", preset_path);
    for (k, v) in [
        ("timezonePath", "timezonePath"),
        ("localtimePath", "localtimePath"),
    ] {
        if let Some(p) = tz.get(v) {
            out.set(k, p.clone());
        }
    }
    out.set("presetChanged", preset_changed);
    out.set("timezoneChanged", flag("timezoneChanged"));
    out.set("localtimeWritten", flag("localtimeWritten"));
    out.set("localtimeChanged", flag("localtimeChanged"));
    out.set(
        "restart_recommended_for_tz",
        running_docker && (flag("timezoneChanged") || flag("localtimeChanged")),
    );
    out
}

const DEFAULT_DEBIAN_PASSWD_LINES: [&str; 20] = [
    "root:x:0:0:root:/root:/bin/bash",
    "daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin",
    "bin:x:2:2:bin:/bin:/usr/sbin/nologin",
    "sys:x:3:3:sys:/dev:/usr/sbin/nologin",
    "sync:x:4:65534:sync:/bin:/bin/sync",
    "games:x:5:60:games:/usr/games:/usr/sbin/nologin",
    "man:x:6:12:man:/var/cache/man:/usr/sbin/nologin",
    "lp:x:7:7:lp:/var/spool/lpd:/usr/sbin/nologin",
    "mail:x:8:8:mail:/var/mail:/usr/sbin/nologin",
    "news:x:9:9:news:/var/spool/news:/usr/sbin/nologin",
    "uucp:x:10:10:uucp:/var/spool/uucp:/usr/sbin/nologin",
    "proxy:x:13:13:proxy:/bin:/usr/sbin/nologin",
    "www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin",
    "backup:x:34:34:backup:/var/backups:/usr/sbin/nologin",
    "list:x:38:38:Mailing List Manager:/var/list:/usr/sbin/nologin",
    "irc:x:39:39:ircd:/run/ircd:/usr/sbin/nologin",
    "_apt:x:42:65534::/nonexistent:/usr/sbin/nologin",
    "nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin",
    "messagebus:x:100:101::/nonexistent:/usr/sbin/nologin",
    "sshd:x:101:65534::/run/sshd:/usr/sbin/nologin",
];

const DEFAULT_DEBIAN_GROUP_LINES: [&str; 39] = [
    "root:x:0:",
    "daemon:x:1:",
    "bin:x:2:",
    "sys:x:3:",
    "adm:x:4:",
    "tty:x:5:",
    "disk:x:6:",
    "lp:x:7:",
    "mail:x:8:",
    "news:x:9:",
    "uucp:x:10:",
    "man:x:12:",
    "proxy:x:13:",
    "kmem:x:15:",
    "dialout:x:20:",
    "fax:x:21:",
    "voice:x:22:",
    "cdrom:x:24:",
    "floppy:x:25:",
    "tape:x:26:",
    "sudo:x:27:",
    "audio:x:29:",
    "dip:x:30:",
    "www-data:x:33:",
    "backup:x:34:",
    "operator:x:37:",
    "list:x:38:",
    "irc:x:39:",
    "src:x:40:",
    "shadow:x:42:",
    "utmp:x:43:",
    "video:x:44:",
    "sasl:x:45:",
    "plugdev:x:46:",
    "staff:x:50:",
    "games:x:60:",
    "users:x:100:",
    "messagebus:x:101:",
    "nogroup:x:65534:",
];

/// `Number(v)` as an id: integer in `1..=0x7fffffff`.
fn id_number(v: &JsValue) -> Option<String> {
    let n = crate::engine::js_number(Some(v));
    (n.is_finite() && n.fract() == 0.0 && n > 0.0 && n <= 2_147_483_647.0)
        .then(|| crate::jscompat_local::json::js_number_to_string(n))
}

fn base_lines(text: &str, default: &[&str]) -> Vec<String> {
    if text.is_empty() {
        return default.iter().map(|s| s.to_string()).collect();
    }
    text.replace("\r\n", "\n")
        .split('\n')
        .map(|l| js_trim(l).to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// `renderSlotPasswdGroupContent({ username, uid, gid, homeDir, basePasswd, baseGroup })`
/// → `(passwd, group)`; `Err` = Node's thrown message.
pub fn render_slot_passwd_group_content(
    username: &str,
    uid: &JsValue,
    gid: &JsValue,
    home_dir: &str,
    base_passwd: &str,
    base_group: &str,
) -> Result<(String, String), String> {
    let user = js_trim(username).to_string();
    if user != DEFAULT_SLOT_USER && !is_valid_slot_username(&JsValue::from(user.as_str())) {
        return Err(format!(
            "invalid slot username for passwd/group rendering: {user}"
        ));
    }
    let u = id_number(uid).ok_or_else(|| format!("invalid slot uid: {}", uid.to_js_string()))?;
    let g = id_number(gid).ok_or_else(|| format!("invalid slot gid: {}", gid.to_js_string()))?;
    let home = {
        let h = js_trim(home_dir).to_string();
        if h.is_empty() {
            format!("/home/{user}")
        } else {
            h
        }
    };
    if !home.starts_with('/') || home.contains([':', '\r', '\n', '\0']) {
        return Err(format!("invalid slot homeDir: {home}"));
    }
    let mut pw: Vec<String> = Vec::new();
    for line in base_lines(base_passwd, &DEFAULT_DEBIAN_PASSWD_LINES) {
        let p: Vec<&str> = line.split(':').collect();
        if p.len() < 7 {
            continue;
        }
        if p[0] == DEFAULT_SLOT_USER || p[0] == user || p[2] == "999" || p[3] == "987" || p[2] == u
        {
            continue;
        }
        pw.push(line.clone());
    }
    pw.push(format!("{user}:x:{u}:{g}::{home}:/bin/bash"));
    let mut gr: Vec<String> = Vec::new();
    for line in base_lines(base_group, &DEFAULT_DEBIAN_GROUP_LINES) {
        let p: Vec<&str> = line.split(':').collect();
        if p.len() < 4 {
            continue;
        }
        if p[0] == DEFAULT_SLOT_USER || p[0] == user || p[2] == "987" || p[2] == g {
            continue;
        }
        let members: Vec<&str> = if p[3].is_empty() {
            Vec::new()
        } else {
            p[3].split(',')
                .map(js_trim)
                .filter(|m| !m.is_empty() && *m != DEFAULT_SLOT_USER && *m != user)
                .collect()
        };
        gr.push(format!("{}:{}:{}:{}", p[0], p[1], p[2], members.join(",")));
    }
    gr.push(format!("{user}:x:{g}:"));
    Ok((
        format!("{}\n", pw.join("\n")),
        format!("{}\n", gr.join("\n")),
    ))
}

/// `ensureDockerSlotPasswdFiles(projectRoot, vm, { uid, gid, basePasswd, baseGroup })`:
/// `vms/<id>/kvm/fingerprint/runtime-etc/{passwd,group}` (dir 0755, files 0644).
pub fn ensure_docker_slot_passwd_files(
    project_root: &str,
    vm: &JsValue,
    uid: &JsValue,
    gid: &JsValue,
    base_passwd: &str,
    base_group: &str,
    env: &SlotEnv,
) -> Result<JsObject, String> {
    let id = vm
        .get("id")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string);
    let Some(id) = id.filter(|_| !project_root.is_empty()) else {
        return Err("projectRoot and vm id required".into());
    };
    let opts = ModeOpts::default();
    let user = slot_user(vm, &opts, env);
    let home = slot_home(vm, &opts, env);
    let (passwd, group) =
        render_slot_passwd_group_content(&user, uid, gid, &home, base_passwd, base_group)?;
    let dir = jspath::join(&[&fingerprint_dir(project_root, &id), "runtime-etc"]);
    super::mkdir_p_755(&dir).map_err(|e| e.to_string())?;
    fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .map_err(|e| e.to_string())?;
    let passwd_path = jspath::join(&[&dir, "passwd"]);
    let group_path = jspath::join(&[&dir, "group"]);
    // Docker bind-mounts these as `/etc/passwd` / `/etc/group`. A path that is missing at
    // `docker run` time is created as a *directory* by the daemon, and an interrupted creator can
    // leave one behind: replace any non-regular file instead of failing the rename, so the slot
    // does not stay offline (`runtime_start_failed`).
    overwrite_in_place_or_create(&passwd_path, passwd.as_bytes()).map_err(|e| e.to_string())?;
    overwrite_in_place_or_create(&group_path, group.as_bytes()).map_err(|e| e.to_string())?;
    let mut out = JsObject::new();
    out.set("dir", dir);
    out.set("passwdPath", passwd_path);
    out.set("groupPath", group_path);
    out.set("username", user);
    out.set("uid", crate::engine::js_number(Some(uid)));
    out.set("gid", crate::engine::js_number(Some(gid)));
    out.set("homeDir", home);
    Ok(out)
}

#[cfg(test)]
mod runtime_etc_tests {
    use super::*;

    /// A directory left at `runtime-etc/passwd` / `group` (Docker creates one when the bind
    /// source is missing at `docker run`) must be replaced by the regular file, not fail the
    /// write and keep the slot offline.
    #[test]
    fn passwd_files_replace_a_stale_directory() {
        let root = std::env::temp_dir().join(format!(
            "vm2-runtime-etc-{}-{}",
            std::process::id(),
            crate::util::random_hex(4).unwrap()
        ));
        let root_s = root.to_string_lossy().to_string();
        let vm = JsValue::Object(
            JsObject::new()
                .with("id", "vm-07")
                .with("fingerprint", JsObject::new().with("username", "alice")),
        );
        let etc = jspath::join(&[&fingerprint_dir(&root_s, "vm-07"), "runtime-etc"]);
        for name in ["passwd", "group"] {
            let p = Path::new(&etc).join(name);
            fs::create_dir_all(p.join("leftover")).unwrap();
            fs::write(p.join("leftover").join("x"), b"x").unwrap();
        }
        let env = SlotEnv::empty();
        let out = ensure_docker_slot_passwd_files(
            &root_s,
            &vm,
            &JsValue::from(10007.0),
            &JsValue::from(987.0),
            "",
            "",
            &env,
        )
        .expect("stale directories must be replaced");
        for key in ["passwdPath", "groupPath"] {
            let p = out.get(key).map(JsValue::to_js_string).unwrap();
            let meta = fs::symlink_metadata(&p).unwrap();
            assert!(meta.is_file(), "{key} must be a regular file");
        }
        let passwd = fs::read_to_string(Path::new(&etc).join("passwd")).unwrap();
        assert!(passwd.contains("alice:x:10007:987:"), "{passwd}");
        // A second run keeps it a regular file (inode-preserving overwrite).
        ensure_docker_slot_passwd_files(
            &root_s,
            &vm,
            &JsValue::from(10007.0),
            &JsValue::from(987.0),
            "",
            "",
            &env,
        )
        .unwrap();
        assert!(
            fs::symlink_metadata(Path::new(&etc).join("group"))
                .unwrap()
                .is_file()
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// The preset's `LANG` / `LC_ALL` follow what the guest image can load (bash warns
    /// `setlocale: LC_ALL: cannot change locale` otherwise); the slot's locale tag is kept.
    #[test]
    fn preset_locale_env_is_guest_safe_and_slot_locale_is_kept() {
        let root = std::env::temp_dir().join(format!(
            "vm2-preset-locale-{}-{}",
            std::process::id(),
            crate::util::random_hex(4).unwrap()
        ));
        let root_s = root.to_string_lossy().to_string();
        let opts = PresetOpts {
            zoneinfo_root: Some("/nonexistent-zoneinfo".into()),
            ..PresetOpts::default()
        };
        for (i, (kernel, locale, want)) in [
            ("debian-12", "en_US.UTF-8", "C.UTF-8"),
            ("ubuntu-24.04", "en_US.UTF-8", "C.UTF-8"),
            ("archlinux", "zh_CN.UTF-8", "C.UTF-8"),
            ("fedora-41", "ja_JP.UTF-8", "C.UTF-8"),
            ("crag-debian13", "en_US.UTF-8", "en_US.UTF-8"),
            ("crag-debian13", "ja_JP.UTF-8", "C.UTF-8"),
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("vm-loc-{i}");
            let vm = JsValue::Object(
                JsObject::new()
                    .with("id", id.as_str())
                    .with("kernel", kernel)
                    .with("timezone", "UTC")
                    .with("locale", locale),
            );
            let comp = fingerprint_dir(&root_s, &id);
            fs::create_dir_all(&comp).unwrap();
            fs::write(jspath::join(&[&comp, "macos_persona.json"]), "{}").unwrap();
            let out = sync_slot_identity_timezone_and_preset(&root_s, &vm, &opts);
            assert_eq!(out.get("locale"), Some(&JsValue::from(locale)), "{kernel}");
            for rel in [
                "system/etc/claude-code/managed-settings.d/10-slot-preset.json",
                "system/Library/Application Support/ClaudeCode/managed-settings.d/10-slot-preset.json",
            ] {
                let raw = fs::read_to_string(jspath::join(&[&comp, rel])).unwrap();
                let env = jsjson::parse(&raw).unwrap().get("env").cloned().unwrap();
                assert_eq!(
                    env.get("LANG"),
                    Some(&JsValue::from(want)),
                    "{kernel} {rel}"
                );
                assert_eq!(
                    env.get("LC_ALL"),
                    Some(&JsValue::from(want)),
                    "{kernel} {rel}"
                );
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// A macOS computer gets the slot preset under `system/Library/Application Support/
    /// ClaudeCode` too (mounted as `/Library`); a Linux computer does not.
    #[test]
    fn macos_computer_mirrors_the_preset_into_library() {
        let root = std::env::temp_dir().join(format!(
            "vm2-preset-mac-{}-{}",
            std::process::id(),
            crate::util::random_hex(4).unwrap()
        ));
        let root_s = root.to_string_lossy().to_string();
        let vm = JsValue::Object(
            JsObject::new()
                .with("id", "vm-07")
                .with("timezone", "Asia/Tokyo")
                .with("locale", "ja_JP.UTF-8"),
        );
        let comp = fingerprint_dir(&root_s, "vm-07");
        let lib = jspath::join(&[
            &comp,
            "system/Library/Application Support/ClaudeCode/managed-settings.d/10-slot-preset.json",
        ]);
        let etc = jspath::join(&[
            &comp,
            "system/etc/claude-code/managed-settings.d/10-slot-preset.json",
        ]);
        let opts = PresetOpts {
            zoneinfo_root: Some("/nonexistent-zoneinfo".into()),
            ..PresetOpts::default()
        };
        fs::create_dir_all(&comp).unwrap();
        sync_slot_identity_timezone_and_preset(&root_s, &vm, &opts);
        assert!(Path::new(&etc).is_file());
        assert!(!Path::new(&lib).exists());

        fs::write(jspath::join(&[&comp, "macos_persona.json"]), "{}").unwrap();
        sync_slot_identity_timezone_and_preset(&root_s, &vm, &opts);
        assert_eq!(fs::read(&lib).unwrap(), fs::read(&etc).unwrap());
        assert!(
            String::from_utf8(fs::read(&lib).unwrap())
                .unwrap()
                .contains("Asia/Tokyo")
        );
        let _ = fs::remove_dir_all(&root);
    }
}
