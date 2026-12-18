//! Slot seed files — port of `vm/slot-seed.mjs` (the single writer of a slot's
//! `cli-home/.claude/{settings.json, claude.setting, kin-seed.json}`) plus the two `slotHost(vm)`
//! halves it publishes through (`vm/slot-host.mjs` `seedFiles` / `syncSeed`, local and node).
//!
//! | Node | here |
//! |---|---|
//! | `readLocalSlotSeedFiles(slotDir)` :97 | [`read_local_slot_seed_files`] |
//! | `writeSlotSeedFiles(projectRoot, vm, seedPolicy, opts)` :140 | [`write_slot_seed_files`] |
//! | `initializeSlotSeedFiles(projectRoot, vm, host, opts)` :220 | [`initialize_slot_seed_files`] |
//! | `buildSlotSettingsEnv` / `applyRequiredSeedEnv` (protocol/seed-policy.mjs:80-116) | [`build_slot_settings_env`] |
//! | `buildKinSeedJson` (identity/workstation-profile.mjs:123) | [`build_kin_seed_json`] |
//! | `LOCAL_HOST.seedFiles` / `.syncSeed` (slot-host.mjs:313-324) | [`LocalSeedHost`] |
//! | `nodeHost(id).seedFiles` / `.syncSeed` (slot-host.mjs:363-386) | [`NodeSeedHost`] |
//!
//! Node walks the slot directory through `/proc/self/fd/<fd>/<name>` with `O_NOFOLLOW` at every
//! level; this port does the same walk with `openat(2)` / `mkdirat(2)` / `renameat(2)` on the same
//! directory descriptors (identical files, flags and order, no `/proc` needed). Each file is
//! replaced through an `O_EXCL` temp + fsync + rename, owned like Node (`runtimeFileOwner`, best
//! effort unless root). Tests: `tests/seed_golden.rs` (Node oracle, `tests/golden/seed.json`).

use crate::BoxFut;
use std::collections::HashMap;
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::{Arc, LazyLock};
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::{self as jsjson, JsObject, JsValue};
use vm2_slot::jscompat_local::path as jspath;
use vm2_slot::util::Clock;

/// The three seed files, in Node's order.
pub const SEED_FILES: [&str; 3] = ["settings.json", "claude.setting", "kin-seed.json"];
/// `NONESSENTIAL_TRAFFIC_ENV_KEY`.
pub const NONESSENTIAL_TRAFFIC_ENV_KEY: &str = "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC";
/// `OFFICIAL_CLI_VERSION` (identity/vm-identity.mjs:23).
pub const OFFICIAL_CLI_VERSION: &str = "2.1.337";
/// `KIN_SEED_SCHEMA`.
pub const KIN_SEED_SCHEMA: &str = "kin-seed/2";
const MAX_SEED: u64 = 1 << 20;

/// A thrown seed error: `code` is the Node error's `.code` (`seed_publish_failed`, an errno
/// name, …; `None` = a plain `Error`), `name` the JS error class (`Error` / `SyntaxError`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeedError {
    pub name: &'static str,
    pub code: Option<String>,
    pub message: String,
}

impl SeedError {
    pub fn plain(message: &str) -> Self {
        Self {
            name: "Error",
            code: None,
            message: message.into(),
        }
    }
    pub fn coded(code: &str, message: &str) -> Self {
        Self {
            name: "Error",
            code: Some(code.into()),
            message: message.into(),
        }
    }
    fn syntax(message: String) -> Self {
        Self {
            name: "SyntaxError",
            code: None,
            message,
        }
    }
    fn io(e: std::io::Error, syscall: &str, path: &str) -> Self {
        let code = errno_code(&e);
        Self {
            name: "Error",
            message: format!(
                "{}: {e}, {syscall} '{path}'",
                code.as_deref().unwrap_or("EIO")
            ),
            code,
        }
    }
    /// `thrown?.code || phase` (kernel-install.mjs:909): the code a failed seed step reports.
    pub fn code_or(&self, phase: &str) -> String {
        self.code
            .clone()
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| phase.to_owned())
    }
}

impl std::fmt::Display for SeedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Node's `error.code` for an OS error (the errno name).
pub fn errno_code(e: &std::io::Error) -> Option<String> {
    let n = e.raw_os_error()?;
    let name = match n {
        libc::ENOENT => "ENOENT",
        libc::ENOTDIR => "ENOTDIR",
        libc::ELOOP => "ELOOP",
        libc::EACCES => "EACCES",
        libc::EPERM => "EPERM",
        libc::EEXIST => "EEXIST",
        libc::EISDIR => "EISDIR",
        libc::ENOSPC => "ENOSPC",
        libc::EROFS => "EROFS",
        libc::EIO => "EIO",
        libc::EBADF => "EBADF",
        libc::EINVAL => "EINVAL",
        libc::EMFILE => "EMFILE",
        libc::ENFILE => "ENFILE",
        libc::ENAMETOOLONG => "ENAMETOOLONG",
        libc::EBUSY => "EBUSY",
        libc::EAGAIN => "EAGAIN",
        libc::EXDEV => "EXDEV",
        libc::ENOTEMPTY => "ENOTEMPTY",
        libc::EDQUOT => "EDQUOT",
        _ => return Some(format!("E{n}")),
    };
    Some(name.into())
}

fn cstr(s: &str) -> std::io::Result<CString> {
    CString::new(s).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))
}

fn open_at(dir: Option<&OwnedFd>, name: &str, flags: i32, mode: u32) -> std::io::Result<OwnedFd> {
    let c = cstr(name)?;
    let at = dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd());
    // SAFETY: `c` is a valid NUL-terminated path and `at` a valid descriptor (or AT_FDCWD).
    let fd = unsafe {
        libc::openat(
            at,
            c.as_ptr(),
            flags | libc::O_CLOEXEC,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by openat and is owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn check(rc: libc::c_int) -> std::io::Result<()> {
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

const DIR_FLAGS: i32 = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;

/// Who the seed files belong to (`runtimeFileOwner(vm)`), and whether a failed chown is fatal.
#[derive(Clone, Copy, Debug)]
pub struct SeedOwner {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub root: bool,
}

impl SeedOwner {
    pub fn of(vm: &JsValue, env: &SlotEnv) -> Self {
        let (uid, gid) = vm2_slot::owner::runtime_file_owner(vm, env).chown_ids();
        Self {
            uid,
            gid,
            root: vm2_slot::util::running_as_root(),
        }
    }

    /// `setSeedOwner(fd, vm)`: `fchown`, errors ignored unless running as root.
    fn apply(&self, fd: &OwnedFd) -> std::io::Result<()> {
        let u = self.uid.unwrap_or(u32::MAX) as libc::uid_t;
        let g = self.gid.unwrap_or(u32::MAX) as libc::gid_t;
        // SAFETY: plain syscall on an owned descriptor.
        match check(unsafe { libc::fchown(fd.as_raw_fd(), u, g) }) {
            Err(e) if self.root => Err(e),
            _ => Ok(()),
        }
    }
}

/// `withSeedDirectory(slotDir, create, fn, vm)`: open `slotDir/cli-home/.claude` level by
/// level (`O_NOFOLLOW`), creating `cli-home` / `.claude` (0700, slot-owned) when `create`.
fn with_seed_directory<T>(
    slot_dir: &str,
    create: bool,
    owner: Option<&SeedOwner>,
    f: impl FnOnce(&OwnedFd) -> Result<T, SeedError>,
) -> Result<T, SeedError> {
    if create {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(slot_dir)
            .map_err(|e| SeedError::io(e, "mkdir", slot_dir))?;
    }
    let mut fd =
        open_at(None, slot_dir, DIR_FLAGS, 0).map_err(|e| SeedError::io(e, "open", slot_dir))?;
    let mut path = slot_dir.to_owned();
    let mut handles = Vec::new();
    for name in ["cli-home", ".claude"] {
        path = jspath::join(&[&path, name]);
        let mut created = false;
        if create {
            let c = cstr(name).map_err(|e| SeedError::io(e, "mkdir", &path))?;
            // SAFETY: valid descriptor and NUL-terminated name.
            match check(unsafe { libc::mkdirat(fd.as_raw_fd(), c.as_ptr(), 0o700) }) {
                Ok(()) => created = true,
                Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {}
                Err(e) => return Err(SeedError::io(e, "mkdir", &path)),
            }
        }
        let next =
            open_at(Some(&fd), name, DIR_FLAGS, 0).map_err(|e| SeedError::io(e, "open", &path))?;
        handles.push(std::mem::replace(&mut fd, next));
        if created {
            if let Some(o) = owner {
                o.apply(&fd)
                    .map_err(|e| SeedError::io(e, "fchown", &path))?;
            }
        }
    }
    let r = f(&fd)?;
    if create {
        // SAFETY: plain syscall on an owned descriptor.
        check(unsafe { libc::fsync(fd.as_raw_fd()) })
            .map_err(|e| SeedError::io(e, "fsync", &path))?;
    }
    drop(handles);
    Ok(r)
}

/// `readSeedFile(dir, name)`: `None` when missing; anything but a regular file ≤ 1 MiB fails.
fn read_seed_file(dir: &OwnedFd, name: &str) -> Result<Option<String>, SeedError> {
    let fd = match open_at(
        Some(dir),
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    ) {
        Ok(fd) => fd,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
        Err(e) => return Err(SeedError::io(e, "open", name)),
    };
    let file = std::fs::File::from(fd);
    let meta = file
        .metadata()
        .map_err(|e| SeedError::io(e, "fstat", name))?;
    if !meta.is_file() || meta.len() > MAX_SEED {
        return Err(SeedError::plain("seed_file_invalid"));
    }
    let cap = (meta.len() + 1).min(MAX_SEED + 1) as usize;
    let mut buf = vec![0u8; cap];
    let mut count = 0usize;
    use std::os::unix::fs::FileExt;
    while count < cap {
        match file.read_at(&mut buf[count..], count as u64) {
            Ok(0) => break,
            Ok(n) => count += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(SeedError::io(e, "read", name)),
        }
    }
    if count as u64 > MAX_SEED {
        return Err(SeedError::plain("seed_file_too_large"));
    }
    Ok(Some(String::from_utf8_lossy(&buf[..count]).into_owned()))
}

/// `readLocalSlotSeedFiles(slotDir)` → `{ 'settings.json': text|null, … }`.
pub fn read_local_slot_seed_files(slot_dir: &str) -> Result<JsObject, SeedError> {
    let r = with_seed_directory(slot_dir, false, None, |dir| {
        let mut o = JsObject::new();
        for name in SEED_FILES {
            o.set(
                name,
                read_seed_file(dir, name)?.map_or(JsValue::Null, JsValue::from),
            );
        }
        Ok(o)
    });
    match r {
        Err(e) if e.code.as_deref() == Some("ENOENT") => Ok(SEED_FILES
            .iter()
            .fold(JsObject::new(), |o, n| o.with(*n, JsValue::Null))),
        other => other,
    }
}

/// `replaceSeedFile(dir, name, body, vm)`.
fn replace_seed_file(
    dir: &OwnedFd,
    name: &str,
    body: &str,
    owner: &SeedOwner,
) -> Result<(), SeedError> {
    let tmp = format!(
        ".seed-{}.tmp",
        vm2_slot::util::random_hex(12).map_err(|e| SeedError::io(e, "open", name))?
    );
    let res = (|| {
        let fd = open_at(
            Some(dir),
            &tmp,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )
        .map_err(|e| SeedError::io(e, "open", &tmp))?;
        let mut file = std::fs::File::from(fd);
        std::io::Write::write_all(&mut file, body.as_bytes())
            .map_err(|e| SeedError::io(e, "write", &tmp))?;
        // SAFETY: plain syscalls on an owned descriptor.
        check(unsafe { libc::fchmod(file.as_raw_fd(), 0o600) })
            .map_err(|e| SeedError::io(e, "fchmod", &tmp))?;
        let fd: OwnedFd = file.into();
        owner
            .apply(&fd)
            .map_err(|e| SeedError::io(e, "fchown", &tmp))?;
        // SAFETY: as above.
        check(unsafe { libc::fsync(fd.as_raw_fd()) })
            .map_err(|e| SeedError::io(e, "fsync", &tmp))?;
        drop(fd);
        let (a, b) = (
            cstr(&tmp).map_err(|e| SeedError::io(e, "rename", &tmp))?,
            cstr(name).map_err(|e| SeedError::io(e, "rename", name))?,
        );
        // SAFETY: valid descriptors and NUL-terminated names.
        check(unsafe { libc::renameat(dir.as_raw_fd(), a.as_ptr(), dir.as_raw_fd(), b.as_ptr()) })
            .map_err(|e| SeedError::io(e, "rename", &tmp))
    })();
    if let Ok(c) = cstr(&tmp) {
        // SAFETY: valid descriptor and NUL-terminated name.
        let rc = unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), 0) };
        if rc < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::ENOENT) && res.is_ok() {
                return Err(SeedError::io(e, "unlink", &tmp));
            }
        }
    }
    res
}

// ------------------------------------------------------------------ policy helpers

/// `isTelemetryEnabled(pol)`.
pub fn is_telemetry_enabled(pol: &JsObject) -> bool {
    pol.get("telemetry_disabled") == Some(&JsValue::Bool(false))
}

/// `telemetryDisableNonessentialTraffic(routing)`.
pub fn telemetry_disable_nonessential_traffic(routing: &JsValue) -> bool {
    routing
        .get("telemetry")
        .and_then(|t| t.get("disable_nonessential_traffic"))
        == Some(&JsValue::Bool(true))
}

/// `{ ...v }` into `out` (objects, arrays and strings enumerate their own keys).
fn spread(out: &mut JsObject, v: Option<&JsValue>) {
    match v {
        Some(JsValue::Object(o)) => out.assign(o),
        Some(JsValue::Array(a)) => {
            for (i, x) in a.iter().enumerate() {
                out.set(i.to_string(), x.clone());
            }
        }
        Some(JsValue::String(s)) => {
            for (i, u) in s.encode_utf16().enumerate() {
                out.set(i.to_string(), String::from_utf16_lossy(&[u]));
            }
        }
        _ => {}
    }
}

/// `typeof v === 'object' && v` (object or array).
fn is_obj(v: Option<&JsValue>) -> bool {
    matches!(v, Some(JsValue::Object(_) | JsValue::Array(_)))
}

const TELEMETRY_KILL_ENV_KEYS: [&str; 3] = [
    "DISABLE_TELEMETRY",
    "DO_NOT_TRACK",
    "CLAUDE_CODE_DISABLE_TELEMETRY",
];

/// `buildSlotSettingsEnv(pol, { timezone, locale, extra, disableNonessentialTraffic })`.
///
/// Self-Probe invariant: NEVER inject or preserve any key in
/// `vm2_slot::identity::projection::FORBIDDEN_PRESET_ENV_KEYS` inside `~/.claude/settings.json`
/// (Claude Code merges user settings into `process.env` unconditionally, so forbidden keys
/// pollute `official_cc`, panel PTY, and CRAG telemetry companion processes).
pub fn build_slot_settings_env(
    pol: &JsObject,
    timezone: Option<&JsValue>,
    locale: Option<&JsValue>,
    extra: Option<&JsValue>,
    _disable_nonessential: bool,
) -> JsObject {
    let mut env = JsObject::new();
    if is_obj(extra) {
        spread(&mut env, extra);
    }
    if is_obj(pol.get("extra_env")) {
        spread(&mut env, pol.get("extra_env"));
    }
    for k in TELEMETRY_KILL_ENV_KEYS {
        env.remove(k);
    }
    for k in vm2_slot::identity::projection::FORBIDDEN_PRESET_ENV_KEYS {
        env.remove(k);
    }
    if let Some(tz) = timezone.filter(|v| v.truthy()) {
        env.set("TZ", tz.to_js_string());
    }
    if let Some(l) = locale.filter(|v| v.truthy()) {
        env.set("LANG", l.to_js_string());
        env.set("LC_ALL", l.to_js_string());
    }
    let enabled = is_telemetry_enabled(pol);
    if !enabled {
        env.set("DO_NOT_TRACK", "1");
        env.set("DISABLE_TELEMETRY", "1");
    } else {
        for k in TELEMETRY_KILL_ENV_KEYS {
            env.remove(k);
        }
    }
    // Re-enforce Self-Probe redline after all mutations.
    for k in vm2_slot::identity::projection::FORBIDDEN_PRESET_ENV_KEYS {
        env.remove(k);
    }
    env
}

fn first_truthy<'a>(vals: &[Option<&'a JsValue>]) -> Option<&'a JsValue> {
    vals.iter().flatten().copied().find(|v| v.truthy())
}

/// `buildKinSeedJson(vm, pol, { timezone, locale, cli_version })` (`seeded_at` = `now_iso`).
pub fn build_kin_seed_json(
    vm: &JsValue,
    pol: &JsObject,
    timezone: Option<&JsValue>,
    locale: Option<&JsValue>,
    cli_version: &str,
    now_iso: &str,
) -> JsObject {
    let linux_kernel = vm2_slot::identity::workstation::workstation_kernel(vm);
    let sku = vm2_slot::identity::workstation::workstation_sku_id(vm);
    let mp = vm.get("machine_profile").filter(|v| is_obj(Some(v)));
    let mp_get = |k: &str| mp.and_then(|m| m.get(k));
    let os_family = mp_get("os_family");
    let non_linux = os_family.is_some_and(|f| f.truthy() && f.as_str() != Some("linux"));
    let mut o = JsObject::new();
    o.set("schema", KIN_SEED_SCHEMA);
    o.set("pure", true);
    o.set(
        "kernel",
        first_truthy(&[vm.get("kernel")])
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    if !non_linux {
        let lk = mp_get("linux_kernel").filter(|v| v.truthy());
        match (os_family.and_then(JsValue::as_str), lk) {
            (Some("linux"), Some(k)) => o.set("linux_kernel", k.clone()),
            _ => o.set("linux_kernel", linux_kernel),
        }
    }
    o.set("workstation_sku", sku);
    if mp.is_some() {
        for k in ["os_family", "os_version", "stainless_os", "stainless_arch"] {
            if let Some(v) = mp_get(k) {
                o.set(k, v.clone());
            }
        }
    }
    o.set(
        "timezone",
        first_truthy(&[vm.get("timezone"), timezone, mp_get("timezone")])
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    o.set(
        "locale",
        first_truthy(&[vm.get("locale"), locale, mp_get("locale")])
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    o.set("seed_policy", pol.clone());
    o.set(
        "telemetry",
        if is_telemetry_enabled(pol) {
            "enabled"
        } else {
            "disabled"
        },
    );
    o.set(
        "cli_version",
        if cli_version.is_empty() {
            JsValue::Null
        } else {
            cli_version.into()
        },
    );
    o.set("seeded_at", now_iso);
    o
}

// ------------------------------------------------------------------ write

/// `writeSlotSeedFiles` options.
#[derive(Clone, Debug, Default)]
pub struct WriteOpts {
    /// `existingSettings` (`None` = undefined: read the local `settings.json`).
    pub existing_settings: Option<JsValue>,
    pub replace_env: bool,
    pub crag_native_telemetry: bool,
    pub routing: Option<JsValue>,
    pub disable_nonessential_traffic: Option<bool>,
}

/// What the writer needs from the process.
pub struct SeedCtx<'a> {
    pub project_root: &'a str,
    pub env: &'a SlotEnv,
    pub clock: &'a dyn Clock,
}

/// `resolveDisableNonessential(projectRoot, routing, override)`.
fn resolve_disable_nonessential(
    cx: &SeedCtx<'_>,
    routing: Option<&JsValue>,
    over: Option<bool>,
) -> bool {
    if let Some(b) = over {
        return b;
    }
    if let Some(r @ (JsValue::Object(_) | JsValue::Array(_))) = routing {
        return telemetry_disable_nonessential_traffic(r);
    }
    if cx.project_root.is_empty() {
        return false;
    }
    vm2_slot::kernel_config::read_routing_file(cx.project_root, cx.env)
        .is_some_and(|r| telemetry_disable_nonessential_traffic(&r))
}

fn parse_json(text: &str) -> Result<JsValue, SeedError> {
    jsjson::parse(text).map_err(|e| SeedError::syntax(format!("{e:?}")))
}

/// `writeSlotSeedFiles(projectRoot, vm, seedPolicy, opts)` → Node's result object
/// (`{ wrote, homeDir, seed_policy, settings, claude_setting, kin_seed }`).
pub fn write_slot_seed_files(
    cx: &SeedCtx<'_>,
    vm: &JsObject,
    seed_policy: Option<&JsObject>,
    opts: &WriteOpts,
) -> Result<JsObject, SeedError> {
    let vmv = JsValue::Object(vm.clone());
    let id = vm
        .get("id")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string);
    let Some(id) = id.filter(|_| !cx.project_root.is_empty()) else {
        return Ok(JsObject::new().with("wrote", false));
    };
    let partial = seed_policy.cloned().or_else(|| {
        vm.get("seed_policy")
            .filter(|v| v.truthy())
            .and_then(JsValue::as_object)
            .cloned()
    });
    let pol = vm2_slot::lifecycle::remove::default_seed_policy(partial.as_ref());
    let suppress =
        resolve_disable_nonessential(cx, opts.routing.as_ref(), opts.disable_nonessential_traffic);
    let home_dir = jspath::join(&[cx.project_root, "vms", &id, "cli-home"]);
    let slot_dir = jspath::dirname(&home_dir);
    let previous = match &opts.existing_settings {
        Some(v) => v.clone(),
        None => match read_local_slot_seed_files(&slot_dir)?.get("settings.json") {
            Some(JsValue::String(s)) => parse_json(s)?,
            _ => JsValue::Object(JsObject::new()),
        },
    };
    let JsValue::Object(previous) = previous else {
        return Err(SeedError::plain("seed_settings_invalid"));
    };
    let fp = vm.get("fingerprint");
    let timezone = first_truthy(&[vm.get("timezone"), fp.and_then(|f| f.get("timezone"))]).cloned();
    let locale = first_truthy(&[vm.get("locale"), fp.and_then(|f| f.get("locale"))])
        .cloned()
        .unwrap_or_else(|| "en_US.UTF-8".into());
    let over = pol
        .get("settings_json_override")
        .filter(|v| is_obj(Some(v)));
    let over_env = over.and_then(|o| o.get("env"));
    let mut settings = previous.clone();
    spread(&mut settings, over);
    let extra = if opts.replace_env {
        over_env.cloned()
    } else {
        let mut e = JsObject::new();
        spread(&mut e, previous.get("env"));
        spread(&mut e, over_env);
        Some(JsValue::Object(e))
    };
    // Claude Code merges these into its process env: `LANG` / `LC_ALL` carry the locale the
    // guest image can load, `kin-seed.json` below keeps the slot's locale tag.
    let env_locale = JsValue::from(vm2_slot::kind::guest_safe_locale(
        &vm2_slot::kind::str_or_empty(vm.get("kernel")),
        &locale.to_js_string(),
    ));
    let mut env = build_slot_settings_env(
        &pol,
        timezone.as_ref(),
        Some(&env_locale),
        extra.as_ref(),
        suppress,
    );
    if opts.crag_native_telemetry {
        if is_telemetry_enabled(&pol) {
            env.remove("CLAUDE_CODE_DISABLE_TELEMETRY");
        } else {
            env.set("CLAUDE_CODE_DISABLE_TELEMETRY", "1");
        }
    }
    for k in vm2_slot::identity::projection::FORBIDDEN_PRESET_ENV_KEYS {
        env.remove(k);
    }
    settings.set("env", env);
    settings.set(
        "theme",
        pol.get("theme")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or_else(|| "dark".into()),
    );
    settings.set("autoUpdates", false);
    settings.set("grove_enabled", false);
    let now_iso = vm2_slot::util::iso_from_ms(cx.clock.now_ms());
    let seed_doc = build_kin_seed_json(
        &vmv,
        &pol,
        timezone.as_ref(),
        Some(&locale),
        OFFICIAL_CLI_VERSION,
        &now_iso,
    );
    let claude_setting = pol
        .get("claude_setting")
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    let owner = SeedOwner::of(&vmv, cx.env);
    let settings_v = JsValue::Object(settings.clone());
    let seed_v = JsValue::Object(seed_doc.clone());
    with_seed_directory(&slot_dir, true, Some(&owner), |dir| {
        replace_seed_file(
            dir,
            "settings.json",
            &jsjson::stringify_pretty(&settings_v),
            &owner,
        )?;
        replace_seed_file(
            dir,
            "claude.setting",
            &format!("{claude_setting}\n"),
            &owner,
        )?;
        replace_seed_file(
            dir,
            "kin-seed.json",
            &jsjson::stringify_pretty(&seed_v),
            &owner,
        )
    })?;
    let device = vm
        .get("machine_profile")
        .and_then(|m| m.get("device_id"))
        .is_some_and(JsValue::truthy);
    if !vm2_slot::kind::is_codex_vm(&vmv) && device {
        let _ = vm2_slot::kernel_config::sync_slot_claude_profile_json(
            &home_dir,
            &vmv,
            "/run/kin/work",
            &vm2_slot::kind::slot_home(&vmv, &Default::default(), cx.env),
            vm2_slot::owner::runtime_file_owner(&vmv, cx.env),
            vm2_slot::runfiles::Privilege::current(),
            cx.clock,
        );
    }
    Ok(JsObject::new()
        .with("wrote", true)
        .with("homeDir", home_dir)
        .with("seed_policy", pol.clone())
        .with("settings", settings)
        .with("claude_setting", claude_setting)
        .with("kin_seed", seed_doc))
}

// ------------------------------------------------------------------ hosts + initialize

/// The two `slotHost(vm)` methods the seed publication uses.
pub trait SeedHost: Send + Sync {
    /// `host.native` (macOS native node: no VM-native telemetry).
    fn native(&self) -> bool {
        false
    }
    /// `seedFiles(vm, slotDir)` → `{ cli_home, files: { name: text|null } }`.
    fn seed_files<'a>(
        &'a self,
        vm: &'a JsObject,
        slot_dir: &'a str,
    ) -> BoxFut<'a, Result<JsObject, SeedError>>;
    /// `syncSeed(vm, slotDir)` → `{ published, … }`.
    fn sync_seed<'a>(
        &'a self,
        vm: &'a JsObject,
        slot_dir: &'a str,
    ) -> BoxFut<'a, Result<JsObject, SeedError>>;
}

/// `LOCAL_HOST.seedFiles` / `.syncSeed`: the container bind-mounts `vms/<id>/`, so the local
/// files are the published ones.
pub struct LocalSeedHost;

impl SeedHost for LocalSeedHost {
    fn seed_files<'a>(
        &'a self,
        _vm: &'a JsObject,
        slot_dir: &'a str,
    ) -> BoxFut<'a, Result<JsObject, SeedError>> {
        Box::pin(async move {
            let files = read_local_slot_seed_files(slot_dir)?;
            Ok(JsObject::new()
                .with("cli_home", jspath::join(&[slot_dir, "cli-home"]))
                .with("files", files))
        })
    }
    fn sync_seed<'a>(
        &'a self,
        _vm: &'a JsObject,
        slot_dir: &'a str,
    ) -> BoxFut<'a, Result<JsObject, SeedError>> {
        Box::pin(async move {
            let files = read_local_slot_seed_files(slot_dir)?;
            if files.iter().any(|(_, v)| v.is_null()) {
                return Err(SeedError::coded(
                    "seed_publish_failed",
                    "VM seed files are missing",
                ));
            }
            Ok(JsObject::new().with("published", true))
        })
    }
}

/// `nodeHost(nodeId).seedFiles` / `.syncSeed`: the node's effective files (SFTP, no-follow, ≤
/// 1 MiB) and the `seed_settings` push.
pub struct NodeSeedHost {
    pub node: Arc<vm2_cluster::node_runtime::NodeSlotRuntime>,
    pub node_id: String,
}

fn cluster_err(e: vm2_cluster::error::ClusterError) -> SeedError {
    SeedError::coded(&e.code, &e.message)
}

impl SeedHost for NodeSeedHost {
    fn seed_files<'a>(
        &'a self,
        vm: &'a JsObject,
        _slot_dir: &'a str,
    ) -> BoxFut<'a, Result<JsObject, SeedError>> {
        Box::pin(async move {
            let ns = vm2_cluster::remote_slot::NodeSession::open(&self.node.mgr, &self.node_id)
                .await
                .map_err(cluster_err)?;
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            let root = vm2_cluster::manager::remote_slot_dir(&ns.host, &id);
            let mut files = JsObject::new();
            for name in SEED_FILES {
                let bytes = vm2_cluster::remote_fs::read_remote_file_no_follow(
                    &*ns.conn.session,
                    &format!("{root}/claude/{name}"),
                    Some((1 << 20) + 1),
                )
                .await
                .map_err(cluster_err)?;
                if bytes.as_ref().is_some_and(|b| b.len() > 1 << 20) {
                    return Err(SeedError::coded(
                        "seed_file_too_large",
                        "VM seed file is too large",
                    ));
                }
                files.set(
                    name,
                    bytes.map_or(JsValue::Null, |b| {
                        String::from_utf8_lossy(&b).into_owned().into()
                    }),
                );
            }
            Ok(JsObject::new()
                .with("cli_home", format!("{root}/cli-home"))
                .with("files", files))
        })
    }
    fn sync_seed<'a>(
        &'a self,
        vm: &'a JsObject,
        _slot_dir: &'a str,
    ) -> BoxFut<'a, Result<JsObject, SeedError>> {
        Box::pin(async move {
            let ns = vm2_cluster::remote_slot::NodeSession::open(&self.node.mgr, &self.node_id)
                .await
                .map_err(cluster_err)?;
            let bs = vm2_cluster::node_boot::BootSession {
                ns: &ns,
                rng: self.node.rng.as_ref(),
            };
            let pushed = vm2_cluster::node_boot::push_slot_files(
                &bs,
                &self.node.state,
                self.node.env.as_ref(),
                &JsValue::Object(vm.clone()),
                &["seed_settings"],
            )
            .await
            .map_err(cluster_err)?;
            if !SEED_FILES
                .iter()
                .all(|n| pushed.iter().any(|p| *p == format!("cli-home/.claude/{n}")))
            {
                return Err(SeedError::coded(
                    "seed_publish_failed",
                    "VM seed configuration was not published",
                ));
            }
            Ok(JsObject::new()
                .with(
                    "pushed",
                    JsValue::Array(pushed.into_iter().map(JsValue::from).collect()),
                )
                .with("published", true))
        })
    }
}

/// `slotHost(vm)` for the seed publication: node slots publish to their node once the node
/// runtime is attached (vm2d `attach`), everything else is local.
#[derive(Default)]
pub struct SeedHosts {
    pub node: std::sync::OnceLock<Arc<vm2_cluster::node_runtime::NodeSlotRuntime>>,
}

impl SeedHosts {
    pub fn host_for(&self, vm: &JsObject) -> Result<Arc<dyn SeedHost>, SeedError> {
        let node_id = vm
            .get("node_id")
            .map(JsValue::to_js_string)
            .map(|s| vm2_slot::jscompat_local::json::js_trim(&s).to_owned())
            .unwrap_or_default();
        if node_id.is_empty() {
            return Ok(Arc::new(LocalSeedHost));
        }
        match self.node.get() {
            Some(n) => Ok(Arc::new(NodeSeedHost {
                node: n.clone(),
                node_id,
            })),
            None => Err(SeedError::coded(
                "node_not_ready",
                "cluster node runtime is not attached",
            )),
        }
    }
}

/// `initializeSlotSeedFiles` options.
#[derive(Clone, Debug, Default)]
pub struct InitOpts {
    pub routing: Option<JsValue>,
    pub disable_nonessential_traffic: Option<bool>,
    pub crag_native_telemetry: Option<bool>,
}

type Lane = Arc<tokio::sync::Mutex<()>>;
static SEED_LANES: LazyLock<parking_lot::Mutex<HashMap<String, Lane>>> =
    LazyLock::new(Default::default);

/// `withVmLock('seed-publication:<vms/<id>.json>', fn)`: one publication per slot at a time
/// (shared with the native-telemetry publication, which uses the same key).
pub async fn with_seed_publication_lock<T, F: std::future::Future<Output = T>>(
    key: &str,
    f: F,
) -> T {
    let lane = SEED_LANES.lock().entry(key.to_owned()).or_default().clone();
    let guard = lane.lock().await;
    let out = f.await;
    drop(guard);
    let mut lanes = SEED_LANES.lock();
    if lanes.get(key).is_some_and(|l| Arc::strong_count(l) == 2) {
        lanes.remove(key);
    }
    out
}

/// `initializeSlotSeedFiles(projectRoot, vm, host, opts)`: read the host's effective settings,
/// write the three seed files, publish them; `seed_publish_failed` when not confirmed.
pub async fn initialize_slot_seed_files(
    cx: &SeedCtx<'_>,
    vm: &JsObject,
    host: &dyn SeedHost,
    opts: &InitOpts,
) -> Result<JsObject, SeedError> {
    let id = vm
        .get("id")
        .map(JsValue::to_js_string)
        .unwrap_or_else(|| "undefined".into());
    let slot_dir = jspath::join(&[cx.project_root, "vms", &id]);
    let key = format!("seed-publication:{slot_dir}.json");
    with_seed_publication_lock(&key, async {
        let routing = opts.routing.clone().or_else(|| {
            (!cx.project_root.is_empty())
                .then(|| vm2_slot::kernel_config::read_routing_file(cx.project_root, cx.env))
                .flatten()
        });
        let crag = match opts.crag_native_telemetry {
            Some(b) => b,
            None => {
                let r = routing
                    .clone()
                    .unwrap_or_else(|| JsValue::Object(JsObject::new()));
                vm2_slot::engine::resolve_kernel_dataplane(&JsValue::Object(vm.clone()), &r)
                    == Some("crag")
                    && !host.native()
            }
        };
        let existing = host.seed_files(vm, &slot_dir).await?;
        let settings = match existing.get("files").and_then(|f| f.get("settings.json")) {
            Some(JsValue::Null) => JsValue::Object(JsObject::new()),
            Some(JsValue::String(s)) => parse_json(s)?,
            Some(other) => parse_json(&other.to_js_string())?,
            None => return Err(SeedError::syntax("\"undefined\" is not valid JSON".into())),
        };
        let seed = write_slot_seed_files(
            cx,
            vm,
            None,
            &WriteOpts {
                existing_settings: Some(settings),
                replace_env: false,
                crag_native_telemetry: crag,
                routing,
                disable_nonessential_traffic: opts.disable_nonessential_traffic,
            },
        )?;
        let result = host.sync_seed(vm, &slot_dir).await?;
        if result.get("published") != Some(&JsValue::Bool(true)) {
            return Err(SeedError::coded(
                "seed_publish_failed",
                "VM seed configuration was not published",
            ));
        }
        Ok(seed)
    })
    .await
}

/// Convenience for callers holding serde values: run the publication for `vm` through
/// [`SeedHosts::host_for`].
pub async fn initialize_for(
    project_root: &Path,
    env: &SlotEnv,
    hosts: &SeedHosts,
    vm: &JsObject,
    opts: &InitOpts,
) -> Result<JsObject, SeedError> {
    let root = project_root.to_string_lossy().to_string();
    let cx = SeedCtx {
        project_root: &root,
        env,
        clock: &vm2_slot::util::SystemClock,
    };
    let host = hosts.host_for(vm)?;
    initialize_slot_seed_files(&cx, vm, host.as_ref(), opts).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm2_slot::identity::projection::FORBIDDEN_PRESET_ENV_KEYS;

    /// `settings.json` `env.LANG` / `env.LC_ALL` (merged into Claude Code's process env)
    /// carry a locale the guest image compiles; `kin-seed.json` keeps the slot's locale tag.
    #[test]
    fn write_slot_seed_files_settings_locale_is_guest_safe() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-seed-locale-{}-{}",
            std::process::id(),
            vm2_slot::util::random_hex(4).unwrap()
        ));
        let root = tmp.to_string_lossy().to_string();
        let env = SlotEnv::default();
        let clock = vm2_slot::util::FixedClock(1_770_000_000_000);
        let cx = SeedCtx {
            project_root: &root,
            env: &env,
            clock: &clock,
        };
        for (kernel, want) in [("debian-12", "C.UTF-8"), ("crag-debian13", "en_US.UTF-8")] {
            let vm = JsObject::new()
                .with("id", format!("vm-seed-{kernel}"))
                .with("kernel", kernel)
                .with("locale", "en_US.UTF-8");
            let res = write_slot_seed_files(
                &cx,
                &vm,
                None,
                &WriteOpts {
                    existing_settings: Some(JsValue::Object(JsObject::new())),
                    ..Default::default()
                },
            )
            .unwrap();
            let senv = res.get("settings").and_then(|s| s.get("env")).unwrap();
            assert_eq!(senv.get("LANG"), Some(&JsValue::from(want)), "{kernel}");
            assert_eq!(senv.get("LC_ALL"), Some(&JsValue::from(want)), "{kernel}");
            assert_eq!(
                res.get("kin_seed").and_then(|s| s.get("locale")),
                Some(&JsValue::from("en_US.UTF-8")),
                "{kernel}"
            );
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn build_slot_settings_env_strips_all_forbidden_self_probe_keys() {
        let mut pol = JsObject::new();
        pol.set("telemetry_disabled", false);
        let mut pol_extra = JsObject::new();
        let mut prev_extra = JsObject::new();
        for key in FORBIDDEN_PRESET_ENV_KEYS {
            pol_extra.set(key, "1");
            prev_extra.set(key, "0");
        }
        prev_extra.set("CUSTOM_SAFE_FLAG", "yes");
        pol.set("extra_env", JsValue::Object(pol_extra));

        let env = build_slot_settings_env(
            &pol,
            Some(&JsValue::from("America/New_York")),
            Some(&JsValue::from("en_US.UTF-8")),
            Some(&JsValue::Object(prev_extra)),
            true,
        );
        for key in FORBIDDEN_PRESET_ENV_KEYS {
            assert!(
                env.get(key).is_none(),
                "forbidden Self-Probe key `{key}` must never be written to ~/.claude/settings.json"
            );
        }
        assert_eq!(env.get("TZ"), Some(&JsValue::from("America/New_York")));
        assert_eq!(env.get("LANG"), Some(&JsValue::from("en_US.UTF-8")));
        assert_eq!(env.get("LC_ALL"), Some(&JsValue::from("en_US.UTF-8")));
        assert_eq!(env.get("CUSTOM_SAFE_FLAG"), Some(&JsValue::from("yes")));
        assert!(env.get("DISABLE_TELEMETRY").is_none());
        assert!(env.get("DO_NOT_TRACK").is_none());
    }

    #[test]
    fn build_slot_settings_env_sets_only_allowed_telemetry_kill_keys_when_disabled() {
        let mut pol = JsObject::new();
        pol.set("telemetry_disabled", true);
        let env = build_slot_settings_env(
            &pol,
            Some(&JsValue::from("Asia/Tokyo")),
            Some(&JsValue::from("ja_JP.UTF-8")),
            None,
            true,
        );
        assert_eq!(env.get("DISABLE_TELEMETRY"), Some(&JsValue::from("1")));
        assert_eq!(env.get("DO_NOT_TRACK"), Some(&JsValue::from("1")));
        for key in FORBIDDEN_PRESET_ENV_KEYS {
            assert!(
                env.get(key).is_none(),
                "forbidden key `{key}` must stay absent when telemetry is disabled"
            );
        }
    }
}
