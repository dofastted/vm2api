//! Official Claude Code first install in a slot (oauth/official-cc-bootstrap.mjs):
//! `GET/POST /vms/:id/official-cc-bootstrap` (admin/panel-routes.mjs:8599/:8612),
//! `scheduleOfficialCcBootstrap` (:1683), `runOfficialCcBootstrap` (:1240) and
//! the file-level helpers it needs: `normalizeOfficialCcConfig` (:72),
//! `writeOfficialCcStatus` / `readOfficialCcStatus` (:695/:703, the
//! `.claude/kin-official-bootstrap.json` status every panel reads),
//! `wipeOfficialFirstUseHome` (:803, `FIRST_USE_WIPE_RELATIVE` :619),
//! `officialCcNativeReady` (:847), `officialCcShouldForceRefresh` (:880),
//! `officialCcShouldSkipAutoInit` (:775) with `readOfficialCcIdentity`
//! (identity/official-fingerprint.mjs:24), `applyOfficialFingerprintToVm`
//! (:94) with `reconcileFingerprint` (:40), and `inferTierFromOfficialStats` /
//! `guardUsageTier`.
//!
//! In-slot work (memory raise and restore, the native CLI hello/version turns,
//! the in-slot OAuth usage/profile/models calls, the forced refresh through
//! kin-worker, seed files, identity collection, resident CLI) is behind
//! [`OfficialCcExec`]. The credential alias is vm2-oauth's
//! `ensure_official_credential_link` (never adopts a slot-written file).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use vm2_oauth::credfile::{
    AdoptOfficial, ensure_official_credential_link, read_worker_credential_file,
};

use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue, js_trim};
use crate::json_bridge::from_serde;
use crate::lifecycle::BoxFut;

pub const STATUS_FILE: &str = "kin-official-bootstrap.json";
const REFRESH_SKEW_MS: f64 = 5.0 * 60.0 * 1000.0;

/// `FIRST_USE_WIPE_RELATIVE`.
pub const FIRST_USE_WIPE_RELATIVE: [&str; 20] = [
    ".claude/.last-cleanup",
    ".claude/projects",
    ".claude/sessions",
    ".claude/backups",
    ".claude/plugins",
    ".claude/file-history",
    ".claude/todos",
    ".claude/statsig",
    ".claude/debug",
    ".claude/shell-snapshots",
    ".claude/plans",
    ".claude/ide",
    ".claude/history.jsonl",
    ".claude/kin-cc-headers.json",
    ".claude/kin-official-plan.json",
    ".claude/kin-official-plan.err",
    ".claude/kin-official-hello.json",
    ".claude/kin-official-hello.err",
    ".claude/kin-official-stats.json",
    ".claude/kin-official-stats.err",
];
const KEEP_CREDENTIAL_NAMES: [&str; 2] = ["credentials.json", "credentials.json.lock"];

/// `normalizeOfficialCcConfig(raw)`.
#[derive(Clone, Debug, PartialEq)]
pub struct OfficialCcConfig {
    pub enabled: bool,
    pub wipe: bool,
    pub apply_seed: bool,
    pub reconcile_fingerprint: bool,
    pub sync_telemetry: bool,
    pub hello_prompt: String,
    pub timeout_ms: f64,
    pub memory: String,
    pub resident: bool,
    pub inference: String,
}

pub fn normalize_config(raw: Option<&JsValue>) -> OfficialCcConfig {
    let empty = JsObject::new();
    let src = raw.and_then(JsValue::as_object).unwrap_or(&empty);
    let t = crate::engine::js_number(src.get("timeout_ms"));
    let mem = js_trim(
        &src.get("memory")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_else(|| "500m".into()),
    )
    .to_lowercase();
    let hello: String = js_trim(&match src.get("hello_prompt") {
        None | Some(JsValue::Null) => "hello".to_string(),
        Some(v) => v.to_js_string(),
    })
    .chars()
    .take(200)
    .collect();
    let inference = match src.get("inference") {
        None | Some(JsValue::Null) => "cli-hop".to_string(),
        Some(JsValue::String(s)) if s.is_empty() => "cli-hop".to_string(),
        Some(v) => {
            let r = js_trim(&v.to_js_string()).to_lowercase().replace('_', "-");
            match r.as_str() {
                "cli-hop" | "clihop" | "local-cli" => "cli-hop".into(),
                _ => "http".into(),
            }
        }
    };
    OfficialCcConfig {
        enabled: src.get("enabled") != Some(&JsValue::Bool(false)),
        wipe: src.get("wipe") != Some(&JsValue::Bool(false)),
        apply_seed: src.get("apply_seed") != Some(&JsValue::Bool(false)),
        reconcile_fingerprint: src.get("reconcile_fingerprint") != Some(&JsValue::Bool(false)),
        sync_telemetry: src.get("sync_telemetry") == Some(&JsValue::Bool(true)),
        hello_prompt: if hello.is_empty() {
            "hello".into()
        } else {
            hello
        },
        timeout_ms: if t.is_finite() && (30_000.0..=900_000.0).contains(&t) {
            crate::engine::js_round(t)
        } else {
            240_000.0
        },
        memory: if ["250m", "500m", "512m", "1g", "2g", "4g", "8g"].contains(&mem.as_str()) {
            mem
        } else {
            "500m".into()
        },
        resident: src.get("resident") == Some(&JsValue::Bool(true)),
        inference,
    }
}

pub fn status_path(home: &Path) -> PathBuf {
    home.join(".claude").join(STATUS_FILE)
}

/// `readOfficialCcStatus(homeDir)`.
pub fn read_status(home: &Path) -> Option<JsObject> {
    match jsjson::parse(&fs::read_to_string(status_path(home)).ok()?).ok()? {
        JsValue::Object(o) => Some(o),
        _ => None,
    }
}

/// `x || null` (the value itself when truthy).
fn or_null(v: Option<&JsValue>) -> JsValue {
    v.filter(|v| v.truthy()).cloned().unwrap_or(JsValue::Null)
}

/// `x ? String(x).slice(0, max) : null` (UTF-16 units).
fn text_or_null(v: Option<&JsValue>, max: usize) -> JsValue {
    match v.filter(|v| v.truthy()) {
        None => JsValue::Null,
        Some(v) => {
            let units: Vec<u16> = v.to_js_string().encode_utf16().take(max).collect();
            JsValue::from(String::from_utf16_lossy(&units))
        }
    }
}

/// `Number.isFinite(Number(x)) ? Number(x) : null` — `null` reads as 0 (Node
/// turns a re-written `resident_pid: null` into 0), a missing key as null.
fn num_or_null(v: Option<&JsValue>) -> JsValue {
    let n = crate::engine::js_number(v);
    if n.is_finite() {
        JsValue::Number(n)
    } else {
        JsValue::Null
    }
}

/// `writeOfficialCcStatus(homeDir, status)` → the written (safe) status.
pub fn write_status(home: &Path, status: &JsObject) -> std::io::Result<JsObject> {
    let dir = home.join(".claude");
    fs::create_dir_all(&dir)?;
    let b = |k: &str| JsValue::Bool(status.get(k).is_some_and(JsValue::truthy));
    let t = |k: &str| JsValue::Bool(status.get(k) == Some(&JsValue::Bool(true)));
    let mut o = JsObject::new();
    o.set(
        "status",
        status
            .get("status")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or_else(|| JsValue::from("unknown")),
    );
    for k in ["vm_id", "started_at", "finished_at", "claude_version"] {
        o.set(k, or_null(status.get(k)));
    }
    o.set(
        "exit_code",
        status
            .get("exit_code")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    o.set("hello_ok", b("hello_ok"));
    o.set("usage_ok", b("usage_ok"));
    o.set("usage_source", or_null(status.get("usage_source")));
    o.set("usage_via", or_null(status.get("usage_via")));
    o.set(
        "stats_ok",
        JsValue::Bool(
            status.get("stats_ok").is_some_and(JsValue::truthy)
                || status.get("usage_ok").is_some_and(JsValue::truthy),
        ),
    );
    o.set(
        "plan_ok",
        JsValue::Bool(
            status.get("hello_ok").is_some_and(JsValue::truthy)
                || status.get("plan_ok").is_some_and(JsValue::truthy),
        ),
    );
    o.set("wiped", b("wiped"));
    o.set(
        "step",
        status
            .get("step")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    o.set("official_login", b("official_login"));
    for k in ["account_tier", "subscription_type", "rate_limit_tier"] {
        o.set(
            k,
            status
                .get(k)
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or(JsValue::Null),
        );
    }
    for k in [
        "has_oauth_account",
        "has_user_id",
        "has_machine_id",
        "telemetry_wrote",
        "telemetry_enabled",
        "telemetry_official",
        "identity_wrote",
    ] {
        o.set(k, b(k));
    }
    o.set("telemetry_published", t("telemetry_published"));
    o.set("telemetry_applied", t("telemetry_applied"));
    o.set(
        "telemetry_error",
        text_or_null(status.get("telemetry_error"), 100),
    );
    o.set("seed_aligned", b("seed_aligned"));
    o.set(
        "memory_init",
        status
            .get("memory_init")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    o.set(
        "memory_idle",
        status
            .get("memory_idle")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    o.set("memory_restored", t("memory_restored"));
    o.set("resident", t("resident"));
    o.set("resident_ok", t("resident_ok"));
    o.set("resident_pid", num_or_null(status.get("resident_pid")));
    o.set("bridge_port", num_or_null(status.get("bridge_port")));
    o.set("error", text_or_null(status.get("error"), 300));
    o.set("force", b("force"));
    let text = format!(
        "{}\n",
        jsjson::stringify_pretty(&JsValue::Object(o.clone()))
    );
    let p = status_path(home);
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&p)?;
        f.write_all(text.as_bytes())?;
    }
    Ok(o)
}

/// `wipeOfficialFirstUseHome(homeDir, { uid, gid })`.
pub fn wipe_first_use_home(home: &Path, owner: Option<(u32, u32)>) -> bool {
    let _ = fs::create_dir_all(home);
    for rel in FIRST_USE_WIPE_RELATIVE {
        let t = home.join(rel);
        match fs::symlink_metadata(&t) {
            Ok(m) if m.is_dir() => {
                let _ = fs::remove_dir_all(&t);
            }
            Ok(_) => {
                let _ = fs::remove_file(&t);
            }
            Err(_) => {}
        }
    }
    let claude = home.join(".claude");
    let _ = fs::create_dir_all(&claude);
    if let Ok(rd) = fs::read_dir(&claude) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if KEEP_CREDENTIAL_NAMES.contains(&n.as_str()) || !n.starts_with("kin-official-") {
                continue;
            }
            let p = e.path();
            if p.is_dir() {
                let _ = fs::remove_dir_all(&p);
            } else {
                let _ = fs::remove_file(&p);
            }
        }
    }
    if let Some((u, g)) = owner {
        let _ = std::os::unix::fs::chown(home, Some(u), Some(g));
        let _ = std::os::unix::fs::chown(&claude, Some(u), Some(g));
        for n in KEEP_CREDENTIAL_NAMES {
            let _ = std::os::unix::fs::chown(claude.join(n), Some(u), Some(g));
        }
    }
    true
}

fn expires_ms(v: Option<&JsValue>) -> f64 {
    let n = crate::engine::js_number(v);
    if !n.is_finite() || n <= 0.0 {
        return 0.0;
    }
    if n < 10_000_000_000.0 { n * 1000.0 } else { n }
}

/// `needsRefresh(expiresAt, now, skew)`.
fn needs_refresh(v: Option<&JsValue>, now_ms: f64, skew: f64) -> bool {
    let ms = expires_ms(v);
    ms == 0.0 || ms - now_ms <= skew
}

fn worker_cred(home: &Path) -> Option<JsObject> {
    read_worker_credential_file(home).and_then(|v| from_serde(&v).as_object().cloned())
}

/// `officialCcNativeReady(homeDir)` → `Err(message)` when not ready.
pub fn native_ready(home: &Path, now_ms: f64) -> Result<(), String> {
    let msg = "official Claude Code init requires an unexpired OAuth grant".to_string();
    let cred = worker_cred(home).ok_or_else(|| msg.clone())?;
    let s = |o: &JsObject, k: &str| {
        o.get(k)
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_default()
    };
    if s(&cred, "access_token").is_empty()
        || s(&cred, "refresh_token").is_empty()
        || needs_refresh(cred.get("expires_at"), now_ms, 0.0)
    {
        return Err(msg);
    }
    let before = format!(
        "{}\n{}",
        s(&cred, "access_token"),
        s(&cred, "refresh_token")
    );
    let linked = ensure_official_credential_link(home, None, false, AdoptOfficial::No);
    let after = worker_cred(home).unwrap_or_default();
    if format!(
        "{}\n{}",
        s(&after, "access_token"),
        s(&after, "refresh_token")
    ) != before
        || needs_refresh(after.get("expires_at"), now_ms, 0.0)
    {
        return Err(msg);
    }
    if !linked.linked {
        return Err(linked.error.unwrap_or_else(|| {
            "official .credentials.json is not the credentials.json symlink".into()
        }));
    }
    Ok(())
}

/// `officialCcShouldForceRefresh(homeDir, vm)`.
pub fn should_force_refresh(home: &Path, vm: &JsObject, now_ms: f64) -> bool {
    if let Some(c) = worker_cred(home) {
        if c.get("expires_at").is_some_and(JsValue::truthy) {
            return needs_refresh(c.get("expires_at"), now_ms, REFRESH_SKEW_MS);
        }
    }
    match vm
        .get("claude")
        .and_then(|c| c.get("expires_at"))
        .filter(|v| v.truthy())
    {
        Some(v) => needs_refresh(Some(v), now_ms, REFRESH_SKEW_MS),
        None => false,
    }
}

/// `readOfficialCcIdentity(homeDir)` → (user_id, machine_id, account_uuid, email).
pub fn read_official_identity(home: &Path) -> JsObject {
    let mut user_only: Option<JsObject> = None;
    let mut doc: Option<JsObject> = None;
    for f in [
        home.join(".claude.json"),
        home.join(".claude").join(".claude.json"),
    ] {
        let Some(JsValue::Object(d)) = fs::read_to_string(&f)
            .ok()
            .and_then(|t| jsjson::parse(&t).ok())
        else {
            continue;
        };
        if !d.get("userID").is_some_and(JsValue::truthy) {
            continue;
        }
        if d.get("machineID").is_some_and(JsValue::truthy) {
            doc = Some(d);
            break;
        }
        if user_only.is_none() {
            user_only = Some(d);
        }
    }
    let d = doc.or(user_only).unwrap_or_default();
    let empty = JsObject::new();
    let a = d
        .get("oauthAccount")
        .and_then(JsValue::as_object)
        .unwrap_or(&empty);
    let pick = |vals: &[Option<&JsValue>]| {
        vals.iter()
            .flatten()
            .find(|v| v.truthy())
            .map(|v| (*v).clone())
            .unwrap_or(JsValue::Null)
    };
    let mut o = JsObject::new();
    o.set("user_id", pick(&[d.get("userID")]));
    o.set("machine_id", pick(&[d.get("machineID")]));
    o.set("account_uuid", pick(&[a.get("accountUuid"), a.get("uuid")]));
    o.set(
        "org_uuid",
        pick(&[a.get("organizationUuid"), a.get("orgUuid")]),
    );
    o.set("email", pick(&[a.get("emailAddress"), a.get("email")]));
    o
}

/// `officialCcShouldSkipAutoInit(projectRoot, vmId, { incoming })` → `(skip, reason)`.
pub fn should_skip_auto_init(
    home: &Path,
    incoming: &JsObject,
    has_user_id_doc: bool,
) -> (bool, &'static str) {
    let Some(st) = read_status(home) else {
        return (false, "init_incomplete");
    };
    if st.get("status").and_then(JsValue::as_str) != Some("ok") {
        return (false, "init_incomplete");
    }
    let official = read_official_identity(home);
    let has_user = has_user_id_doc || official.get("user_id").is_some_and(JsValue::truthy);
    let hello = ["hello_ok", "official_login", "plan_ok"]
        .iter()
        .any(|k| st.get(k).is_some_and(JsValue::truthy));
    if !hello && !has_user {
        return (false, "init_incomplete");
    }
    if !has_user {
        return (false, "missing_official_ids");
    }
    let ia = incoming
        .get("account_uuid")
        .or_else(|| incoming.get("accountUuid"))
        .filter(|v| v.truthy());
    let oa = official.get("account_uuid").filter(|v| v.truthy());
    if let (Some(i), Some(o)) = (ia, oa) {
        if i != o {
            return (false, "account_changed");
        }
    }
    let ie = incoming.get("email").filter(|v| v.truthy());
    let oe = official.get("email").filter(|v| v.truthy());
    if let (Some(i), Some(o)) = (ie, oe) {
        if i.to_js_string().to_lowercase() != o.to_js_string().to_lowercase() {
            return (false, "account_changed");
        }
    }
    (true, "already_initialized")
}

/// `reconcileFingerprint(prev, official, { machineProfile })`.
pub fn reconcile_fingerprint(
    prev: &JsObject,
    official: &JsObject,
    mp: Option<&JsObject>,
    now_iso: &str,
) -> JsObject {
    let mut next = prev.clone();
    for k in ["machineID", "userID", "machineId", "userId"] {
        next.remove(k);
    }
    let machine = official.get("machine_id").filter(|v| v.truthy()).cloned();
    let user = official.get("user_id").filter(|v| v.truthy()).cloned();
    if let Some(m) = mp.filter(|m| m.get("device_id").is_some_and(JsValue::truthy)) {
        next.set(
            "device_id",
            m.get("device_id").cloned().unwrap_or(JsValue::Null),
        );
        if let Some(mid) = m.get("machine_id").filter(|v| v.truthy()) {
            next.set("machine_id", mid.clone());
        }
        next.remove("official_machine_id");
        next.set(
            "official_user_id",
            user.unwrap_or_else(|| m.get("device_id").cloned().unwrap_or(JsValue::Null)),
        );
        if let Some(a) = official.get("account_uuid").filter(|v| v.truthy()) {
            next.set("official_account_uuid", a.clone());
        }
        next.set("reconciled_at", now_iso);
        return next;
    }
    if let Some(m) = &machine {
        next.set("device_id", m.clone());
        next.set("official_machine_id", m.clone());
        if let Some(cur) = next.get("machine_id").filter(|v| v.truthy()).cloned() {
            if &cur != m {
                if !next.get("guest_machine_id").is_some_and(JsValue::truthy) {
                    next.set("guest_machine_id", cur);
                }
                next.remove("machine_id");
            }
        }
    }
    if let Some(u) = &user {
        next.set("official_user_id", u.clone());
    }
    if let Some(a) = official.get("account_uuid").filter(|v| v.truthy()) {
        next.set("official_account_uuid", a.clone());
    }
    if machine.is_some() || user.is_some() {
        next.set("identity_source", "official-cc-init");
    }
    next.set("reconciled_at", now_iso);
    next
}

/// `inferTierFromOfficialStats('', stats)`.
pub fn infer_tier(stats: &JsObject) -> Option<&'static str> {
    let fable_ok = stats
        .get("fable")
        .and_then(|f| f.get("ok"))
        .is_some_and(JsValue::truthy);
    if stats.get("seven_day_oi").is_some_and(JsValue::truthy)
        || fable_ok
        || stats.get("usage_has_fable").is_some_and(JsValue::truthy)
    {
        return Some("max");
    }
    if stats.get("usage_has_fable") == Some(&JsValue::Bool(false)) {
        return Some("pro");
    }
    let blob = format!(" {}", jsjson::stringify(&JsValue::Object(stats.clone()))).to_lowercase();
    static MAX: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\b(claude\s+max|max\s*20x|max plan|plan:\s*max)\b").expect("re")
    });
    static PRO: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\b(claude\s+pro|pro plan|plan:\s*pro)\b").expect("re")
    });
    if MAX.is_match(&blob) {
        return Some("max");
    }
    if PRO.is_match(&blob) {
        return Some("pro");
    }
    if stats
        .get("fable")
        .and_then(|f| f.get("plan_denied"))
        .is_some_and(JsValue::truthy)
    {
        return Some("pro");
    }
    None
}

/// `guardUsageTier(tier, rateLimitTier)`: a Max reading on a Pro rate tier stays Pro.
pub fn guard_usage_tier(tier: &str, rate_limit_tier: Option<&str>) -> String {
    // isProRateLimitTier: exactly `default_claude_ai`.
    let pro_rate =
        rate_limit_tier.is_some_and(|r| js_trim(r).to_lowercase() == "default_claude_ai");
    if tier == "max" && pro_rate {
        "pro".into()
    } else {
        tier.into()
    }
}

/// The in-slot side of a bootstrap (rust/slotexec + vm2-oauth's kin-worker).
pub trait OfficialCcExec: Send + Sync {
    /// The slot's host does official init (`slotHost(vm).supports('official_cc')`).
    fn supported(&self, vm: &JsObject) -> bool;
    /// `officialCcArchMismatch(...)` → `Some((reason, error))`.
    fn arch_mismatch(&self, vm: &JsObject) -> Option<(String, String)>;
    /// `slotIdleMemory` / `inspectContainerMemory` → the idle limit to restore.
    fn idle_memory<'a>(
        &'a self,
        vm: &'a JsObject,
        init: &'a str,
        resident: bool,
    ) -> BoxFut<'a, String>;
    /// `stopOfficialCcResident` + `applyContainerMemory(init)` (Docker only).
    fn raise_memory<'a>(&'a self, vm: &'a JsObject, init: &'a str) -> BoxFut<'a, ()>;
    /// `restoreSlotMemoryAfterOfficialCc(vm, idle)` → restored.
    fn restore_memory<'a>(&'a self, vm: &'a JsObject, idle: &'a str) -> BoxFut<'a, bool>;
    /// Proxy desync → `reloadSlotReady`.
    fn reload_if_desynced<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, ()>;
    /// `ensureWorkerCredential({ force: true })` (kin-worker refresh) → `Err(message)`.
    fn force_refresh<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<(), String>>;
    /// Stage the native CLI (`ensureOfficialCcNativeCli`) → present.
    fn stage_native_cli<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, bool>;
    /// `claude --version` in the slot.
    fn version<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Option<String>>;
    /// The hello turn → `{ ok, code, timed_out, error }`.
    fn hello<'a>(
        &'a self,
        vm: &'a JsObject,
        prompt: &'a str,
        timeout_ms: f64,
    ) -> BoxFut<'a, JsObject>;
    /// In-slot `/api/oauth/usage` → `{ ok, body }` (parsed stats in `stats`).
    fn usage<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, JsObject>;
    /// `collectOfficialCcAccount` → profile / models summary.
    fn account<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, JsObject>;
    /// `onStats(stats)` (tier, subscription, quota ingestion — pool package).
    fn on_stats<'a>(&'a self, vm_id: &'a str, stats: &'a JsObject) -> BoxFut<'a, ()>;
    /// `applySeedAfterOfficialInit` → wrote.
    fn apply_seed<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, bool>;
    /// `collectSlotIdentity(projectRoot, vm)`.
    fn collect_identity<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, ()>;
    /// `keepOfficialCcResidentAfterHello` → `{ ok, guest_pid, bridge_port }`.
    fn keep_resident<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, JsObject>;
    /// `finalizeOfficialCcTelemetry(projectRoot, vmId, { publish: true, routing })` when
    /// `routing.official_cc.sync_telemetry == true`. Returns `None` when not wired.
    fn finalize_telemetry<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Option<JsObject>> {
        Box::pin(async { None })
    }
}

/// Running bootstraps (`running` map of the Node module).
#[derive(Default)]
pub struct OfficialCcJobs(Mutex<BTreeSet<String>>);

impl OfficialCcJobs {
    pub fn running(&self, id: &str) -> bool {
        self.0.lock().expect("jobs").contains(id)
    }
    fn start(&self, id: &str) {
        self.0.lock().expect("jobs").insert(id.to_string());
    }
    fn end(&self, id: &str) {
        self.0.lock().expect("jobs").remove(id);
    }
}

/// `credentialModeOfVm(vm)` → can run official init (full OAuth only).
pub fn can_official_cc(vm: &JsObject) -> bool {
    let raw = vm
        .get("credential_mode")
        .or_else(|| vm.get("claude").and_then(|c| c.get("mode")))
        .or_else(|| vm.get("claude_mode"))
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    vm2_oauth::mode::normalize_credential_mode(&raw) == "oauth"
}

/// What `scheduleOfficialCcBootstrap` decided.
#[derive(Clone, Debug, PartialEq)]
pub enum Scheduled {
    Yes,
    No {
        reason: String,
        error: Option<String>,
    },
}

/// One bootstrap request (route or import).
#[derive(Clone, Debug)]
pub struct BootstrapReq {
    pub vm_id: String,
    pub force: bool,
    pub manual: bool,
    pub config: OfficialCcConfig,
    /// `incomingOauth` of an import (account check of the skip gate).
    pub incoming: JsObject,
}

impl crate::lifecycle::SlotLifecycle {
    fn home_of(&self, id: &str) -> PathBuf {
        Path::new(&self.deps.project_root)
            .join("vms")
            .join(id)
            .join("cli-home")
    }

    /// `GET /vms/:id/official-cc-bootstrap` → `{ vm_id, status }`.
    pub fn official_cc_status(&self, id: &str) -> Result<JsObject, crate::lifecycle::StepError> {
        if self.read(id).is_none() {
            return Err(crate::lifecycle::StepError::new(404, "", "vm not found"));
        }
        let mut o = JsObject::new();
        o.set("vm_id", id);
        o.set(
            "status",
            read_status(&self.home_of(id))
                .map(JsValue::Object)
                .unwrap_or(JsValue::Null),
        );
        Ok(o)
    }

    /// `scheduleOfficialCcBootstrap(opts)`: the gate and the `queued` status;
    /// the caller then runs [`Self::run_official_cc_bootstrap`] in the
    /// background (`Scheduled::Yes`).
    pub fn schedule_official_cc(
        &self,
        req: &BootstrapReq,
        exec: &dyn OfficialCcExec,
        jobs: &OfficialCcJobs,
    ) -> Scheduled {
        let Some(vm) = self.read(&req.vm_id) else {
            return Scheduled::No {
                reason: "vmId required".into(),
                error: None,
            };
        };
        if !exec.supported(&vm) {
            return Scheduled::No {
                reason: "remote_unsupported".into(),
                error: None,
            };
        }
        if !can_official_cc(&vm)
            && vm
                .get("claude")
                .and_then(|c| c.get("mode"))
                .is_some_and(JsValue::truthy)
        {
            return Scheduled::No {
                reason: "credential_mode_unsupported".into(),
                error: None,
            };
        }
        if !req.config.enabled && !req.manual {
            return Scheduled::No {
                reason: "disabled".into(),
                error: None,
            };
        }
        let home = self.home_of(&req.vm_id);
        let now = self.iso_now();
        if let Some((reason, error)) = exec.arch_mismatch(&vm).filter(|_| !req.manual) {
            let mut st = JsObject::new();
            st.set("status", "skipped");
            st.set("vm_id", req.vm_id.as_str());
            st.set("started_at", now.as_str());
            st.set("finished_at", now.as_str());
            st.set("force", req.force);
            st.set("step", "arch_check");
            st.set("error", error.as_str());
            let _ = write_status(&home, &st);
            return Scheduled::No {
                reason,
                error: Some(error),
            };
        }
        if jobs.running(&req.vm_id) && !req.force {
            return Scheduled::No {
                reason: "already_running".into(),
                error: None,
            };
        }
        if !req.manual && !req.force && should_skip_auto_init(&home, &req.incoming, false).0 {
            return Scheduled::No {
                reason: "already_initialized".into(),
                error: None,
            };
        }
        let mut st = JsObject::new();
        st.set("status", "running");
        st.set("vm_id", req.vm_id.as_str());
        st.set("started_at", now.as_str());
        st.set("force", req.force);
        st.set("step", "queued");
        let _ = write_status(&home, &st);
        jobs.start(&req.vm_id);
        Scheduled::Yes
    }

    /// `runOfficialCcBootstrap(opts)` (after [`Self::schedule_official_cc`]); always
    /// clears the running mark and records an error status if it fails.
    pub async fn run_official_cc_bootstrap(
        &self,
        req: &BootstrapReq,
        exec: &dyn OfficialCcExec,
        jobs: &OfficialCcJobs,
    ) -> JsObject {
        let out = self.bootstrap_body(req, exec).await;
        jobs.end(&req.vm_id);
        out
    }

    async fn bootstrap_body(&self, req: &BootstrapReq, exec: &dyn OfficialCcExec) -> JsObject {
        let id = req.vm_id.as_str();
        let cfg = &req.config;
        let fail = |e: &str| JsObject::new().with("ok", false).with("error", e);
        let Some(mut vm) = self.read(id) else {
            return fail("vm not found");
        };
        let home = self.home_of(id);
        let owner = {
            // officialCcUidGid(vmId): 10000 + parseVmIndex(id) (1 for named ids), gid 987.
            let o = vm2_oauth::credfile::slot_runtime_owner(id, None);
            (o.uid, o.gid)
        };
        let started = self.iso_now();
        let now_ms = self.now() as f64;
        if !can_official_cc(&vm) {
            return fail("official Claude Code init requires full OAuth");
        }
        if let Some((reason, error)) = exec.arch_mismatch(&vm) {
            let mut st = JsObject::new();
            st.set("status", "skipped");
            st.set("vm_id", id);
            st.set("started_at", started.as_str());
            st.set("finished_at", self.iso_now());
            st.set("force", req.force);
            st.set("step", "arch_check");
            st.set("error", error.as_str());
            let st = write_status(&home, &st).unwrap_or_default();
            return JsObject::new()
                .with("ok", false)
                .with("skipped", true)
                .with("reason", reason)
                .with("error", error)
                .with("status", st);
        }
        if let Err(e) = native_ready(&home, now_ms) {
            return fail(&e);
        }
        let keep_resident = cfg.resident && cfg.inference != "cli-hop";
        let idle = exec.idle_memory(&vm, &cfg.memory, keep_resident).await;
        exec.raise_memory(&vm, &cfg.memory).await;
        let status = |fields: &[(&str, JsValue)]| {
            let mut st = JsObject::new();
            st.set("status", "running");
            st.set("vm_id", id);
            st.set("started_at", started.as_str());
            for (k, v) in fields {
                st.set(*k, v.clone());
            }
            st
        };
        let _ = write_status(
            &home,
            &status(&[
                ("force", req.force.into()),
                ("step", "wipe".into()),
                ("memory_init", cfg.memory.as_str().into()),
                ("memory_idle", idle.as_str().into()),
            ]),
        );
        let wiped = if cfg.wipe {
            wipe_first_use_home(&home, Some(owner))
        } else {
            false
        };
        exec.reload_if_desynced(&vm).await;
        vm = self.read(id).unwrap_or(vm);
        let mut hello_ok = false;
        let result = async {
            if should_force_refresh(&home, &vm, now_ms) {
                let _ = write_status(
                    &home,
                    &status(&[
                        ("wiped", wiped.into()),
                        ("force", req.force.into()),
                        ("step", "refresh".into()),
                    ]),
                );
                if let Err(e) = exec.force_refresh(&vm).await {
                    let st = write_status(
                        &home,
                        &JsObject::new()
                            .with("status", "error")
                            .with("vm_id", id)
                            .with("started_at", started.as_str())
                            .with("finished_at", self.iso_now())
                            .with("wiped", wiped)
                            .with("step", "refresh")
                            .with("error", e.as_str()),
                    )
                    .unwrap_or_default();
                    return JsObject::new()
                        .with("ok", false)
                        .with("error", e)
                        .with("status", st);
                }
            }
            let _ = write_status(
                &home,
                &status(&[
                    ("wiped", wiped.into()),
                    ("force", req.force.into()),
                    ("step", "login".into()),
                ]),
            );
            let link = ensure_official_credential_link(
                &home,
                Some(vm2_oauth::credfile::SlotOwner {
                    uid: owner.0,
                    gid: owner.1,
                }),
                false,
                AdoptOfficial::No,
            );
            if let (true, Err(e)) | (false, Err(e)) = (
                link.linked,
                native_ready(&home, now_ms).and_then(|_| {
                    if link.linked {
                        Ok(())
                    } else {
                        Err(link.error.clone().unwrap_or_else(|| {
                            "failed to materialize official .credentials.json".into()
                        }))
                    }
                }),
            ) {
                let st = write_status(
                    &home,
                    &JsObject::new()
                        .with("status", "error")
                        .with("vm_id", id)
                        .with("started_at", started.as_str())
                        .with("finished_at", self.iso_now())
                        .with("wiped", wiped)
                        .with("error", e.as_str()),
                )
                .unwrap_or_default();
                return JsObject::new()
                    .with("ok", false)
                    .with("error", e)
                    .with("status", st);
            }
            let _ = write_status(
                &home,
                &status(&[
                    ("wiped", wiped.into()),
                    ("official_login", true.into()),
                    ("force", req.force.into()),
                    ("step", "hello".into()),
                ]),
            );
            if !exec.stage_native_cli(&vm).await {
                let e = "native Claude Code missing; sync the CRAG package first";
                let st = write_status(
                    &home,
                    &JsObject::new()
                        .with("status", "error")
                        .with("vm_id", id)
                        .with("started_at", started.as_str())
                        .with("finished_at", self.iso_now())
                        .with("wiped", wiped)
                        .with("error", e),
                )
                .unwrap_or_default();
                return JsObject::new()
                    .with("ok", false)
                    .with("error", e)
                    .with("status", st);
            }
            let version = exec.version(&vm).await;
            let vjs = version.clone().map(JsValue::from).unwrap_or(JsValue::Null);
            let _ = write_status(
                &home,
                &status(&[
                    ("wiped", wiped.into()),
                    ("official_login", true.into()),
                    ("claude_version", vjs.clone()),
                    ("force", req.force.into()),
                    ("step", "hello".into()),
                ]),
            );
            let hello = exec.hello(&vm, &cfg.hello_prompt, cfg.timeout_ms).await;
            hello_ok = hello.get("ok") == Some(&JsValue::Bool(true));
            let _ = write_status(
                &home,
                &status(&[
                    ("wiped", wiped.into()),
                    ("official_login", true.into()),
                    ("claude_version", vjs.clone()),
                    ("hello_ok", hello_ok.into()),
                    ("force", req.force.into()),
                    ("step", "usage".into()),
                ]),
            );
            let usage = if hello_ok {
                Some(exec.usage(&vm).await)
            } else {
                None
            };
            let usage_turn_ok = usage
                .as_ref()
                .is_some_and(|u| u.get("ok") == Some(&JsValue::Bool(true)));
            let mut stats = usage
                .as_ref()
                .and_then(|u| u.get("stats"))
                .and_then(JsValue::as_object)
                .cloned();
            let _ = write_status(
                &home,
                &status(&[
                    ("wiped", wiped.into()),
                    ("official_login", true.into()),
                    ("claude_version", vjs.clone()),
                    ("hello_ok", hello_ok.into()),
                    ("force", req.force.into()),
                    ("step", "profile".into()),
                ]),
            );
            let account = exec.account(&vm).await;
            let av = |k: &str| account.get(k).filter(|v| v.truthy()).cloned();
            if av("subscription_type").is_some()
                || av("email").is_some()
                || av("account_uuid").is_some()
                || av("org_uuid").is_some()
            {
                let mut s = stats.clone().unwrap_or_default();
                if let Some(st) = av("subscription_type") {
                    s.set("subscription_type", st);
                    s.set(
                        "rate_limit_tier",
                        account
                            .get("rate_limit_tier")
                            .cloned()
                            .unwrap_or(JsValue::Null),
                    );
                    s.set(
                        "subscription_profile",
                        account
                            .get("subscription_profile")
                            .cloned()
                            .unwrap_or(JsValue::Null),
                    );
                }
                for k in ["email", "account_uuid", "org_uuid"] {
                    if let Some(v) = av(k) {
                        s.set(k, v);
                    }
                }
                stats = Some(s);
            }
            let mut tier_source: Option<&str> = None;
            if let Some(t) = av("account_tier") {
                let mut s = stats.clone().unwrap_or_default();
                s.set("account_tier", t);
                stats = Some(s);
                tier_source = Some("profile");
            } else if let Some(s) = stats.as_mut().filter(|s| {
                s.get("limits_present") == Some(&JsValue::Bool(true))
                    && !s.get("account_tier").is_some_and(JsValue::truthy)
            }) {
                if let Some(t) = infer_tier(s) {
                    s.set("account_tier", t);
                }
            }
            if tier_source.is_none() {
                if let Some(s) = stats.as_mut() {
                    if let Some(t) = s
                        .get("account_tier")
                        .filter(|v| v.truthy())
                        .map(JsValue::to_js_string)
                    {
                        let rl = account
                            .get("rate_limit_tier")
                            .filter(|v| v.truthy())
                            .map(JsValue::to_js_string)
                            .or_else(|| {
                                vm.get("claude")
                                    .and_then(|c| c.get("rate_limit_tier"))
                                    .filter(|v| v.truthy())
                                    .map(JsValue::to_js_string)
                            })
                            .or_else(|| {
                                vm.get("rate_limit_tier")
                                    .filter(|v| v.truthy())
                                    .map(JsValue::to_js_string)
                            });
                        s.set("account_tier", guard_usage_tier(&t, rl.as_deref()));
                        tier_source = Some("usage");
                    }
                }
            }
            if let Some(s) = stats.as_mut() {
                s.set(
                    "account_tier_source",
                    tier_source.map(JsValue::from).unwrap_or(JsValue::Null),
                );
                exec.on_stats(id, s).await;
            }
            let quota_ok = usage
                .as_ref()
                .and_then(|u| u.get("stats"))
                .and_then(JsValue::as_object)
                .is_some_and(|s| {
                    s.get("ok").is_some_and(JsValue::truthy)
                        || ["five_hour", "seven_day", "seven_day_oi", "extra_usage"]
                            .iter()
                            .any(|k| s.get(k).is_some_and(JsValue::truthy))
                });
            let usage_ok = usage_turn_ok && quota_ok;
            let sget = |k: &str| {
                stats
                    .as_ref()
                    .and_then(|s| s.get(k))
                    .filter(|v| v.truthy())
                    .cloned()
                    .unwrap_or(JsValue::Null)
            };
            let _ = write_status(
                &home,
                &status(&[
                    ("wiped", wiped.into()),
                    ("official_login", true.into()),
                    ("claude_version", vjs.clone()),
                    ("hello_ok", hello_ok.into()),
                    ("usage_ok", usage_ok.into()),
                    ("usage_source", sget("source")),
                    ("usage_via", sget("via")),
                    ("stats_ok", usage_ok.into()),
                    ("account_tier", sget("account_tier")),
                    ("force", req.force.into()),
                    ("step", "seed".into()),
                ]),
            );
            let seed_ok = if cfg.apply_seed {
                let cur = self.read(id).unwrap_or_else(|| vm.clone());
                exec.apply_seed(&cur).await
            } else {
                false
            };
            let identity_wrote = if cfg.reconcile_fingerprint {
                self.apply_official_fingerprint(id, &home).await
            } else {
                false
            };
            if let Some(cur) = self.read(id) {
                exec.collect_identity(&cur).await;
            }
            let _ = write_status(
                &home,
                &status(&[
                    ("wiped", wiped.into()),
                    ("official_login", true.into()),
                    ("claude_version", vjs.clone()),
                    ("hello_ok", hello_ok.into()),
                    ("usage_ok", usage_ok.into()),
                    ("usage_source", sget("source")),
                    ("usage_via", sget("via")),
                    ("stats_ok", usage_ok.into()),
                    ("account_tier", sget("account_tier")),
                    ("force", req.force.into()),
                    ("step", "telemetry".into()),
                ]),
            );
            let telemetry = if cfg.sync_telemetry && hello_ok {
                let cur = self.read(id).unwrap_or_else(|| vm.clone());
                exec.finalize_telemetry(&cur).await
            } else {
                None
            };
            let official = read_official_identity(&home);
            let home_after = official_home_summary(&home);
            let ok = hello_ok && usage_ok;
            let hello_timed_out = hello.get("timed_out") == Some(&JsValue::Bool(true));
            let usage_error = sget("usage_error")
                .as_str()
                .map(str::to_string)
                .or_else(|| sget("error").as_str().map(str::to_string));
            let err = if ok {
                JsValue::Null
            } else if hello_timed_out {
                "official claude hello timed out".into()
            } else {
                hello
                    .get("error")
                    .filter(|v| v.truthy())
                    .cloned()
                    .or_else(|| usage_error.map(JsValue::from))
                    .or_else(|| {
                        usage
                            .as_ref()
                            .and_then(|u| u.get("error"))
                            .filter(|v| v.truthy())
                            .cloned()
                    })
                    .unwrap_or_else(|| {
                        JsValue::from(format!(
                            "official claude hello={} usage={}",
                            hello
                                .get("code")
                                .map(JsValue::to_js_string)
                                .unwrap_or_else(|| "null".into()),
                            if usage_ok { "ok" } else { "fail" }
                        ))
                    })
            };
            // `hello.ok ? (statsTurn.code ?? …) : hello.code`; the native usage
            // turn's code is 0 when the call succeeded, whatever the quota said.
            let exit_code = if hello_ok {
                JsValue::Number(if usage_turn_ok { 0.0 } else { 1.0 })
            } else {
                hello.get("code").cloned().unwrap_or(JsValue::Null)
            };
            let mut fin = JsObject::new();
            fin.set("status", if ok { "ok" } else { "error" });
            fin.set("vm_id", id);
            fin.set("started_at", started.as_str());
            fin.set("finished_at", self.iso_now());
            fin.set("claude_version", vjs.clone());
            fin.set("exit_code", exit_code);
            fin.set("hello_ok", hello_ok);
            fin.set("usage_ok", usage_ok);
            fin.set("usage_source", sget("source"));
            fin.set("usage_via", sget("via"));
            fin.set("stats_ok", usage_ok);
            fin.set("wiped", wiped);
            fin.set("official_login", true);
            fin.set("account_tier", sget("account_tier"));
            fin.set(
                "subscription_type",
                account
                    .get("subscription_type")
                    .cloned()
                    .unwrap_or(JsValue::Null),
            );
            fin.set(
                "rate_limit_tier",
                account
                    .get("rate_limit_tier")
                    .cloned()
                    .unwrap_or(JsValue::Null),
            );
            fin.set("force", req.force);
            fin.set(
                "step",
                if ok {
                    "done"
                } else if hello_ok {
                    "usage"
                } else {
                    "hello"
                },
            );
            if let Some(tel) = telemetry.as_ref() {
                fin.set(
                    "telemetry_wrote",
                    tel.get("wrote").is_some_and(JsValue::truthy),
                );
                fin.set(
                    "telemetry_enabled",
                    tel.get("enabled").is_some_and(JsValue::truthy),
                );
                fin.set(
                    "telemetry_official",
                    tel.get("official").is_some_and(JsValue::truthy),
                );
                fin.set(
                    "telemetry_published",
                    tel.get("published") == Some(&JsValue::Bool(true)),
                );
                fin.set(
                    "telemetry_applied",
                    tel.get("applied") == Some(&JsValue::Bool(true)),
                );
                fin.set(
                    "telemetry_error",
                    tel.get("error").cloned().unwrap_or(JsValue::Null),
                );
                fin.set(
                    "seed_aligned",
                    tel.get("seed_aligned") == Some(&JsValue::Bool(true)),
                );
            } else {
                fin.set("telemetry_wrote", false);
                fin.set(
                    "telemetry_enabled",
                    vm.get("seed_policy")
                        .and_then(|s| s.get("telemetry_disabled"))
                        == Some(&JsValue::Bool(false)),
                );
                fin.set(
                    "telemetry_official",
                    official.get("user_id").is_some_and(JsValue::truthy),
                );
                fin.set("seed_aligned", seed_ok);
            }
            // Node reads `fingerprint?.identity_wrote`, a key
            // applyOfficialFingerprintToVm never returns: always false (S6-16).
            let _ = identity_wrote;
            fin.set("identity_wrote", false);
            fin.assign(&home_after);
            fin.set("memory_init", cfg.memory.as_str());
            fin.set("memory_idle", idle.as_str());
            fin.set("resident", keep_resident && hello_ok);
            fin.set("error", err);
            let mut st = write_status(&home, &fin).unwrap_or_default();
            if keep_resident && hello_ok {
                let _ = write_status(
                    &home,
                    &st.clone().with("step", "resident").with("resident", true),
                );
                let r = exec.keep_resident(&vm).await;
                let mut s2 = st.clone();
                s2.set(
                    "step",
                    if ok {
                        "done".into()
                    } else {
                        st.get("step").cloned().unwrap_or(JsValue::Null)
                    },
                );
                s2.set("resident", true);
                s2.set("resident_ok", r.get("ok") == Some(&JsValue::Bool(true)));
                s2.set(
                    "resident_pid",
                    r.get("guest_pid").cloned().unwrap_or(JsValue::Null),
                );
                s2.set(
                    "bridge_port",
                    r.get("bridge_port").cloned().unwrap_or(JsValue::Null),
                );
                s2.set("memory_restored", true);
                st = write_status(&home, &s2).unwrap_or(st);
            }
            let mut res = JsObject::new();
            res.set("ok", ok);
            res.set(
                "status",
                read_status(&home)
                    .map(JsValue::Object)
                    .unwrap_or(JsValue::Object(st)),
            );
            res.set("stats", stats.map(JsValue::Object).unwrap_or(JsValue::Null));
            res
        }
        .await;
        if !(keep_resident && hello_ok) {
            let restored = exec.restore_memory(&vm, &idle).await;
            let mut prev = read_status(&home).unwrap_or_default();
            prev.set("memory_init", cfg.memory.as_str());
            prev.set("memory_idle", idle.as_str());
            prev.set("memory_restored", restored);
            prev.set("resident", false);
            prev.set("resident_ok", false);
            let _ = write_status(&home, &prev);
        }
        result
    }

    /// `applyOfficialFingerprintToVm(vmPath, homeDir)` → identity file rewritten.
    async fn apply_official_fingerprint(&self, id: &str, home: &Path) -> bool {
        let official = read_official_identity(home);
        let Some(vm) = self.read(id) else {
            return false;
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
        let has_official = official.get("machine_id").is_some_and(JsValue::truthy)
            || official.get("user_id").is_some_and(JsValue::truthy);
        let next = if mp.is_some() || has_official {
            reconcile_fingerprint(&prev, &official, mp.as_ref(), &self.iso_now())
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
        let mut wrote = false;
        if let (true, Some(t)) = (ident_path.exists(), target) {
            if let Some(JsValue::Object(mut ident)) = fs::read_to_string(&ident_path)
                .ok()
                .and_then(|x| jsjson::parse(&x).ok())
            {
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
                    ident.set("written_at", self.iso_now());
                    wrote = self
                        .deps
                        .store
                        .atomic_write_json(
                            &ident_path.to_string_lossy(),
                            &JsValue::Object(ident),
                            None,
                        )
                        .is_ok();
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
        if pick(&prev) != pick(&next) {
            // `vm.fingerprint = next; vm.updated_at = now; atomicWriteJson(vmPath, vm)`.
            if let Some(mut cur) = self.read(id) {
                cur.set("fingerprint", next);
                cur.set("updated_at", self.iso_now());
                let _ = self.write(id, &cur).await;
            }
        }
        wrote
    }
}

/// `summarizeOfficialCcHome(homeDir)` (the native CLI check is the exec's).
fn official_home_summary(home: &Path) -> JsObject {
    let ident = read_official_identity(home);
    let mut doc = JsObject::new();
    for f in [
        home.join(".claude").join(".claude.json"),
        home.join(".claude.json"),
    ] {
        if let Some(JsValue::Object(d)) = fs::read_to_string(&f)
            .ok()
            .and_then(|t| jsjson::parse(&t).ok())
        {
            if d.get("machineID").is_some_and(JsValue::truthy)
                && d.get("userID").is_some_and(JsValue::truthy)
            {
                doc = d;
                break;
            }
        }
    }
    let mut o = JsObject::new();
    o.set(
        "has_oauth_account",
        ident.get("account_uuid").is_some_and(JsValue::truthy),
    );
    o.set(
        "has_user_id",
        ident.get("user_id").is_some_and(JsValue::truthy),
    );
    o.set(
        "has_machine_id",
        ident.get("machine_id").is_some_and(JsValue::truthy),
    );
    o.set(
        "has_completed_onboarding",
        doc.get("hasCompletedOnboarding")
            .is_some_and(JsValue::truthy),
    );
    o
}
