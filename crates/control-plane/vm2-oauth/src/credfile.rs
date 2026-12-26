//! `vms/<id>/cli-home/.claude/credentials.json`: the panel-owned credential store.
//!
//! Ports `src/lib/oauth/oauth-credentials.mjs` (file half): `slotWorkerCredentialPath`,
//! `assertSafeSlotCredentialPaths` (:441), `stripSlotCredentialEmailBytes` (:407),
//! `stripWorkerCredentialEmail` (:464), `regularOauthGrant`/`officialGrantWins` (:497-533),
//! `ensureOfficialCredentialLink` (:547), `readWorkerCredentialFile` (:621), `slotRuntimeOwner` (:700),
//! `ensureSlotClaudeOwnership` (:761), `sealWorkerCredentialFile` (:809), `writeWorkerCredentialFile` (:1055),
//! `wipeSlotSessionAndTelemetryState` (:1015), and `toPublicSlotMachineProfile` (identity/slot-machine-profile.mjs:1468).
//!
//! Byte format, modes (0444 sealed), the relative `.credentials.json -> credentials.json` symlink and the
//! slot uid/gid are identical to Node (tests/golden/credfile.json). Differences: every write is fsync'd
//! before rename (Node does not fsync); chown is best-effort exactly like Node.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::js::{self, or, truthy};
use crate::mode::{
    self, CREDENTIAL_APIKEY, CodedError, credential_mode_from_oauth, is_any_setup_token_mode,
    is_official_setup_token_mode, is_setup_token_mode, normalize_subscription_type,
    resolve_auth_scheme,
};

pub const CREDENTIAL_FILE: &str = "credentials.json";
pub const OFFICIAL_ALIAS: &str = ".credentials.json";
pub const LOCK_SUFFIX: &str = ".lock";
pub const ATTEMPT_SUFFIX: &str = ".refresh-attempt";

/// `slotWorkerCredentialPath`.
pub fn slot_worker_credential_path(home_dir: &Path) -> PathBuf {
    home_dir.join(".claude").join(CREDENTIAL_FILE)
}

fn lstat(p: &Path) -> std::io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(p) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => Ok(None),
        Err(e) => Err(e),
    }
}

fn unsafe_path(message: &str) -> CodedError {
    CodedError::new("unsafe_credential_path", message)
}

/// `assertSafeSlotCredentialPaths`: no symlink traversal on slot-writable paths.
pub fn assert_safe_slot_credential_paths(home_dir: &Path) -> Result<PathBuf, CodedError> {
    let io = |e: std::io::Error| CodedError::new("unsafe_credential_path", &e.to_string());
    if let Some(st) = lstat(home_dir).map_err(io)?
        && (st.file_type().is_symlink() || !st.is_dir())
    {
        return Err(unsafe_path("slot cli-home must be a real directory"));
    }
    let claude_dir = home_dir.join(".claude");
    if let Some(st) = lstat(&claude_dir).map_err(io)? {
        if st.file_type().is_symlink() || !st.is_dir() {
            return Err(unsafe_path("slot .claude must be a real directory"));
        }
        for name in [
            "credentials.json",
            "credentials.json.lock",
            "credentials.json.refresh-attempt",
        ] {
            if let Some(entry) = lstat(&claude_dir.join(name)).map_err(io)?
                && (entry.file_type().is_symlink() || !entry.is_file())
            {
                return Err(unsafe_path(&format!("slot {name} must be a regular file")));
            }
        }
    }
    Ok(claude_dir.join(CREDENTIAL_FILE))
}

const EMAIL_KEYS: [&str; 3] = ["email", "emailAddress", "email_address"];

fn delete_email_keys(target: Option<&mut Value>) -> bool {
    let Some(Value::Object(m)) = target else {
        return false;
    };
    let mut removed = false;
    for k in EMAIL_KEYS {
        if m.shift_remove(k).is_some() {
            removed = true;
        }
    }
    removed
}

/// `stripSlotCredentialEmail` on a parsed document.
pub fn strip_slot_credential_email(doc: &mut Value) -> bool {
    if !doc.is_object() {
        return false;
    }
    let mut changed = delete_email_keys(Some(doc));
    if delete_email_keys(doc.get_mut("claudeAiOauth")) {
        changed = true;
    }
    if delete_email_keys(doc.get_mut("anthropicApiKey")) {
        changed = true;
    }
    changed
}

/// `stripSlotCredentialEmailBytes`: `Some(new bytes)` only when an email was removed.
pub fn strip_slot_credential_email_bytes(raw: &[u8]) -> Option<Vec<u8>> {
    let mut doc: Value = serde_json::from_slice(raw).ok()?;
    if !strip_slot_credential_email(&mut doc) {
        return None;
    }
    Some(format!("{}\n", js::stringify_pretty(&doc)).into_bytes())
}

/// Slot owner `{uid, gid}` (`slotRuntimeOwner`): 10000 + slot number, gid 987; non-numeric ids share index 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotOwner {
    pub uid: u32,
    pub gid: u32,
}

fn slot_index_from_text(s: &str) -> Option<u64> {
    let digits = if let Some(rest) = s
        .strip_prefix("vm-")
        .or_else(|| s.strip_prefix("VM-"))
        .or_else(|| {
            s.get(..3)
                .filter(|p| p.eq_ignore_ascii_case("vm-"))
                .map(|_| &s[3..])
        }) {
        rest
    } else {
        s
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        // `Number('0')` is 0, which `|| 1` turns into index 1 at the caller.
        return Some(0);
    }
    trimmed.parse().ok()
}

fn env_number(name: &str, fallback: f64) -> f64 {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => {
            let n = js::string_to_number(&v);
            if n.is_finite() { n } else { fallback }
        }
        _ => fallback,
    }
}

/// `slotRuntimeOwner(vm)` from the slot id (and optional display name).
pub fn slot_runtime_owner(vm_id: &str, vm_name: Option<&str>) -> SlotOwner {
    let n = slot_index_from_text(vm_id)
        .filter(|n| *n != 0)
        .or_else(|| vm_name.and_then(slot_index_from_text).filter(|n| *n != 0))
        .unwrap_or(1);
    let base = env_number("KIN_VM_UID_BASE", 10000.0);
    let gid = env_number("KIN_VM_GID", 987.0);
    SlotOwner {
        uid: (base as u64 + n) as u32,
        gid: gid as u32,
    }
}

/// `slotUidGidFromHomeDir`: `<...>/<id>/cli-home`.
pub fn slot_uid_gid_from_home_dir(home_dir: &Path) -> Option<SlotOwner> {
    let s = home_dir.to_string_lossy().replace('\\', "/");
    let s = s.strip_suffix('/').unwrap_or(&s);
    let parent = s.strip_suffix("/cli-home").or_else(|| {
        let lower = s.to_lowercase();
        lower
            .ends_with("/cli-home")
            .then(|| &s[..s.len() - "/cli-home".len()])
    })?;
    let id = parent.rsplit('/').next().filter(|id| !id.is_empty())?;
    Some(slot_runtime_owner(id, None))
}

fn chown_path(p: &Path, owner: SlotOwner, follow: bool) {
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) else {
        return;
    };
    // SAFETY: valid NUL-terminated path; failures (non-root) are ignored like Node's try/catch.
    unsafe {
        if follow {
            libc::chown(c.as_ptr(), owner.uid, owner.gid);
        } else {
            libc::lchown(c.as_ptr(), owner.uid, owner.gid);
        }
    }
}

/// `ensureSlotClaudeOwnership(homeDir)` (owner from the path when not given).
pub fn ensure_slot_claude_ownership(
    home_dir: &Path,
    owner: Option<SlotOwner>,
) -> Result<(), CodedError> {
    assert_safe_slot_credential_paths(home_dir)?;
    let Some(owner) = owner.or_else(|| slot_uid_gid_from_home_dir(home_dir)) else {
        return Ok(());
    };
    let claude_dir = home_dir.join(".claude");
    mkdir_p(&claude_dir, 0o700);
    let mut paths = vec![home_dir.to_path_buf(), claude_dir.clone()];
    for name in [
        "credentials.json",
        "credentials.json.lock",
        ".credentials.json",
    ] {
        paths.push(claude_dir.join(name));
    }
    for p in paths {
        if let Ok(Some(st)) = lstat(&p) {
            chown_path(&p, owner, !st.file_type().is_symlink());
        }
    }
    Ok(())
}

fn chown_slot_credential_file(home_dir: &Path, file: &Path) {
    let _ = ensure_slot_claude_ownership(home_dir, None);
    if let Some(owner) = slot_uid_gid_from_home_dir(home_dir) {
        chown_path(file, owner, true);
    }
}

fn chmod(p: &Path, mode: u32) -> std::io::Result<()> {
    fs::set_permissions(p, fs::Permissions::from_mode(mode))
}

fn mkdir_p(dir: &Path, mode: u32) {
    let mut b = fs::DirBuilder::new();
    b.recursive(true).mode(mode);
    let _ = b.create(dir);
}

fn random_hex(n: usize) -> String {
    uuid::Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(n)
        .collect()
}

/// Temp + fsync + rename + chmod (Node `atomicWriteJson` / `writeAtomicText`, plus fsync).
pub fn atomic_write(file: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    let dir = file.parent().unwrap_or(Path::new("."));
    let base = file
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(
        ".{base}.{}.{}.tmp",
        std::process::id(),
        random_hex(8)
    ));
    replace_file(file, &tmp, data, mode)?;
    let _ = chmod(file, mode);
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// The journal must be durable before the exchange, and the rotation before journal removal.
pub(crate) fn write_refresh_file(file: &Path, data: &[u8]) -> std::io::Result<()> {
    let dir = file.parent().unwrap_or(Path::new("."));
    let id = uuid::Uuid::new_v4();
    let tmp = if file.ends_with(CREDENTIAL_FILE) {
        dir.join(format!(".credentials-{id}.tmp"))
    } else {
        dir.join(format!("{CREDENTIAL_FILE}{ATTEMPT_SUFFIX}.tmp-{id}"))
    };
    replace_file(file, &tmp, data, 0o600)?;
    fs::File::open(dir)?.sync_all()
}

fn replace_file(file: &Path, tmp: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(tmp)?;
    let result = (|| {
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        fs::rename(tmp, file)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// `stripWorkerCredentialEmail(homeDir, {uid, gid})`.
pub fn strip_worker_credential_email(home_dir: &Path, owner: Option<SlotOwner>) -> bool {
    let file = slot_worker_credential_path(home_dir);
    let (raw, prev_mode) = (|| {
        assert_safe_slot_credential_paths(home_dir).ok()?;
        let st = fs::symlink_metadata(&file).ok()?;
        if !st.is_file() {
            return None;
        }
        Some((fs::read(&file).ok()?, st.mode() & 0o777))
    })()
    .unwrap_or((Vec::new(), 0));
    if raw.is_empty() {
        return false;
    }
    let Some(cleaned) = strip_slot_credential_email_bytes(&raw) else {
        return false;
    };
    let _ = chmod(&file, 0o600);
    if atomic_write(&file, &cleaned, 0o600).is_err() {
        return false;
    }
    match owner {
        Some(o) => chown_path(&file, o, true),
        None => chown_slot_credential_file(home_dir, &file),
    }
    let _ = chmod(&file, if prev_mode != 0 { prev_mode } else { 0o444 });
    true
}

#[derive(Debug, Clone, PartialEq)]
struct Grant {
    refresh: String,
    expires: f64,
    account: String,
    mtime_ms: f64,
}

fn regular_oauth_grant(file: &Path) -> Option<Grant> {
    let st = fs::symlink_metadata(file).ok()?;
    if !st.is_file() {
        return None;
    }
    let doc: Value = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
    let oauth = match doc.get("claudeAiOauth") {
        Some(o @ (Value::Object(_) | Value::Array(_))) => o,
        _ => &doc,
    };
    if !matches!(oauth, Value::Object(_) | Value::Array(_)) {
        return None;
    }
    let mtime_ms = st.mtime() as f64 * 1000.0 + (st.mtime_nsec() as f64 / 1e6);
    Some(Grant {
        refresh: js::str_or_empty(or(&[oauth.get("refreshToken"), oauth.get("refresh_token")]))
            .trim()
            .to_string(),
        expires: js::num_or_zero(or(&[
            oauth.get("expiresAt"),
            oauth.get("expires_at"),
            Some(&json!(0)),
        ])),
        account: js::str_or_empty(or(&[oauth.get("accountUuid"), oauth.get("account_uuid")]))
            .trim()
            .to_string(),
        mtime_ms,
    })
}

/// `officialGrantWins`: a different refresh token in the official file wins only when it is the later grant.
fn official_grant_wins(official: Option<&Grant>, worker: Option<&Grant>) -> bool {
    let Some(official) = official.filter(|g| !g.refresh.is_empty()) else {
        return false;
    };
    let Some(worker) = worker.filter(|g| !g.refresh.is_empty()) else {
        return true;
    };
    if official.refresh == worker.refresh {
        return false;
    }
    if !official.account.is_empty()
        && !worker.account.is_empty()
        && official.account != worker.account
    {
        return false;
    }
    if official.expires != worker.expires {
        if worker.expires == 0.0 {
            return true;
        }
        if official.expires == 0.0 {
            return false;
        }
        return official.expires > worker.expires;
    }
    official.mtime_ms > worker.mtime_ms
}

/// `adoptOfficial` option of `ensureOfficialCredentialLink`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptOfficial {
    /// Panel SSOT: never adopt a slot-written `.credentials.json` (every vm2d caller).
    No,
    Yes,
    /// Adopt only over an existing worker grant.
    Rotation,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LinkResult {
    pub wrote: bool,
    pub linked: bool,
    pub adopted: bool,
    pub error: Option<String>,
}

/// `ensureOfficialCredentialLink(homeDir, { uid, gid, create, adoptOfficial })`.
pub fn ensure_official_credential_link(
    home_dir: &Path,
    owner: Option<SlotOwner>,
    create: bool,
    adopt_official: AdoptOfficial,
) -> LinkResult {
    let claude_dir = home_dir.join(".claude");
    let worker_file = claude_dir.join(CREDENTIAL_FILE);
    let official_file = claude_dir.join(OFFICIAL_ALIAS);
    if home_dir.as_os_str().is_empty() {
        return LinkResult {
            error: Some("home missing".into()),
            ..Default::default()
        };
    }
    if let Err(e) = assert_safe_slot_credential_paths(home_dir) {
        return LinkResult {
            error: Some(e.code),
            ..Default::default()
        };
    }
    let worker_grant = regular_oauth_grant(&worker_file);
    let adopt = adopt_official != AdoptOfficial::No
        && (adopt_official != AdoptOfficial::Rotation
            || worker_grant.as_ref().is_some_and(|g| !g.refresh.is_empty()))
        && official_grant_wins(
            regular_oauth_grant(&official_file).as_ref(),
            worker_grant.as_ref(),
        );
    let chown_worker = |owner: Option<SlotOwner>| {
        if let Some(o) = owner {
            chown_path(&worker_file, o, true);
        }
    };
    let adopted_bytes = || -> Vec<u8> {
        let raw = fs::read(&official_file).unwrap_or_default();
        strip_slot_credential_email_bytes(&raw).unwrap_or(raw)
    };
    if !worker_file.exists() {
        if !adopt && !create {
            return LinkResult {
                error: Some("worker credentials.json missing".into()),
                ..Default::default()
            };
        }
        mkdir_p(&claude_dir, 0o700);
        let data = if adopt {
            adopted_bytes()
        } else {
            b"{}\n".to_vec()
        };
        let written = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&worker_file)
            .and_then(|mut f| f.write_all(&data));
        if let Err(e) = written {
            return LinkResult {
                error: Some(js::slice_utf16(&e.to_string(), 200)),
                ..Default::default()
            };
        }
        let _ = chmod(&worker_file, 0o600);
        chown_worker(owner);
    } else if adopt {
        let data = adopted_bytes();
        let _ = chmod(&worker_file, 0o600);
        if let Err(e) = fs::write(&worker_file, &data) {
            return LinkResult {
                error: Some(js::slice_utf16(&e.to_string(), 200)),
                ..Default::default()
            };
        }
        let _ = chmod(&worker_file, 0o600);
        chown_worker(owner);
    } else {
        strip_worker_credential_email(home_dir, owner);
    }
    mkdir_p(&claude_dir, 0o777);
    match fs::symlink_metadata(&official_file) {
        Ok(st) => {
            if st.file_type().is_symlink()
                && fs::read_link(&official_file).is_ok_and(|t| t.as_os_str() == CREDENTIAL_FILE)
            {
                return LinkResult {
                    wrote: true,
                    linked: true,
                    adopted: adopt,
                    error: None,
                };
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return LinkResult {
                error: Some(js::slice_utf16(&e.to_string(), 200)),
                ..Default::default()
            };
        }
    }
    let temp_link = claude_dir.join(format!("{OFFICIAL_ALIAS}.{}.tmp", uuid::Uuid::new_v4()));
    let linked = std::os::unix::fs::symlink(CREDENTIAL_FILE, &temp_link).and_then(|_| {
        if let Some(o) = owner {
            chown_path(&temp_link, o, false);
        }
        fs::rename(&temp_link, &official_file)
    });
    if let Err(e) = linked {
        let _ = fs::remove_file(&temp_link);
        return LinkResult {
            error: Some(js::slice_utf16(&e.to_string(), 200)),
            ..Default::default()
        };
    }
    LinkResult {
        wrote: true,
        linked: true,
        adopted: adopt,
        error: None,
    }
}

/// `sealWorkerCredentialFile`: strip email, slot ownership, 0444, relink without adopting.
pub fn seal_worker_credential_file(home_dir: &Path) -> Result<bool, CodedError> {
    let file = slot_worker_credential_path(home_dir);
    assert_safe_slot_credential_paths(home_dir)?;
    match lstat(&file) {
        Ok(Some(st)) if st.is_file() => {}
        _ => return Ok(false),
    }
    strip_worker_credential_email(home_dir, None);
    chown_slot_credential_file(home_dir, &file);
    let _ = chmod(&file, 0o444);
    ensure_official_credential_link(
        home_dir,
        slot_uid_gid_from_home_dir(home_dir),
        false,
        AdoptOfficial::No,
    );
    Ok(true)
}

/// `ensureSlotSubscriptionType(homeDir, accountTier, { source })` (oauth-credentials.mjs:1170):
/// make `claudeAiOauth.subscriptionType` of the slot's credentials.json name the identified plan
/// (a present type is kept unless it is `pro` under an identified `max`, or an authoritative
/// `profile` / `usage` source says otherwise). Writes only that field (and strips the email keys,
/// like Node); the caller holds the slot's credential turn ([`crate::refresh::RefreshCoordinator::
/// ensure_subscription_type`]). Returns Node's `{ wrote, reason | subscriptionType }`.
pub fn ensure_slot_subscription_type(
    home_dir: &Path,
    account_tier: Option<&Value>,
    source: Option<&str>,
) -> Value {
    let file = slot_worker_credential_path(home_dir);
    if !file.exists() {
        return json!({ "wrote": false, "reason": "missing" });
    }
    let Some(mut doc) = fs::read(&file)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        return json!({ "wrote": false, "reason": "unreadable" });
    };
    if !doc.get("claudeAiOauth").is_some_and(Value::is_object) {
        return json!({ "wrote": false, "reason": "no_oauth" });
    }
    let present = normalize_subscription_type(doc["claudeAiOauth"].get("subscriptionType"));
    let identified = normalize_subscription_type(account_tier);
    let authoritative = matches!(source, Some("profile") | Some("usage"));
    if let Some(p) = present {
        if !(p == "pro" && identified == Some("max"))
            && !(authoritative && identified.is_some_and(|i| i != p))
        {
            chown_slot_credential_file(home_dir, &file);
            return json!({ "wrote": false, "reason": "present" });
        }
    }
    let tier = identified.unwrap_or("pro");
    doc["claudeAiOauth"]["subscriptionType"] = json!(tier);
    strip_slot_credential_email(&mut doc);
    let _ = chmod(&file, 0o600);
    let _ = atomic_write(&file, js::stringify_pretty(&doc).as_bytes(), 0o600);
    chown_slot_credential_file(home_dir, &file);
    json!({ "wrote": true, "subscriptionType": tier })
}

/// `readWorkerCredentialFile`: the JS object shape (secrets included; callers never log it).
pub fn read_worker_credential_file(home_dir: &Path) -> Option<Value> {
    let file = slot_worker_credential_path(home_dir);
    assert_safe_slot_credential_paths(home_dir).ok()?;
    if !file.exists() {
        return None;
    }
    let doc: Value = serde_json::from_slice(&fs::read(&file).ok()?).ok()?;
    Some(worker_credential_view(&doc)).flatten()
}

/// `readSlotCredentialIdentity(homeDir)` (oauth-credentials.mjs:1230): the slot credential file's
/// identity and presence flags (never the secrets); `None` when there is no readable file.
pub fn read_slot_credential_identity(home_dir: &Path) -> Option<Value> {
    read_worker_credential_file(home_dir).map(|c| slot_credential_identity_view(&c))
}

/// The pure half of [`read_slot_credential_identity`] (credential view → identity).
pub fn slot_credential_identity_view(cred: &Value) -> Value {
    let or_null = |k: &str| {
        cred.get(k)
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null)
    };
    json!({
        "account_uuid": or_null("account_uuid"),
        "org_uuid": or_null("org_uuid"),
        "email": or_null("email"),
        "has_access": truthy(cred.get("access_token")),
        "has_refresh": truthy(cred.get("refresh_token")),
        "expires_at": or_null("expires_at"),
        "generation": or_null("_token_version"),
        "source": "slot-credentials.json",
    })
}

/// The pure half of `readWorkerCredentialFile` (document → credential view).
pub fn worker_credential_view(doc: &Value) -> Option<Value> {
    let api = doc
        .get("anthropicApiKey")
        .filter(|a| truthy(Some(a)) && (a.is_object() || a.is_array()));
    let empty = Value::String(String::new());
    let api_key = or(&[
        js::get(api, "apiKey"),
        js::get(api, "api_key"),
        Some(&empty),
    ])
    .cloned()
    .unwrap_or(empty.clone());
    if truthy(Some(&api_key)) || mode::is_api_key_mode(&js::str_or_empty(doc.get("type"))) {
        let mut out = Map::new();
        out.insert("type".into(), json!("apikey"));
        out.insert("mode".into(), json!("apikey"));
        out.insert("access_token".into(), api_key.clone());
        out.insert("api_key".into(), api_key.clone());
        if let Some(b) =
            or(&[js::get(api, "baseUrl"), js::get(api, "base_url")]).filter(|v| truthy(Some(v)))
        {
            out.insert("base_url".into(), b.clone());
        }
        out.insert("refresh_token".into(), json!(""));
        out.insert("expires_at".into(), Value::Null);
        let n = |v: Option<&Value>| {
            v.filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null)
        };
        out.insert("email".into(), n(js::get(api, "email")));
        out.insert(
            "account_uuid".into(),
            n(or(&[
                js::get(api, "accountUuid"),
                js::get(api, "account_uuid"),
            ])),
        );
        out.insert(
            "org_uuid".into(),
            n(or(&[js::get(api, "orgUuid"), js::get(api, "org_uuid")])),
        );
        out.insert("scope".into(), Value::Null);
        out.insert("source".into(), json!("go-slot-worker"));
        let scheme = or(&[
            doc.get("authScheme"),
            doc.get("auth_scheme"),
            js::get(api, "authScheme"),
            js::get(api, "auth_scheme"),
        ]);
        out.insert(
            "auth_scheme".into(),
            json!(resolve_auth_scheme("apikey", scheme)),
        );
        out.insert(
            "_token_version".into(),
            n(or(&[doc.get("kinGeneration"), doc.get("kin_generation")])),
        );
        return Some(Value::Object(out));
    }
    let oauth = match doc.get("claudeAiOauth") {
        Some(o) if truthy(Some(o)) && (o.is_object() || o.is_array()) => o,
        _ => doc,
    };
    if !truthy(Some(oauth)) || !(oauth.is_object() || oauth.is_array()) {
        return None;
    }
    let scope = match oauth.get("scopes") {
        Some(Value::Array(items)) => Value::String(
            items
                .iter()
                .map(|v| {
                    if v.is_null() {
                        String::new()
                    } else {
                        js::to_string(Some(v))
                    }
                })
                .collect::<Vec<_>>()
                .join(" "),
        ),
        _ => or(&[oauth.get("scope"), Some(&Value::Null)])
            .cloned()
            .unwrap_or(Value::Null),
    };
    let mut probe = Map::new();
    let mut put = |k: &str, v: Option<&Value>| {
        if let Some(v) = v {
            probe.insert(k.into(), v.clone());
        }
    };
    put("type", or(&[doc.get("type"), oauth.get("type")]));
    put("mode", or(&[doc.get("mode"), oauth.get("mode")]));
    put("scope", Some(&scope));
    put("scopes", oauth.get("scopes"));
    put(
        "access_token",
        or(&[oauth.get("accessToken"), oauth.get("access_token")]),
    );
    put(
        "refresh_token",
        or(&[oauth.get("refreshToken"), oauth.get("refresh_token")]),
    );
    put("source", oauth.get("source"));
    put("flavor", oauth.get("flavor"));
    let mode = credential_mode_from_oauth(&Value::Object(probe));
    let empty_s = Value::String(String::new());
    let n = |v: Option<&Value>| {
        v.filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let s = |v: Option<&Value>| {
        v.filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(empty_s.clone())
    };
    let mut out = Map::new();
    out.insert("type".into(), json!(mode));
    out.insert("mode".into(), json!(mode));
    out.insert(
        "access_token".into(),
        s(or(&[oauth.get("accessToken"), oauth.get("access_token")])),
    );
    out.insert(
        "refresh_token".into(),
        s(or(&[oauth.get("refreshToken"), oauth.get("refresh_token")])),
    );
    out.insert(
        "expires_at".into(),
        n(or(&[oauth.get("expiresAt"), oauth.get("expires_at")])),
    );
    out.insert(
        "email".into(),
        n(or(&[
            oauth.get("email"),
            oauth.get("emailAddress"),
            oauth.get("email_address"),
        ])),
    );
    out.insert(
        "account_uuid".into(),
        n(or(&[oauth.get("accountUuid"), oauth.get("account_uuid")])),
    );
    out.insert(
        "org_uuid".into(),
        n(or(&[oauth.get("orgUuid"), oauth.get("org_uuid")])),
    );
    out.insert("scope".into(), scope.clone());
    out.insert(
        "subscription_type".into(),
        n(or(&[
            oauth.get("subscriptionType"),
            oauth.get("subscription_type"),
        ])),
    );
    out.insert(
        "rate_limit_tier".into(),
        n(or(&[
            oauth.get("rateLimitTier"),
            oauth.get("rate_limit_tier"),
        ])),
    );
    out.insert("source".into(), json!("go-slot-worker"));
    let scheme = or(&[
        doc.get("authScheme"),
        doc.get("auth_scheme"),
        oauth.get("authScheme"),
        oauth.get("auth_scheme"),
    ]);
    out.insert(
        "auth_scheme".into(),
        json!(resolve_auth_scheme(mode, scheme)),
    );
    out.insert(
        "_token_version".into(),
        n(or(&[
            oauth.get("kinGeneration"),
            oauth.get("kin_generation"),
        ])),
    );
    if let Some(mp) =
        or(&[doc.get("machineProfile"), doc.get("machine_profile")]).filter(|v| truthy(Some(v)))
    {
        out.insert("machine_profile".into(), to_public_slot_machine_profile(mp));
    }
    Some(Value::Object(out))
}

const SECRET_SEED_KEYS: [&str; 4] = ["tool_id_seed", "session_id_seed", "cwd_seed", "account_key"];

/// identity/slot-machine-profile.mjs `toPublicSlotMachineProfile`.
pub fn to_public_slot_machine_profile(profile: &Value) -> Value {
    let Value::Object(src) = profile else {
        return if profile.is_array() {
            json!({})
        } else {
            Value::Null
        };
    };
    let linux = src.get("os_family") == Some(&json!("linux"));
    let mut out = Map::new();
    for (key, value) in src {
        if SECRET_SEED_KEYS.contains(&key.as_str()) {
            continue;
        }
        if !linux && key.starts_with("linux_") {
            continue;
        }
        if key == "git_persona"
            && let Value::Object(persona) = value
        {
            let mut p = persona.clone();
            p.shift_remove("feistel_seed");
            out.insert(key.clone(), Value::Object(p));
            continue;
        }
        out.insert(key.clone(), value.clone());
    }
    Value::Object(out)
}

/// Where `writeWorkerCredentialFile` takes the public machine profile from
/// (`resolveCredentialPublicMachineProfile`, oauth-credentials.mjs:822). The CRAG-manifest checks are the
/// slot package's; it passes their verdicts in.
#[derive(Debug, Clone, Default)]
pub enum MachineProfileSource {
    /// `includeMachineProfile: false`.
    #[default]
    Exclude,
    /// `options.machineProfile` / `options.vm.machine_profile` / `cred.machineProfile` (raw; projected here).
    Explicit(Value),
    /// No explicit profile: keep the previous file's profile, else the vm.json one, subject to the kernel.
    Resolve {
        /// `slotManifest != null && !supportsSlotMachineProfileKernel(...)`.
        slot_explicitly_unsupported: bool,
        /// `supportsSlotMachineProfileKernel(...)` (false when no manifest).
        kernel_supports: bool,
        /// vm.json of the slot, when `<project>/vms/<id>.json` exists.
        vm_doc: Option<Value>,
    },
}

fn resolve_machine_profile(
    file: &Path,
    cred: &Value,
    source: &MachineProfileSource,
) -> Option<Value> {
    match source {
        MachineProfileSource::Exclude => None,
        MachineProfileSource::Explicit(p) => {
            let projected = to_public_slot_machine_profile(p);
            (!projected.is_null()).then_some(projected)
        }
        MachineProfileSource::Resolve {
            slot_explicitly_unsupported,
            kernel_supports,
            vm_doc,
        } => {
            let identity = mode::flatten_oauth_identity(cred);
            let next_uuid = identity
                .account_uuid
                .or_else(|| {
                    let v =
                        js::str_or_empty(or(&[cred.get("account_uuid"), cred.get("accountUuid")]));
                    (!v.trim().is_empty()).then(|| v.trim().to_string())
                })
                .unwrap_or_default();
            if !slot_explicitly_unsupported
                && let Ok(raw) = fs::read(file)
                && let Ok(prev) = serde_json::from_slice::<Value>(&raw)
            {
                let o = prev.get("claudeAiOauth");
                let prev_uuid =
                    js::str_or_empty(or(&[js::get(o, "accountUuid"), js::get(o, "account_uuid")]))
                        .trim()
                        .to_string();
                if let Some(mp) = or(&[prev.get("machineProfile"), prev.get("machine_profile")])
                    .filter(|v| truthy(Some(v)) && (v.is_object() || v.is_array()))
                    && (next_uuid.is_empty() || prev_uuid.is_empty() || prev_uuid == next_uuid)
                {
                    return Some(to_public_slot_machine_profile(mp));
                }
            }
            let vm = vm_doc.as_ref()?;
            let mp = vm.get("machine_profile").filter(|v| truthy(Some(v)))?;
            let vm_uuid = js::str_or_empty(or(&[
                js::get(vm.get("claude"), "account_uuid"),
                vm.get("account_uuid"),
            ]))
            .trim()
            .to_string();
            ((next_uuid.is_empty() || vm_uuid.is_empty() || vm_uuid == next_uuid)
                && *kernel_supports)
                .then(|| to_public_slot_machine_profile(mp))
        }
    }
}

/// Options of `writeWorkerCredentialFile`.
#[derive(Debug, Clone)]
pub struct WriteOptions {
    pub machine_profile: MachineProfileSource,
    /// `inheritSubscriptionType !== false`.
    pub inherit_subscription_type: bool,
    /// Generation used when the credential carries none (`Date.now()` in Node); injectable for tests.
    pub now_ms: Option<i64>,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            machine_profile: MachineProfileSource::Exclude,
            inherit_subscription_type: true,
            now_ms: None,
        }
    }
}

/// SAFEFIX M3: the slot's credential on disk is newer than `incoming` (same account; the caller
/// decides that). `disk` is the [`read_worker_credential_file`] view, `incoming` any
/// `{ refresh_token, expires_at }` shape (snake or camel case). Newer = a different, non-empty
/// refresh token on disk whose expiry is later than the incoming one: writing `incoming` would put
/// an older grant — whose refresh token may already have been rotated (`refresh_token_reused`) —
/// over the live one. The same refresh token, a missing expiry on either side, or an API key is
/// never "newer".
pub fn credential_newer_on_disk(disk: &Value, incoming: &Value) -> bool {
    let rt = |v: &Value| {
        js::str_or_empty(or(&[v.get("refresh_token"), v.get("refreshToken")]))
            .trim()
            .to_string()
    };
    let exp = |v: &Value| expires_at_to_ms(or(&[v.get("expires_at"), v.get("expiresAt")]));
    let (d_rt, i_rt) = (rt(disk), rt(incoming));
    if d_rt.is_empty() || i_rt.is_empty() || d_rt == i_rt {
        return false;
    }
    let (d_exp, i_exp) = (exp(disk), exp(incoming));
    d_exp > 0.0 && i_exp > 0.0 && d_exp > i_exp
}

/// expiresAtToMs: seconds below 1e10 become milliseconds.
pub fn expires_at_to_ms(v: Option<&Value>) -> f64 {
    let n = js::num_or_zero(v);
    if n == 0.0 {
        return 0.0;
    }
    if n < 10_000_000_000.0 { n * 1000.0 } else { n }
}

/// `normalizeOauth` (oauth-credentials.mjs:328), as the JS object.
pub fn normalize_oauth(cred: &Value, now_ms: i64) -> Value {
    let empty = json!("");
    let access = or(&[
        cred.get("access_token"),
        cred.get("accessToken"),
        Some(&empty),
    ])
    .cloned()
    .unwrap_or(json!(""));
    let refresh = or(&[
        cred.get("refresh_token"),
        cred.get("refreshToken"),
        Some(&empty),
    ])
    .cloned()
    .unwrap_or(json!(""));
    let zero = json!(0);
    let mut exp = or(&[cred.get("expires_at"), cred.get("expiresAt"), Some(&zero)])
        .cloned()
        .unwrap_or(zero.clone());
    // `exp > 10_000_000_000` uses JS relational coercion.
    let exp_n = js::to_number(Some(&exp));
    if truthy(Some(&exp)) && exp_n > 10_000_000_000.0 {
        exp = js::num((exp_n / 1000.0).floor());
    }
    if !truthy(Some(&exp)) && truthy(cred.get("expires_in")) {
        exp = js::num((now_ms as f64 / 1000.0).floor() + js::to_number(cred.get("expires_in")));
    }
    let scopes: Vec<Value> = match cred.get("scopes") {
        Some(Value::Array(items)) => items.iter().filter(|v| truthy(Some(v))).cloned().collect(),
        _ => vec![],
    };
    let identity = mode::flatten_oauth_identity(cred);
    let s = |v: Option<String>| v.map(Value::String).unwrap_or(Value::Null);
    let scope = if truthy(cred.get("scope")) {
        cred.get("scope").cloned().unwrap_or(Value::Null)
    } else if !scopes.is_empty() {
        Value::String(
            scopes
                .iter()
                .map(|v| js::to_string(Some(v)))
                .collect::<Vec<_>>()
                .join(" "),
        )
    } else {
        Value::Null
    };
    json!({
        "access_token": access,
        "refresh_token": refresh,
        "expires_at": if truthy(Some(&exp)) { exp } else { Value::Null },
        "email": s(identity.email),
        "account_uuid": s(identity.account_uuid),
        "org_uuid": s(identity.org_uuid),
        "subscription_type": identity.subscription_type.map(|t| json!(t)).unwrap_or(Value::Null),
        "rate_limit_tier": s(identity.rate_limit_tier),
        "scope": scope,
        "source": or(&[cred.get("source"), Some(&Value::Null)]).cloned().unwrap_or(Value::Null),
        "session_key": or(&[cred.get("session_key"), cred.get("sessionKey"), Some(&Value::Null)]).cloned().unwrap_or(Value::Null),
        "_token_version": or(&[
            cred.get("_token_version"),
            cred.get("token_version"),
            cred.get("kinGeneration"),
            cred.get("kin_generation"),
            Some(&Value::Null),
        ])
        .cloned()
        .unwrap_or(Value::Null),
    })
}

/// `writeWorkerCredentialFile(homeDir, cred, options)`: the import / commit writer. Returns the file path,
/// `Ok(None)` when the credential has nothing to write (Node returns null).
pub fn write_worker_credential_file(
    home_dir: &Path,
    cred: &Value,
    opts: &WriteOptions,
) -> Result<Option<PathBuf>, CodedError> {
    let file = slot_worker_credential_path(home_dir);
    assert_safe_slot_credential_paths(home_dir)?;
    let mode = credential_mode_from_oauth(cred);
    let auth_scheme =
        resolve_auth_scheme(mode, or(&[cred.get("auth_scheme"), cred.get("authScheme")]));
    let public_profile = resolve_machine_profile(&file, cred, &opts.machine_profile);
    let now = opts.now_ms.unwrap_or_else(js::now_ms);
    let io = |e: std::io::Error| CodedError::new("credential_write_failed", &e.to_string());
    if mode == CREDENTIAL_APIKEY {
        let api_key = js::str_or_empty(or(&[
            cred.get("api_key"),
            cred.get("apiKey"),
            cred.get("access_token"),
            cred.get("accessToken"),
        ]))
        .trim()
        .to_string();
        if api_key.is_empty() {
            return Ok(None);
        }
        mkdir_p(file.parent().unwrap_or(home_dir), 0o700);
        ensure_slot_claude_ownership(home_dir, None)?;
        if file.exists() {
            let _ = chmod(&file, 0o600);
        }
        let default_base = json!("https://api.anthropic.com");
        let base = or(&[
            cred.get("base_url"),
            cred.get("baseUrl"),
            Some(&default_base),
        ])
        .cloned()
        .unwrap_or(default_base.clone());
        let mut doc = Map::new();
        doc.insert("type".into(), json!("apikey"));
        doc.insert("authScheme".into(), json!(auth_scheme));
        doc.insert(
            "anthropicApiKey".into(),
            json!({ "apiKey": api_key, "baseUrl": base }),
        );
        if let Some(p) = public_profile {
            doc.insert("machineProfile".into(), p);
        }
        atomic_write(
            &file,
            js::stringify_pretty(&Value::Object(doc)).as_bytes(),
            0o600,
        )
        .map_err(io)?;
        chown_slot_credential_file(home_dir, &file);
        let _ = chmod(&file, 0o444);
        ensure_official_credential_link(home_dir, None, false, AdoptOfficial::No);
        return Ok(Some(file));
    }
    let n = normalize_oauth(cred, now);
    if !truthy(n.get("access_token")) && !truthy(n.get("refresh_token")) {
        return Ok(None);
    }
    let mut scopes: Vec<Value> = match cred.get("scopes") {
        Some(Value::Array(items)) => items.iter().filter(|v| truthy(Some(v))).cloned().collect(),
        _ => js::str_or_empty(or(&[n.get("scope"), cred.get("scope")]))
            .split_whitespace()
            .map(|s| json!(s))
            .collect(),
    };
    if is_official_setup_token_mode(mode) {
        scopes = vec![json!("user:inference")];
    } else if is_setup_token_mode(mode) {
        scopes = scopes
            .into_iter()
            .map(|s| {
                if s == json!("inference") {
                    json!("user:inference")
                } else {
                    s
                }
            })
            .collect();
        if !scopes.contains(&json!("user:inference")) {
            scopes = vec![json!("user:inference")];
        }
    }
    let expires_at_ms = expires_at_to_ms(n.get("expires_at"));
    let mut previous_type: Option<&'static str> = None;
    if opts.inherit_subscription_type
        && let Ok(raw) = fs::read(&file)
        && let Ok(prev) = serde_json::from_slice::<Value>(&raw)
    {
        let o = prev.get("claudeAiOauth");
        let low = |v: Option<&Value>| js::str_or_empty(v).trim().to_lowercase();
        let prev_uuid = low(or(&[js::get(o, "accountUuid"), js::get(o, "account_uuid")]));
        let next_uuid = low(n.get("account_uuid"));
        let prev_org = low(or(&[js::get(o, "orgUuid"), js::get(o, "org_uuid")]));
        let next_org = low(n.get("org_uuid"));
        let same_uuid = prev_uuid.is_empty() || next_uuid.is_empty() || prev_uuid == next_uuid;
        let same_org = prev_org.is_empty() || next_org.is_empty() || prev_org == next_org;
        if same_uuid && same_org {
            previous_type = normalize_subscription_type(js::get(o, "subscriptionType"));
        }
    }
    let subscription_type = normalize_subscription_type(or(&[
        cred.get("subscription_type"),
        cred.get("subscriptionType"),
    ]))
    .or_else(|| normalize_subscription_type(cred.get("account_tier")))
    .or(previous_type);
    let mut oauth = Map::new();
    oauth.insert(
        "accessToken".into(),
        or(&[n.get("access_token"), Some(&json!(""))])
            .cloned()
            .unwrap_or(json!("")),
    );
    if truthy(n.get("refresh_token")) && !is_official_setup_token_mode(mode) {
        oauth.insert(
            "refreshToken".into(),
            n.get("refresh_token").cloned().unwrap_or(Value::Null),
        );
    }
    if expires_at_ms != 0.0 {
        oauth.insert("expiresAt".into(), js::num(expires_at_ms));
    }
    if truthy(n.get("account_uuid")) {
        oauth.insert("accountUuid".into(), n["account_uuid"].clone());
    }
    if truthy(n.get("org_uuid")) {
        oauth.insert("orgUuid".into(), n["org_uuid"].clone());
    }
    if !scopes.is_empty() {
        oauth.insert("scopes".into(), Value::Array(scopes));
    }
    if is_any_setup_token_mode(mode) {
        oauth.insert("type".into(), json!(mode));
    }
    if let Some(t) = subscription_type {
        oauth.insert("subscriptionType".into(), json!(t));
    }
    if truthy(n.get("rate_limit_tier")) {
        oauth.insert("rateLimitTier".into(), n["rate_limit_tier"].clone());
    }
    let gen_n = js::to_number(or(&[
        n.get("_token_version"),
        cred.get("kinGeneration"),
        cred.get("kin_generation"),
    ]));
    let generation = if gen_n.is_nan() || gen_n == 0.0 {
        js::num(now as f64)
    } else {
        js::num(gen_n)
    };
    oauth.insert("kinGeneration".into(), generation.clone());
    mkdir_p(file.parent().unwrap_or(home_dir), 0o700);
    ensure_slot_claude_ownership(home_dir, None)?;
    if file.exists() {
        let _ = chmod(&file, 0o600);
    }
    let mut doc = Map::new();
    doc.insert("type".into(), json!(mode));
    doc.insert("authScheme".into(), json!(auth_scheme));
    doc.insert("kinGeneration".into(), generation);
    doc.insert("claudeAiOauth".into(), Value::Object(oauth));
    if let Some(p) = public_profile {
        doc.insert("machineProfile".into(), p);
    }
    let mut doc = Value::Object(doc);
    strip_slot_credential_email(&mut doc);
    atomic_write(&file, js::stringify_pretty(&doc).as_bytes(), 0o600).map_err(io)?;
    chown_slot_credential_file(home_dir, &file);
    let _ = chmod(&file, 0o444);
    ensure_official_credential_link(home_dir, None, false, AdoptOfficial::No);
    Ok(Some(file))
}

/// `wipeSlotSessionAndTelemetryState(slotDir)`: per-account caches on account swap / clear / reset.
pub fn wipe_slot_session_and_telemetry_state(slot_dir: &Path) -> Vec<String> {
    let mut removed = Vec::new();
    match lstat(slot_dir) {
        Ok(Some(st)) if !st.file_type().is_symlink() && st.is_dir() => {}
        _ => return removed,
    }
    let targets: [&[&str]; 4] = [
        &["run", "work", ".crag-sessions"],
        &["cli-home", ".claude", "crag-v3-continuations"],
        &["run", "telemetry-upload.log"],
        &["cli-home", ".claude", "telemetry"],
    ];
    'outer: for segments in targets {
        let mut current = slot_dir.to_path_buf();
        for seg in &segments[..segments.len() - 1] {
            current = current.join(seg);
            match lstat(&current) {
                Ok(Some(st)) if !st.file_type().is_symlink() && st.is_dir() => {}
                _ => continue 'outer,
            }
        }
        let leaf = current.join(segments[segments.len() - 1]);
        let Ok(Some(st)) = lstat(&leaf) else { continue };
        let gone = if st.is_dir() {
            fs::remove_dir_all(&leaf)
        } else {
            fs::remove_file(&leaf)
        };
        if gone.is_ok() {
            removed.push(segments.join("/"));
        }
    }
    removed
}
