//! `createGeminiCragSubscription` (gemini/subscription.mjs:494-1963): storage, Authority calls with
//! credential recovery, status, sync, recover, expired-quota refresh, redemption, seat binding /
//! release / auto-ensure, deferred releases, orders, claim by order, migration, identity rebuild
//! and upgrade.

use super::tokens::{
    HostClaims, PRODUCT, effective_granted_slots, is_hex64, parse_machine_code, sha256_hex,
    valid_vm_id, valid_voucher, verify_host_entitlement, verify_slot_permit,
};
use super::{GResult, gfail};
use crate::error::PanelError;
use crate::host_api::HostApi;
use crate::jsv::{to_js_string, trim, truthy};
use async_trait::async_trait;
use base64::Engine as _;
use ed25519_dalek::VerifyingKey;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use vm2_crag::fetch::{Fetch, FetchRequest};

pub const DEFAULT_AUTHORITY: &str = "https://www.vm2api.org/gemini";
const HOST_DOMAIN: &str = "crag-gemini-host-v1:";
const MAX_DEFERRED_RELEASES: usize = 10_000;
const MAX_DEFERRED_RELEASE_BYTES: usize = 4 * 1024 * 1024;
const AUTO_BIND_BACKOFF_MS: i64 = 30_000;
const AUTHORITY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

const AUTHORITY_ERRORS: &[(&str, u16)] = &[
    ("redeem_unavailable", 404),
    ("host_redeem_conflict", 409),
    ("issuer_mismatch", 409),
    ("payload_key_unknown", 400),
    ("payload_key_conflict", 409),
    ("host_binding_conflict", 409),
    ("host_subscription_inactive", 403),
    ("auth_forbidden", 403),
    ("not_found", 404),
    ("slot_limit_reached", 409),
    ("renewal_unavailable", 409),
    ("host_transfer_cooldown", 409),
    ("request_conflict", 409),
    ("invalid_request", 400),
    ("license_invalid", 400),
    ("license_binding_mismatch", 400),
];

pub const RECOVERABLE_SEAT_CODES: &[&str] = &[
    "license_required",
    "license_binding_mismatch",
    "license_expired",
    "license_payload_key_mismatch",
    "license_format_superseded",
];

/// The trusted package authority (`readCragGeminiPackageAuthority` result).
#[derive(Clone, Debug)]
pub struct PackageAuthority {
    pub public_key: VerifyingKey,
    pub issuer_id: String,
    pub payload_key_id: String,
}

/// Package trust + capability probes (payload.mjs, `probeCragGeminiCapabilities`); the payload
/// install is package S6b's.
#[async_trait]
pub trait PackageTrust: Send + Sync {
    /// `packageAuthority()`: `Err` = `gemini_subscription_package_unready`.
    fn authority(&self) -> GResult<PackageAuthority>;
    /// `probeSupportsWrapV2()`.
    async fn supports_wrap_v2(&self) -> bool {
        false
    }
}

type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// A local entitlement (`{ hostId, code, claims }`).
#[derive(Clone, Debug)]
pub struct Local {
    pub host_id: String,
    pub code: String,
    pub claims: HostClaims,
}

/// Files under `<data>/crag-gemini-subscription/{public,private}`.
#[derive(Clone, Debug)]
pub struct Paths {
    pub public_dir: PathBuf,
    pub private_dir: PathBuf,
}

impl Paths {
    /// `cragGeminiSubscriptionPublicDirectory(projectRoot, dataDir)` + siblings.
    pub fn new(data_dir: &Path) -> Self {
        let public = data_dir.join("crag-gemini-subscription").join("public");
        let private = data_dir.join("crag-gemini-subscription").join("private");
        Self {
            public_dir: public,
            private_dir: private,
        }
    }
    fn host_id(&self) -> PathBuf {
        self.public_dir.join("host_id")
    }
    fn entitlement(&self) -> PathBuf {
        self.public_dir.join("entitlement.code")
    }
    fn sync_marker(&self) -> PathBuf {
        self.public_dir.join("sync-pending")
    }
    fn credential(&self) -> PathBuf {
        self.private_dir.join("credential")
    }
    fn deferred(&self) -> PathBuf {
        self.private_dir.join("deferred-releases.json")
    }
}

/// `readOptionalFile(file, limit)`: `Ok(None)` when missing.
fn read_optional(file: &Path, limit: usize) -> GResult<Option<String>> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc_nofollow() | libc_nonblock())
        .open(file);
    let mut f = match f {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(gfail("license_invalid", 503)),
    };
    let meta = f.metadata().map_err(|_| gfail("license_invalid", 503))?;
    if !meta.is_file() || meta.len() as usize > limit {
        return Err(gfail("license_invalid", 503));
    }
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut f, &mut buf).map_err(|_| gfail("license_invalid", 503))?;
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| gfail("license_invalid", 503))
}

fn libc_nofollow() -> i32 {
    #[cfg(target_os = "linux")]
    {
        0o400000
    }
    #[cfg(not(target_os = "linux"))]
    {
        0x0100
    }
}

fn libc_nonblock() -> i32 {
    #[cfg(target_os = "linux")]
    {
        0o4000
    }
    #[cfg(not(target_os = "linux"))]
    {
        0x0004
    }
}

/// `publishFile(file, value, mode, createOnly)`: temp file + fsync + rename (or link).
fn publish(file: &Path, value: &str, mode: u32, create_only: bool) -> GResult<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = file.parent().ok_or_else(|| gfail("license_invalid", 503))?;
    let mut rnd = [0u8; 16];
    let _ = getrandom::getrandom(&mut rnd);
    let temp = dir.join(format!(".{}.tmp", hex::encode(rnd)));
    let io = |_: std::io::Error| -> PanelError { gfail("license_invalid", 503) };
    let res = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temp)?;
        f.write_all(value.as_bytes())?;
        f.sync_all()?;
        if create_only {
            std::fs::hard_link(&temp, file)?;
        } else {
            std::fs::rename(&temp, file)?;
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&temp);
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    res.map_err(io)
}

fn remove(file: &Path) {
    let _ = std::fs::remove_file(file);
}

/// `GeminiCragSubscription`.
pub struct GeminiCragSubscription {
    paths: Paths,
    origin: String,
    fetch: Arc<dyn Fetch>,
    trust: Arc<dyn PackageTrust>,
    host: Arc<dyn HostApi>,
    machine_id_candidates: Vec<PathBuf>,
    clock: Clock,
    busy: AtomicBool,
    auto_bind_backoff: Mutex<HashMap<String, i64>>,
    deferred_flush_backoff_until: Mutex<i64>,
    last_expiry_refresh: Mutex<Option<(String, i64)>>,
    last_credential_recovery: Mutex<Option<(String, String)>>,
}

/// What `syncFromAuthorityLocked` returns.
struct Synced {
    host_id: String,
    local: Option<Local>,
    remote: Option<Value>,
    cleared_orphan: bool,
    credential_recovery: Option<String>,
}

fn authority_status(code: &str) -> Option<u16> {
    AUTHORITY_ERRORS
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, s)| *s)
}

fn with_request_id(mut e: PanelError, id: Option<String>) -> PanelError {
    e.authority_request_id = id;
    e
}

/// `resolveOrigin(origin)`.
pub fn resolve_origin(origin: Option<&str>) -> GResult<String> {
    let value = origin.map(str::to_owned).unwrap_or_else(|| {
        std::env::var("KIN_CRAG_GEMINI_AUTHORITY_URL")
            .unwrap_or_else(|_| DEFAULT_AUTHORITY.to_owned())
    });
    let normalized = trim(&value).trim_end_matches('/').to_owned();
    static HTTPS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^https://[A-Za-z0-9.-]+(?::[1-9][0-9]{0,4})?(?:/[A-Za-z0-9_-]+)*$")
            .expect("re")
    });
    static LOCAL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^http://127\.0\.0\.1:[1-9][0-9]{0,4}(?:/[A-Za-z0-9_-]+)*$").expect("re")
    });
    if normalized != DEFAULT_AUTHORITY
        && !HTTPS.is_match(&normalized)
        && !LOCAL.is_match(&normalized)
    {
        return Err(gfail("license_unconfigured", 503));
    }
    Ok(normalized)
}

impl GeminiCragSubscription {
    pub fn new(
        data_dir: &Path,
        origin: Option<&str>,
        fetch: Arc<dyn Fetch>,
        trust: Arc<dyn PackageTrust>,
        host: Arc<dyn HostApi>,
        machine_id_file: Option<PathBuf>,
        clock: Clock,
    ) -> GResult<Self> {
        Ok(Self {
            paths: Paths::new(data_dir),
            origin: resolve_origin(origin)?,
            fetch,
            trust,
            host,
            machine_id_candidates: match machine_id_file {
                Some(f) => vec![f],
                None => vec![
                    PathBuf::from("/run/crag-host-machine-id"),
                    PathBuf::from("/etc/machine-id"),
                ],
            },
            clock,
            busy: AtomicBool::new(false),
            auto_bind_backoff: Mutex::new(HashMap::new()),
            deferred_flush_backoff_until: Mutex::new(0),
            last_expiry_refresh: Mutex::new(None),
            last_credential_recovery: Mutex::new(None),
        })
    }

    fn now_ms(&self) -> i64 {
        (self.clock)()
    }

    fn now_s(&self) -> i64 {
        self.now_ms().div_euclid(1000)
    }

    pub fn public_dir(&self) -> &Path {
        &self.paths.public_dir
    }

    fn ensure_storage(&self) -> GResult<()> {
        use std::os::unix::fs::PermissionsExt;
        let io = |_| gfail("license_invalid", 503);
        std::fs::create_dir_all(&self.paths.public_dir).map_err(io)?;
        std::fs::create_dir_all(&self.paths.private_dir).map_err(io)?;
        std::fs::set_permissions(
            &self.paths.public_dir,
            std::fs::Permissions::from_mode(0o755),
        )
        .map_err(io)?;
        std::fs::set_permissions(
            &self.paths.private_dir,
            std::fs::Permissions::from_mode(0o700),
        )
        .map_err(io)?;
        Ok(())
    }

    /// `resolveHostId(create)`.
    fn resolve_host_id(&self, create: bool) -> GResult<String> {
        if create {
            self.ensure_storage()?;
        }
        if let Some(saved) = read_optional(&self.paths.host_id(), 128)? {
            let s = trim(&saved).to_owned();
            if !s.is_empty() {
                if !is_hex64(&s) {
                    return Err(gfail("license_invalid", 503));
                }
                return Ok(s);
            }
        }
        let mut raw = None;
        for c in &self.machine_id_candidates {
            if let Ok(text) = std::fs::read_to_string(c) {
                let t = trim(&text).to_lowercase().replace('-', "");
                if t.len() == 32
                    && t.bytes().all(|b| b.is_ascii_hexdigit())
                    && t != "0".repeat(32)
                    && t != "f".repeat(32)
                {
                    raw = Some(t);
                    break;
                }
            }
        }
        let derived = match raw {
            Some(r) => sha256_hex(format!("{HOST_DOMAIN}{r}").as_bytes()),
            None => {
                let mut b = [0u8; 16];
                let _ = getrandom::getrandom(&mut b);
                sha256_hex(format!("{HOST_DOMAIN}{}", hex::encode(b)).as_bytes())
            }
        };
        if create {
            let _ = publish(&self.paths.host_id(), &format!("{derived}\n"), 0o644, true);
        }
        Ok(derived)
    }

    /// `resolveCredential(hostId, initialize)`.
    fn resolve_credential(&self, host_id: &str, initialize: bool) -> GResult<String> {
        self.ensure_storage()?;
        if let Some(saved) = read_optional(&self.paths.credential(), 128)? {
            let s = trim(&saved).to_owned();
            if !s.is_empty() {
                if !valid_voucher(&format!("CRAGR1.{s}")) {
                    return Err(gfail("license_invalid", 503));
                }
                return Ok(s);
            }
        }
        if !initialize {
            return Err(gfail("gemini_subscription_not_active", 409));
        }
        let mut b = [0u8; 32];
        let _ = getrandom::getrandom(&mut b);
        let generated = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        publish(
            &self.paths.credential(),
            &format!("{generated}\n"),
            0o600,
            true,
        )?;
        if read_optional(&self.paths.host_id(), 128)?.is_none() {
            publish(&self.paths.host_id(), &format!("{host_id}\n"), 0o644, true)?;
        }
        Ok(generated)
    }

    fn stored_credential(&self) -> Option<String> {
        let raw = read_optional(&self.paths.credential(), 128)
            .ok()
            .flatten()?;
        let t = trim(&raw).to_owned();
        valid_voucher(&format!("CRAGR1.{t}")).then_some(t)
    }

    /// `packageAuthority()`.
    fn package_authority(&self) -> GResult<PackageAuthority> {
        self.trust
            .authority()
            .map_err(|_| gfail("gemini_subscription_package_unready", 409))
    }

    /// `ensurePackageAuthority()`: one `ensure-payload` host call when the package is not ready.
    async fn ensure_package_authority(&self) -> GResult<PackageAuthority> {
        match self.package_authority() {
            Ok(a) => Ok(a),
            Err(e) => {
                if self
                    .host
                    .call("ensure-payload", crate::jsv::empty())
                    .await
                    .is_err()
                {
                    return Err(e);
                }
                self.package_authority()
            }
        }
    }

    fn record_credential_recovery(&self, host_id: &str, recovery: Option<&str>) {
        let mut slot = self.last_credential_recovery.lock();
        match recovery.filter(|r| !r.is_empty() && *r != "unavailable") {
            Some(r) => *slot = Some((host_id.to_owned(), r.to_owned())),
            None => {
                if slot.as_ref().is_some_and(|(h, _)| h == host_id) {
                    *slot = None;
                }
            }
        }
    }

    fn remembered_credential_recovery(&self, host_id: &str) -> Option<String> {
        self.last_credential_recovery
            .lock()
            .as_ref()
            .filter(|(h, _)| h == host_id)
            .map(|(_, r)| r.clone())
    }

    /// Only an unactivated Gemini host with no local entitlement file may automatically rebuild
    /// its identity once when the Authority explicitly rejects its credential with HTTP 403
    /// `auth_forbidden`.
    fn can_auto_rebuild_for_auth_rejection(
        &self,
        previous: Option<&Local>,
        err: &PanelError,
    ) -> bool {
        previous.is_none()
            && !self.paths.entitlement().exists()
            && err.code() == "auth_forbidden"
            && err.status() == Some(403)
            && matches!(
                err.recovery.as_deref(),
                Some("host_id_collision" | "not_activated")
            )
    }

    /// `readLocalEntitlement(authority)`.
    fn read_local(&self, authority: &PackageAuthority) -> GResult<Option<Local>> {
        let host = read_optional(&self.paths.host_id(), 128)?
            .map(|s| trim(&s).to_owned())
            .filter(|s| !s.is_empty());
        let code = read_optional(
            &self.paths.entitlement(),
            super::tokens::MAX_HOST_ENTITLEMENT_BYTES + 1,
        )?
        .map(|s| trim(&s).to_owned())
        .filter(|s| !s.is_empty());
        let (Some(host_id), Some(code)) = (host, code) else {
            return Ok(None);
        };
        let claims =
            verify_host_entitlement(&code, &host_id, &authority.public_key, true, self.now_s())?;
        Ok(Some(Local {
            host_id,
            code,
            claims,
        }))
    }

    /// `callAuthority(action, hostId, credential, body, { extraHeaders })`.
    async fn call_authority(
        &self,
        action: &str,
        host_id: &str,
        cred: Option<&str>,
        body: Map<String, Value>,
        wrap_v2: bool,
    ) -> GResult<Value> {
        let mut headers = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("accept".to_owned(), "application/json".to_owned()),
        ];
        if wrap_v2 {
            headers.push(("x-crag-wrap".to_owned(), "2".to_owned()));
        }
        if let Some(c) = cred.filter(|c| !c.is_empty()) {
            headers.push(("authorization".to_owned(), format!("Bearer {c}")));
        }
        let payload = if action == "migrate" {
            Value::Object(body)
        } else {
            let mut m = Map::new();
            m.insert("host_id".into(), Value::from(host_id));
            for (k, v) in body {
                m.insert(k, v);
            }
            Value::Object(m)
        };
        let req = FetchRequest {
            method: "POST".into(),
            url: format!("{}/v1/host-subscriptions/{action}", self.origin),
            headers,
            body: Some(vm2_catalog::gemini_policy::js::stringify(&payload).into_bytes()),
            cache_no_store: true,
            timeout: AUTHORITY_TIMEOUT,
            max_body: super::tokens::MAX_HOST_ENTITLEMENT_BYTES + 65536,
        };
        let mut status = 502;
        let mut code: Option<String> = None;
        let mut request_id = None;
        if let Ok(resp) = self.fetch.fetch(req).await {
            status = resp.status;
            request_id = resp.header("x-request-id");
            if let Ok(json) = serde_json::from_slice::<Value>(&resp.body) {
                let ok = (200..300).contains(&resp.status);
                if ok
                    && json.get("ok") == Some(&Value::Bool(true))
                    && json
                        .get("data")
                        .is_some_and(|d| d.is_object() || d.is_array())
                {
                    return Ok(json["data"].clone());
                }
                if json.get("ok") == Some(&Value::Bool(false))
                    && let Some(c) = json
                        .get("error")
                        .and_then(|e| e.get("code"))
                        .and_then(Value::as_str)
                    && authority_status(c).is_some()
                {
                    code = Some(c.to_owned());
                }
            }
        }
        if let Some(c) = code {
            let st = authority_status(&c).unwrap_or(status);
            return Err(with_request_id(gfail(&c, st), request_id));
        }
        Err(with_request_id(
            gfail("gemini_subscription_authority_unavailable", 502),
            request_id,
        ))
    }

    /// `callAuthorityWithRecovery(...)`.
    async fn call_authority_recovering(
        &self,
        action: &str,
        host_id: &str,
        cred: &str,
        body: Map<String, Value>,
        local: Option<&Local>,
    ) -> GResult<Value> {
        match self
            .call_authority(action, host_id, Some(cred), body.clone(), false)
            .await
        {
            Ok(v) => Ok(v),
            Err(mut e) => {
                if e.code() != "auth_forbidden" || cred.is_empty() {
                    return Err(e);
                }
                let Some(local) = local else {
                    e.recovery = Some("host_id_collision".into());
                    return Err(e);
                };
                let mut b = [0u8; 32];
                let _ = getrandom::getrandom(&mut b);
                let replacement = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
                let mut rb = Map::new();
                rb.insert("entitlement".into(), Value::from(local.code.as_str()));
                if let Err(re) = self
                    .call_authority("recover", host_id, Some(&replacement), rb, false)
                    .await
                {
                    e.recovery = Some(
                        match re.code() {
                            "auth_forbidden" => "host_id_collision",
                            "gemini_subscription_authority_unavailable" => "unavailable",
                            _ => "failed",
                        }
                        .into(),
                    );
                    return Err(e);
                }
                self.ensure_storage()?;
                publish(
                    &self.paths.credential(),
                    &format!("{replacement}\n"),
                    0o600,
                    false,
                )?;
                self.call_authority(action, host_id, Some(&replacement), body, false)
                    .await
            }
        }
    }

    fn has_sync_marker(&self) -> bool {
        self.paths.sync_marker().exists()
    }

    pub fn has_sync_pending(&self) -> bool {
        self.has_sync_marker()
    }

    pub fn has_deferred_releases(&self) -> bool {
        self.paths.deferred().exists()
    }

    fn read_deferred(&self, host_id: &str) -> GResult<Vec<Value>> {
        let Some(raw) = read_optional(&self.paths.deferred(), MAX_DEFERRED_RELEASE_BYTES)? else {
            return Ok(Vec::new());
        };
        let bad = || gfail("gemini_subscription_invalid_reclaim", 409);
        let saved: Value = serde_json::from_str(&raw).map_err(|_| bad())?;
        let Value::Object(m) = &saved else {
            return Err(bad());
        };
        let entries = m.get("entries").and_then(Value::as_array).ok_or_else(bad)?;
        let saved_host = m.get("host_id").and_then(Value::as_str).unwrap_or("");
        if m.get("version").and_then(Value::as_f64) != Some(1.0)
            || m.len() != 3
            || !is_hex64(saved_host)
            || entries.len() > MAX_DEFERRED_RELEASES
        {
            return Err(bad());
        }
        if saved_host != host_id {
            return Err(bad());
        }
        let mut seen = std::collections::HashSet::new();
        for e in entries {
            let Value::Object(em) = e else {
                return Err(bad());
            };
            let sha = em
                .get("permit_sha256")
                .and_then(Value::as_str)
                .unwrap_or("");
            let q = em.get("queued_at").and_then(Value::as_f64);
            let ok = em.len() == 3
                && em
                    .get("vm_id")
                    .and_then(Value::as_str)
                    .is_some_and(valid_vm_id)
                && is_hex64(sha)
                && q.is_some_and(|q| q.fract() == 0.0 && q >= 0.0)
                && !seen.contains(sha);
            if !ok {
                return Err(bad());
            }
            seen.insert(sha.to_owned());
        }
        Ok(entries.clone())
    }

    fn write_deferred(&self, host_id: &str, entries: &[Value]) -> GResult<()> {
        if !entries.is_empty() {
            self.ensure_storage()?;
            let doc = crate::answer::obj([
                ("version", Value::from(1)),
                ("host_id", Value::from(host_id)),
                ("entries", Value::Array(entries.to_vec())),
            ]);
            publish(
                &self.paths.deferred(),
                &format!("{}\n", vm2_catalog::gemini_policy::js::stringify(&doc)),
                0o600,
                false,
            )
        } else {
            if self.paths.deferred().exists() {
                remove(&self.paths.deferred());
            }
            Ok(())
        }
    }

    fn save_deferred(&self, host_id: &str, vm_id: &str, sha: &str) -> GResult<()> {
        if !is_hex64(host_id) || !valid_vm_id(vm_id) || !is_hex64(sha) {
            return Err(gfail("gemini_subscription_invalid_reclaim", 409));
        }
        let mut entries = self.read_deferred(host_id)?;
        let idx = entries
            .iter()
            .position(|e| e["permit_sha256"].as_str() == Some(sha));
        if let Some(i) = idx
            && entries[i]["vm_id"].as_str() != Some(vm_id)
        {
            return Err(gfail("gemini_subscription_invalid_reclaim", 409));
        }
        let queued = idx.map_or(Value::from(self.now_s()), |i| {
            entries[i]["queued_at"].clone()
        });
        let entry = crate::answer::obj([
            ("vm_id", Value::from(vm_id)),
            ("permit_sha256", Value::from(sha)),
            ("queued_at", queued),
        ]);
        match idx {
            Some(i) => entries[i] = entry,
            None => {
                if entries.len() >= MAX_DEFERRED_RELEASES {
                    return Err(gfail("gemini_subscription_reclaim_limit", 409));
                }
                entries.push(entry);
            }
        }
        self.write_deferred(host_id, &entries)
    }

    fn remove_deferred(&self, host_id: &str, vm_id: &str, sha: &str) -> GResult<()> {
        let entries: Vec<Value> = self
            .read_deferred(host_id)?
            .into_iter()
            .filter(|e| {
                e["vm_id"].as_str() != Some(vm_id) || e["permit_sha256"].as_str() != Some(sha)
            })
            .collect();
        self.write_deferred(host_id, &entries)
    }

    fn count_deferred(&self, host_id: Option<&str>) -> usize {
        if !self.has_deferred_releases() {
            return 0;
        }
        let target = host_id.map(str::to_owned).or_else(|| {
            read_optional(&self.paths.host_id(), 128)
                .ok()
                .flatten()
                .map(|s| trim(&s).to_owned())
        });
        match target.filter(|t| is_hex64(t)) {
            Some(t) => self.read_deferred(&t).map(|e| e.len()).unwrap_or(0),
            None => 0,
        }
    }

    /// `withLock(fn)`: one subscription operation at a time (`gemini_subscription_busy`).
    fn lock(&self) -> GResult<BusyGuard<'_>> {
        if self.busy.swap(true, Ordering::AcqRel) {
            return Err(gfail("gemini_subscription_busy", 409));
        }
        Ok(BusyGuard(&self.busy))
    }

    /// `canAutoBindLocal()`.
    fn can_auto_bind_local(&self) -> bool {
        if self.has_sync_marker() {
            return false;
        }
        let Ok(authority) = self.package_authority() else {
            return false;
        };
        let Ok(Some(local)) = self.read_local(&authority) else {
            return false;
        };
        let now = self.now_s();
        let c = &local.claims;
        if now < c.issued_at || now >= c.expires_at {
            return false;
        }
        match c.version {
            2 => {
                let cap = match c.slot_limit {
                    Some(super::tokens::SlotLimit::Count(n)) => n.min(10_000),
                    _ => 10_000,
                };
                (c.roster.len() as i64) < cap
            }
            3 => effective_granted_slots(&c.grants, now).is_some(),
            _ => true,
        }
    }

    /// `needsAutoSeatBind(env, { payloadMode })`.
    pub fn needs_auto_seat_bind(env: &Value, payload_mode: Option<&str>) -> bool {
        if env
            .get("id")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return false;
        }
        if env.get("auth_method").and_then(Value::as_str) == Some("api_key")
            || env.get("auth_state").and_then(Value::as_str) == Some("disabled")
        {
            return false;
        }
        let lic = env.get("crag_license");
        let crag = payload_mode == Some("crag_subscription")
            || env.get("payload_mode").and_then(Value::as_str) == Some("crag_subscription")
            || lic.and_then(|l| l.get("seat_required")) == Some(&Value::Bool(true));
        if !crag || lic.and_then(|l| l.get("valid")) == Some(&Value::Bool(true)) {
            return false;
        }
        if let Some(code) = lic.and_then(|l| l.get("code")).filter(|v| truthy(v)) {
            let c = to_js_string(code);
            if !RECOVERABLE_SEAT_CODES.contains(&c.as_str()) {
                return false;
            }
        }
        true
    }

    /// `formatStatus({ hostId, authority, local, remote, credentialRecovery })`.
    fn format_status(
        &self,
        host_id: Option<&str>,
        authority: Option<&PackageAuthority>,
        local: Option<&Local>,
        remote: Option<&Value>,
        recovery: Option<&str>,
    ) -> Value {
        let now = self.now_s();
        let sync_pending = self.has_sync_marker();
        let reclaim = self.count_deferred(local.map(|l| l.host_id.as_str()).or(host_id));
        let mut m = Map::new();
        let opt = |s: Option<&str>| s.map_or(Value::Null, Value::from);
        let Some(local) = local else {
            m.insert("configured".into(), Value::Bool(authority.is_some()));
            m.insert("active".into(), Value::Bool(false));
            m.insert("product".into(), Value::from(PRODUCT));
            m.insert("host_id".into(), opt(host_id));
            m.insert("sync_pending".into(), Value::Bool(sync_pending));
            m.insert(
                "issuer_public_key_id".into(),
                opt(authority.map(|a| a.issuer_id.as_str())),
            );
            m.insert(
                "payload_key_id".into(),
                opt(authority.map(|a| a.payload_key_id.as_str())),
            );
            for k in ["version", "revision", "issued_at", "expires_at"] {
                m.insert(k.into(), Value::Null);
            }
            for k in ["slot_limit", "used_slots", "available_slots"] {
                m.insert(k.into(), Value::from(0));
            }
            m.insert("reclaim_supported".into(), Value::Bool(false));
            m.insert("reclaim_pending_count".into(), Value::from(reclaim));
            if let Some(r) = recovery {
                m.insert("credential_recovery".into(), Value::from(r));
            }
            return Value::Object(m);
        };
        let c = &local.claims;
        let active = !sync_pending && now >= c.issued_at && now < c.expires_at;
        let mut slot_limit = c.slot_limit.map_or(Value::Null, |l| l.to_json());
        let mut used = remote
            .and_then(|r| r.get("used_slots"))
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null);
        let mut available = remote
            .and_then(|r| r.get("available_slots"))
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null);
        if c.version == 2 {
            used = Value::from(c.roster.len());
            let cap = match c.slot_limit {
                Some(super::tokens::SlotLimit::Count(n)) => n.min(10_000),
                _ => 10_000,
            };
            available = Value::from(if active {
                (cap - c.roster.len() as i64).max(0)
            } else {
                0
            });
        } else if c.version == 3 {
            slot_limit =
                effective_granted_slots(&c.grants, now).map_or(Value::from(0), |l| l.to_json());
        }
        let a = authority.expect("authority with a local entitlement");
        m.insert("configured".into(), Value::Bool(true));
        m.insert("active".into(), Value::Bool(active));
        m.insert("product".into(), Value::from(PRODUCT));
        m.insert("host_id".into(), Value::from(local.host_id.as_str()));
        m.insert("sync_pending".into(), Value::Bool(sync_pending));
        m.insert(
            "issuer_public_key_id".into(),
            Value::from(a.issuer_id.as_str()),
        );
        m.insert(
            "payload_key_id".into(),
            Value::from(a.payload_key_id.as_str()),
        );
        m.insert("version".into(), Value::from(c.version));
        m.insert("revision".into(), Value::from(c.revision));
        m.insert("issued_at".into(), Value::from(c.issued_at));
        m.insert("expires_at".into(), Value::from(c.expires_at));
        m.insert("slot_limit".into(), slot_limit);
        m.insert("used_slots".into(), used);
        m.insert("available_slots".into(), available);
        m.insert("reclaim_supported".into(), Value::Bool(c.version == 2));
        m.insert("reclaim_pending_count".into(), Value::from(reclaim));
        if let Some(q @ Value::Array(_)) = remote.and_then(|r| r.get("quota_grants")) {
            m.insert("quota_grants".into(), q.clone());
        }
        if let Some(r) = recovery {
            m.insert("credential_recovery".into(), Value::from(r));
        }
        Value::Object(m)
    }

    fn adopt(&self, host_id: &str, code: &str, authority: &PackageAuthority) -> GResult<Local> {
        let t = trim(code).to_owned();
        let claims =
            verify_host_entitlement(&t, host_id, &authority.public_key, true, self.now_s())?;
        Ok(Local {
            host_id: host_id.to_owned(),
            code: t,
            claims,
        })
    }

    /// `syncFromAuthorityLocked(authority)`.
    async fn sync_locked(&self, authority: &PackageAuthority) -> GResult<Synced> {
        let host_id = self.resolve_host_id(false)?;
        let mut local = self.read_local(authority).ok().flatten();
        let pending = self.has_sync_marker();
        let mut cred = self.stored_credential();
        let recovery_of =
            |e: &PanelError| (e.code() == "auth_forbidden").then(|| "host_id_collision".to_owned());
        if local.is_none() && !pending {
            match self
                .call_authority("status", &host_id, cred.as_deref(), Map::new(), false)
                .await
            {
                Ok(data) => {
                    if let Some(ent) = data
                        .get("entitlement")
                        .and_then(Value::as_str)
                        .filter(|s| !trim(s).is_empty())
                    {
                        let l = self.adopt(&host_id, ent, authority)?;
                        self.ensure_storage()?;
                        self.resolve_host_id(true)?;
                        publish(
                            &self.paths.entitlement(),
                            &format!("{}\n", l.code),
                            0o644,
                            false,
                        )?;
                        if cred.is_none() {
                            let c = self.resolve_credential(&host_id, true)?;
                            let mut b = Map::new();
                            b.insert("entitlement".into(), Value::from(l.code.as_str()));
                            let _ = self
                                .call_authority("recover", &host_id, Some(&c), b, false)
                                .await;
                        }
                        return Ok(Synced {
                            host_id,
                            local: Some(l),
                            remote: Some(data),
                            cleared_orphan: false,
                            credential_recovery: None,
                        });
                    }
                    return Ok(Synced {
                        host_id,
                        local: None,
                        remote: None,
                        cleared_orphan: false,
                        credential_recovery: None,
                    });
                }
                Err(e)
                    if matches!(
                        e.code(),
                        "not_found" | "auth_forbidden" | "host_subscription_inactive"
                    ) =>
                {
                    return Ok(Synced {
                        host_id,
                        local: None,
                        remote: None,
                        cleared_orphan: false,
                        credential_recovery: recovery_of(&e),
                    });
                }
                Err(e) => return Err(e),
            }
        }
        if cred.is_none() {
            if pending && local.is_none() {
                remove(&self.paths.sync_marker());
                self.auto_bind_backoff.lock().clear();
                return Ok(Synced {
                    host_id,
                    local: None,
                    remote: None,
                    cleared_orphan: true,
                    credential_recovery: None,
                });
            }
            if let Some(l) = &local {
                let c = self.resolve_credential(&host_id, true)?;
                let mut b = Map::new();
                b.insert("entitlement".into(), Value::from(l.code.as_str()));
                if let Err(e) = self
                    .call_authority("recover", &host_id, Some(&c), b, false)
                    .await
                {
                    let recovery = recovery_of(&e);
                    if let Some(r) = recovery.as_deref() {
                        self.record_credential_recovery(&host_id, Some(r));
                    }
                    return Ok(Synced {
                        host_id,
                        local,
                        remote: None,
                        cleared_orphan: false,
                        credential_recovery: recovery,
                    });
                }
                cred = Some(c);
            } else {
                return Ok(Synced {
                    host_id,
                    local,
                    remote: None,
                    cleared_orphan: false,
                    credential_recovery: None,
                });
            }
        }
        let cred = cred.unwrap_or_default();
        match self
            .call_authority_recovering("status", &host_id, &cred, Map::new(), local.as_ref())
            .await
        {
            Ok(data) => {
                if let Some(ent) = data
                    .get("entitlement")
                    .and_then(Value::as_str)
                    .filter(|s| !trim(s).is_empty())
                {
                    let next = self.adopt(&host_id, ent, authority)?;
                    if let Some(l) = &local
                        && next.claims.revision < l.claims.revision
                    {
                        return Err(gfail("gemini_subscription_invalid_entitlement", 502));
                    }
                    let changed = local.as_ref().is_none_or(|l| {
                        next.claims.revision > l.claims.revision || next.code != l.code
                    });
                    if changed {
                        publish(
                            &self.paths.entitlement(),
                            &format!("{}\n", next.code),
                            0o644,
                            false,
                        )?;
                        local = Some(next);
                    }
                }
                if pending {
                    remove(&self.paths.sync_marker());
                    self.auto_bind_backoff.lock().clear();
                }
                Ok(Synced {
                    host_id,
                    local,
                    remote: Some(data),
                    cleared_orphan: false,
                    credential_recovery: None,
                })
            }
            Err(e) => {
                if pending
                    && local.is_none()
                    && matches!(
                        e.code(),
                        "not_found" | "host_subscription_inactive" | "auth_forbidden"
                    )
                {
                    remove(&self.paths.sync_marker());
                    self.auto_bind_backoff.lock().clear();
                    return Ok(Synced {
                        host_id,
                        local: None,
                        remote: None,
                        cleared_orphan: true,
                        credential_recovery: recovery_of(&e),
                    });
                }
                if e.code() == "auth_forbidden"
                    && let Some(r) = e.recovery.clone()
                    && local.is_some()
                {
                    return Ok(Synced {
                        host_id,
                        local,
                        remote: None,
                        cleared_orphan: false,
                        credential_recovery: Some(r),
                    });
                }
                Err(e)
            }
        }
    }

    /// `flushDeferredReleasesLocked(authority, {...})` best-effort -> (host, local, remote,
    /// recovery, released, remaining).
    async fn flush_deferred_locked(
        &self,
        authority: &PackageAuthority,
        host_id: String,
        local: Option<Local>,
        remote: Option<Value>,
        authority_synced: bool,
    ) -> (String, Option<Local>, Option<Value>, Option<String>, usize) {
        let mut host = host_id;
        let mut local = local;
        let mut remote = remote;
        let mut recovery: Option<String> = None;
        let mut synced = authority_synced;
        if !self.has_deferred_releases() {
            return (host, local, remote, recovery, 0);
        }
        let entries = match self.read_deferred(&host) {
            Ok(e) => e,
            Err(_) => {
                *self.deferred_flush_backoff_until.lock() = self.now_ms() + AUTO_BIND_BACKOFF_MS;
                return (host, local, remote, recovery, 0);
            }
        };
        if entries.is_empty() {
            let _ = self.write_deferred(&host, &[]);
            return (host, local, remote, recovery, 0);
        }
        let mut released = 0;
        let res: GResult<()> = async {
            macro_rules! sync_once {
                () => {
                    if !synced {
                        let s = self.sync_locked(authority).await?;
                        host = s.host_id;
                        local = s.local;
                        remote = s.remote;
                        recovery = s.credential_recovery;
                        synced = true;
                    }
                };
            }
            if local.as_ref().is_none_or(|l| l.claims.version != 2) {
                sync_once!();
                if recovery.is_some() {
                    return Ok(());
                }
                if local.as_ref().is_none_or(|l| l.claims.version != 2) {
                    self.write_deferred(&host, &[])?;
                    *self.deferred_flush_backoff_until.lock() = 0;
                    return Ok(());
                }
            }
            for entry in &entries {
                let vm = entry["vm_id"].as_str().unwrap_or("").to_owned();
                let sha = entry["permit_sha256"].as_str().unwrap_or("").to_owned();
                let in_roster = |l: &Option<Local>| {
                    l.as_ref()
                        .is_some_and(|l| l.claims.roster.iter().any(|(_, h)| *h == sha))
                };
                if !in_roster(&local) {
                    if !synced {
                        sync_once!();
                        if recovery.is_some() {
                            break;
                        }
                        if local.as_ref().is_none_or(|l| l.claims.version != 2) {
                            self.write_deferred(&host, &[])?;
                            break;
                        }
                    }
                    if !in_roster(&local) {
                        self.remove_deferred(&host, &vm, &sha)?;
                        continue;
                    }
                }
                let cred = match self.stored_credential() {
                    Some(c) => c,
                    None => {
                        let Some(l) = &local else {
                            return Err(gfail("gemini_subscription_not_active", 409));
                        };
                        let c = self.resolve_credential(&host, true)?;
                        let mut b = Map::new();
                        b.insert("entitlement".into(), Value::from(l.code.as_str()));
                        self.call_authority("recover", &host, Some(&c), b, false)
                            .await?;
                        c
                    }
                };
                let mut body = Map::new();
                body.insert("vm_id".into(), Value::from(vm.as_str()));
                body.insert("permit_sha256".into(), Value::from(sha.as_str()));
                let data = match self
                    .call_authority_recovering("release", &host, &cred, body, local.as_ref())
                    .await
                {
                    Ok(d) => d,
                    Err(e) if e.code() == "not_found" && !synced => {
                        sync_once!();
                        if recovery.is_none()
                            && (local.as_ref().is_none_or(|l| l.claims.version != 2)
                                || !in_roster(&local))
                        {
                            self.remove_deferred(&host, &vm, &sha)?;
                            continue;
                        }
                        return Err(e);
                    }
                    Err(e) => return Err(e),
                };
                let ent = data
                    .get("entitlement")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let next =
                    verify_host_entitlement(ent, &host, &authority.public_key, true, self.now_s())?;
                let prev_rev = local.as_ref().map_or(0, |l| l.claims.revision);
                if next.version != 2
                    || next.revision < prev_rev
                    || next.roster.iter().any(|(_, h)| *h == sha)
                {
                    return Err(gfail("gemini_subscription_invalid_entitlement", 502));
                }
                let t = trim(ent).to_owned();
                publish(&self.paths.entitlement(), &format!("{t}\n"), 0o644, false)?;
                local = Some(Local {
                    host_id: host.clone(),
                    code: t,
                    claims: next,
                });
                remote = Some(data);
                self.remove_deferred(&host, &vm, &sha)?;
                released += 1;
                self.auto_bind_backoff.lock().clear();
            }
            Ok(())
        }
        .await;
        match res {
            Ok(()) => {
                if self.count_deferred(Some(&host)) == 0 {
                    *self.deferred_flush_backoff_until.lock() = 0;
                }
            }
            Err(_) => {
                *self.deferred_flush_backoff_until.lock() = self.now_ms() + AUTO_BIND_BACKOFF_MS;
            }
        }
        (host, local, remote, recovery, released)
    }

    /// `recover()`.
    pub async fn recover(&self) -> GResult<Value> {
        let idle = || {
            crate::answer::obj([
                ("recovered", Value::Bool(false)),
                ("pending", Value::Bool(false)),
            ])
        };
        if !self.has_sync_marker() && !self.has_deferred_releases() {
            return Ok(idle());
        }
        let _g = self.lock()?;
        if !self.has_sync_marker() && !self.has_deferred_releases() {
            return Ok(idle());
        }
        let Ok(authority) = self.ensure_package_authority().await else {
            return Ok(crate::answer::obj([
                ("recovered", Value::Bool(false)),
                ("pending", Value::Bool(true)),
            ]));
        };
        let synced = self.sync_locked(&authority).await?;
        let (host, local, remote, rec, released) = self
            .flush_deferred_locked(
                &authority,
                synced.host_id.clone(),
                synced.local.clone(),
                synced.remote.clone(),
                true,
            )
            .await;
        let recovery = rec.or(synced.credential_recovery.clone());
        self.record_credential_recovery(&host, recovery.as_deref());
        let status = self.format_status(
            Some(&host),
            Some(&authority),
            local.as_ref(),
            remote.as_ref(),
            recovery.as_deref(),
        );
        let still = self.has_sync_marker() || self.has_deferred_releases();
        let mut m = Map::new();
        m.insert("recovered".into(), Value::Bool(!still));
        if still {
            m.insert("pending".into(), Value::Bool(true));
        }
        if synced.cleared_orphan {
            m.insert("cleared_orphan".into(), Value::Bool(true));
        } else if released > 0 {
            m.insert("released_count".into(), Value::from(released));
        }
        m.insert("status".into(), status);
        Ok(Value::Object(m))
    }

    /// `refreshExpiredEntitlement()`.
    pub async fn refresh_expired_entitlement(&self) -> GResult<Value> {
        let no = || crate::answer::obj([("refreshed", Value::Bool(false))]);
        if self.busy.load(Ordering::Acquire)
            || self.has_sync_marker()
            || !self.paths.entitlement().exists()
        {
            return Ok(no());
        }
        let Ok(authority) = self.package_authority() else {
            return Ok(no());
        };
        let Ok(Some(local)) = self.read_local(&authority) else {
            return Ok(no());
        };
        let now = self.now_ms();
        if local.claims.expires_at * 1000 > now {
            return Ok(no());
        }
        {
            let mut last = self.last_expiry_refresh.lock();
            if let Some((code, retry)) = last.as_ref()
                && *code == local.code
                && now < *retry
            {
                return Ok(no());
            }
            *last = Some((local.code.clone(), now + AUTO_BIND_BACKOFF_MS));
        }
        let _g = self.lock()?;
        if self.has_sync_marker() {
            return Ok(no());
        }
        let synced = self.sync_locked(&authority).await?;
        self.record_credential_recovery(&synced.host_id, synced.credential_recovery.as_deref());
        let status = self.format_status(
            Some(&synced.host_id),
            Some(&authority),
            synced.local.as_ref(),
            synced.remote.as_ref(),
            synced.credential_recovery.as_deref(),
        );
        let active = status.get("active") == Some(&Value::Bool(true));
        if active {
            *self.last_expiry_refresh.lock() = None;
            self.auto_bind_backoff.lock().clear();
        }
        Ok(crate::answer::obj([
            ("refreshed", Value::Bool(active)),
            ("status", status),
        ]))
    }

    /// `status({ sync })`.
    pub async fn status(&self, sync: bool) -> GResult<Value> {
        let authority = if sync {
            self.ensure_package_authority().await
        } else {
            self.package_authority()
        };
        let Ok(authority) = authority else {
            let host = read_optional(&self.paths.host_id(), 128)
                .ok()
                .flatten()
                .map(|s| trim(&s).to_owned())
                .filter(|s| !s.is_empty());
            return Ok(self.format_status(host.as_deref(), None, None, None, None));
        };
        if sync {
            let _g = self.lock()?;
            let synced = self.sync_locked(&authority).await?;
            let (host, local, remote, rec, _) = self
                .flush_deferred_locked(
                    &authority,
                    synced.host_id.clone(),
                    synced.local.clone(),
                    synced.remote.clone(),
                    true,
                )
                .await;
            let recovery = rec.or(synced.credential_recovery.clone());
            self.record_credential_recovery(&host, recovery.as_deref());
            return Ok(self.format_status(
                Some(&host),
                Some(&authority),
                local.as_ref(),
                remote.as_ref(),
                recovery.as_deref(),
            ));
        }
        let host = self.resolve_host_id(false)?;
        let local = self.read_local(&authority)?;
        let mut recovery = self.remembered_credential_recovery(&host);
        if local.is_none() && !self.has_sync_marker() && !self.busy.load(Ordering::Acquire) {
            if let Some(cred) = self.stored_credential() {
                match self
                    .call_authority("status", &host, Some(&cred), Map::new(), false)
                    .await
                {
                    Ok(_) => {
                        self.record_credential_recovery(&host, None);
                        recovery = None;
                    }
                    Err(e) if e.code() == "auth_forbidden" => {
                        self.record_credential_recovery(&host, Some("host_id_collision"));
                        recovery = Some("host_id_collision".to_owned());
                    }
                    Err(_) => {}
                }
            }
        }
        Ok(self.format_status(
            Some(&host),
            Some(&authority),
            local.as_ref(),
            None,
            recovery.as_deref(),
        ))
    }

    /// Fetch the host's rights from the Authority and store them. `Ok` only when the Authority
    /// answered and this host holds its active rights: `status(true)` also answers when it did
    /// not, from what is stored here.
    pub async fn sync_credit(&self) -> GResult<()> {
        let authority = self.ensure_package_authority().await?;
        let _g = self.lock()?;
        let synced = self.sync_locked(&authority).await?;
        if let Some(recovery) = synced.credential_recovery {
            let mut e = gfail("auth_forbidden", 403);
            e.recovery = Some(recovery);
            return Err(e);
        }
        if synced.remote.is_none() {
            return Err(gfail(
                if synced.local.is_some() {
                    "gemini_subscription_authority_unavailable"
                } else {
                    "gemini_subscription_not_active"
                },
                503,
            ));
        }
        if self.has_sync_marker() {
            return Err(gfail("gemini_subscription_sync_pending", 409));
        }
        let now = self.now_s();
        if !synced
            .local
            .is_some_and(|l| (l.claims.issued_at..l.claims.expires_at).contains(&now))
        {
            return Err(gfail("gemini_subscription_not_active", 409));
        }
        self.auto_bind_backoff.lock().clear();
        Ok(())
    }

    /// `redeem(redemptionCode)`.
    pub async fn redeem(&self, code: Option<&Value>) -> GResult<Value> {
        let code = code
            .and_then(Value::as_str)
            .map(trim)
            .unwrap_or("")
            .to_owned();
        if !valid_voucher(&code) {
            return Err(gfail("gemini_subscription_invalid_voucher", 400));
        }
        let _g = self.lock()?;
        let authority = self.ensure_package_authority().await?;
        let mut host = self.resolve_host_id(true)?;
        let mut cred = self.resolve_credential(&host, true)?;
        let mut previous = self.read_local(&authority)?;
        publish(&self.paths.sync_marker(), "pending\n", 0o644, false)?;
        let body = |a: &PackageAuthority| {
            let mut m = Map::new();
            m.insert("redemption_code".into(), Value::from(code.as_str()));
            m.insert(
                "issuer_public_key_id".into(),
                Value::from(a.issuer_id.as_str()),
            );
            m.insert(
                "payload_key_id".into(),
                Value::from(a.payload_key_id.as_str()),
            );
            m
        };
        let res: GResult<Value> = async {
            let mut identity_rebuilt = false;
            let data = match self
                .call_authority_recovering(
                    "redeem",
                    &host,
                    &cred,
                    body(&authority),
                    previous.as_ref(),
                )
                .await
            {
                Ok(d) => d,
                Err(e) if self.can_auto_rebuild_for_auth_rejection(previous.as_ref(), &e) => {
                    host = self.rebuild_local_identity()?;
                    previous = None;
                    identity_rebuilt = true;
                    cred = self.resolve_credential(&host, true)?;
                    publish(&self.paths.sync_marker(), "pending\n", 0o644, false)?;
                    self.call_authority("redeem", &host, Some(&cred), body(&authority), false)
                        .await
                        .inspect_err(|retry_err| {
                            if retry_err.code() == "auth_forbidden" {
                                self.record_credential_recovery(&host, Some("host_id_collision"));
                            }
                        })?
                }
                Err(e) => {
                    if e.code() == "auth_forbidden" {
                        self.record_credential_recovery(
                            &host,
                            e.recovery.as_deref().or(Some("host_id_collision")),
                        );
                    }
                    return Err(e);
                }
            };
            let ent = data
                .get("entitlement")
                .and_then(Value::as_str)
                .unwrap_or("");
            let claims =
                verify_host_entitlement(ent, &host, &authority.public_key, true, self.now_s())?;
            if previous
                .as_ref()
                .is_some_and(|p| claims.revision < p.claims.revision)
            {
                return Err(gfail("gemini_subscription_invalid_entitlement", 502));
            }
            publish(&self.paths.entitlement(), &format!("{ent}\n"), 0o644, false)?;
            remove(&self.paths.sync_marker());
            self.record_credential_recovery(&host, None);
            self.auto_bind_backoff.lock().clear();
            let l = Local {
                host_id: host.clone(),
                code: ent.to_owned(),
                claims,
            };
            let mut status =
                self.format_status(Some(&host), Some(&authority), Some(&l), Some(&data), None);
            if identity_rebuilt && let Some(o) = status.as_object_mut() {
                o.insert("identity_rebuilt".into(), Value::Bool(true));
            }
            Ok(status)
        }
        .await;
        if let Err(e) = &res
            && e.code() != "gemini_subscription_authority_unavailable"
        {
            remove(&self.paths.sync_marker());
        }
        res
    }

    /// `bindEnvironment(envId)` (under the lock).
    async fn bind_locked(&self, env_id: &str) -> GResult<Value> {
        let env = self
            .host
            .call("get", crate::answer::obj([("id", Value::from(env_id))]))
            .await?;
        if env.get("auth_method").and_then(Value::as_str) == Some("api_key") {
            return Err(gfail("gemini_subscription_oauth_only", 409));
        }
        let authority = self.ensure_package_authority().await?;
        let host = self.resolve_host_id(false)?;
        let Some(mut local) = self.read_local(&authority)? else {
            return Err(gfail("gemini_subscription_not_active", 409));
        };
        let cred = self.resolve_credential(&host, false)?;
        if self.has_deferred_releases() {
            let (_, l, _, _, _) = self
                .flush_deferred_locked(&authority, host.clone(), Some(local.clone()), None, false)
                .await;
            if let Some(l) = l {
                local = l;
            }
        }
        let info = self
            .host
            .call(
                "license-machine-code",
                crate::answer::obj([("id", Value::from(env_id))]),
            )
            .await?;
        let machine = info
            .get("machine_code")
            .and_then(Value::as_str)
            .map(trim)
            .unwrap_or("")
            .to_owned();
        if parse_machine_code(&machine)? != env_id {
            return Err(gfail("license_binding_mismatch", 409));
        }
        publish(&self.paths.sync_marker(), "pending\n", 0o644, false)?;
        let res: GResult<Value> = async {
            let wrap = self.trust.supports_wrap_v2().await;
            let mut request = Map::new();
            request.insert("machine_code".into(), Value::from(machine.as_str()));
            request.insert(
                "issuer_public_key_id".into(),
                Value::from(authority.issuer_id.as_str()),
            );
            request.insert(
                "payload_key_id".into(),
                Value::from(authority.payload_key_id.as_str()),
            );
            let bound = match self
                .call_authority("bind", &host, Some(&cred), request.clone(), wrap)
                .await
            {
                Ok(b) => b,
                Err(e) if matches!(e.code(), "payload_key_conflict" | "host_binding_conflict") => {
                    let mut r = request.clone();
                    r.insert("reissue".into(), Value::Bool(true));
                    self.call_authority("bind", &host, Some(&cred), r, wrap)
                        .await?
                }
                Err(e) => return Err(e),
            };
            let ent = bound
                .get("entitlement")
                .and_then(Value::as_str)
                .unwrap_or("");
            let next =
                verify_host_entitlement(ent, &host, &authority.public_key, false, self.now_s())?;
            if next.revision < local.claims.revision {
                return Err(gfail("gemini_subscription_invalid_entitlement", 502));
            }
            let permit = bound
                .get("slot_permit")
                .and_then(Value::as_str)
                .unwrap_or("");
            let (seat, _) = verify_slot_permit(
                permit,
                &next,
                &authority.public_key,
                &host,
                env_id,
                &authority.payload_key_id,
                self.now_s(),
            )?;
            if bound.get("seat").and_then(Value::as_i64) != Some(seat) {
                return Err(gfail("gemini_subscription_invalid_entitlement", 502));
            }
            publish(&self.paths.entitlement(), &format!("{ent}\n"), 0o644, false)?;
            remove(&self.paths.sync_marker());
            let activated = self
                .host
                .call(
                    "license-activate",
                    crate::answer::obj([
                        ("id", Value::from(env_id)),
                        ("code", Value::from(permit)),
                    ]),
                )
                .await?;
            self.auto_bind_backoff.lock().remove(env_id);
            let l = Local {
                host_id: host.clone(),
                code: ent.to_owned(),
                claims: next,
            };
            Ok(crate::answer::obj([
                ("vm_id", Value::from(env_id)),
                ("seat", bound["seat"].clone()),
                ("license", activated),
                (
                    "subscription",
                    self.format_status(Some(&host), Some(&authority), Some(&l), None, None),
                ),
            ]))
        }
        .await;
        if let Err(e) = &res
            && e.code() != "gemini_subscription_authority_unavailable"
        {
            remove(&self.paths.sync_marker());
        }
        res
    }

    /// `bindEnvironment(envId)`.
    pub async fn bind_environment(&self, env_id: &str) -> GResult<Value> {
        let _g = self.lock()?;
        self.bind_locked(env_id).await
    }

    /// `ensureEnvironmentSeat(envId, { env, payloadMode })` -> `bound`.
    pub async fn ensure_environment_seat(
        &self,
        env_id: &str,
        env: Option<&Value>,
        payload_mode: Option<&str>,
    ) -> Value {
        let out = |attempted: bool, bound: bool, k: &str, v: Value| {
            let mut m = Map::new();
            m.insert("attempted".into(), Value::Bool(attempted));
            m.insert("bound".into(), Value::Bool(bound));
            m.insert(k.into(), v);
            Value::Object(m)
        };
        if self.busy.load(Ordering::Acquire) {
            return out(false, false, "reason", Value::from("busy"));
        }
        if let Some(until) = self.auto_bind_backoff.lock().get(env_id).copied()
            && self.now_ms() < until
        {
            return out(false, false, "reason", Value::from("backoff"));
        }
        if self.has_deferred_releases()
            && self.now_ms() >= *self.deferred_flush_backoff_until.lock()
        {
            let _ = self.flush_deferred(true).await;
        }
        if !self.can_auto_bind_local() {
            return out(false, false, "reason", Value::from("inactive_or_full"));
        }
        let target = match env.filter(|e| !e.is_null()) {
            Some(e) => Some(e.clone()),
            None => self
                .host
                .call("get", crate::answer::obj([("id", Value::from(env_id))]))
                .await
                .ok(),
        };
        if !target
            .as_ref()
            .is_some_and(|t| Self::needs_auto_seat_bind(t, payload_mode))
        {
            return out(false, false, "reason", Value::from("not_needed"));
        }
        match self.bind_environment(env_id).await {
            Ok(result) => {
                let mut m = Map::new();
                m.insert("attempted".into(), Value::Bool(true));
                m.insert("bound".into(), Value::Bool(true));
                m.insert("seat".into(), result["seat"].clone());
                m.insert("result".into(), result);
                Value::Object(m)
            }
            Err(e) => {
                self.auto_bind_backoff
                    .lock()
                    .insert(env_id.to_owned(), self.now_ms() + AUTO_BIND_BACKOFF_MS);
                let code = if e.code().is_empty() {
                    "bind_failed".to_owned()
                } else {
                    e.code().to_owned()
                };
                out(true, false, "error_code", Value::from(code))
            }
        }
    }

    /// `flushDeferredReleases({ bestEffort })`.
    async fn flush_deferred(&self, _best_effort: bool) -> GResult<()> {
        if !self.has_deferred_releases() {
            return Ok(());
        }
        let _g = self.lock()?;
        if !self.has_deferred_releases() {
            return Ok(());
        }
        let authority = match self.ensure_package_authority().await {
            Ok(a) => a,
            Err(e) => {
                *self.deferred_flush_backoff_until.lock() = self.now_ms() + AUTO_BIND_BACKOFF_MS;
                return Err(e);
            }
        };
        let host = self.resolve_host_id(false)?;
        let local = self.read_local(&authority).ok().flatten();
        self.flush_deferred_locked(&authority, host, local, None, false)
            .await;
        Ok(())
    }

    /// `releaseEnvironment(envId, { ignoreMissing, deferOnFailure })`.
    pub async fn release_environment(
        &self,
        env_id: &str,
        ignore_missing: bool,
        defer_on_failure: bool,
    ) -> GResult<Value> {
        let _g = self.lock()?;
        let obj = |pairs: Vec<(&str, Value)>| {
            let mut m = Map::new();
            for (k, v) in pairs {
                m.insert(k.into(), v);
            }
            Value::Object(m)
        };
        let id_payload = || crate::answer::obj([("id", Value::from(env_id))]);
        let env = self.host.call("get", id_payload()).await?;
        if env.get("auth_method").and_then(Value::as_str) == Some("api_key") {
            if ignore_missing {
                return Ok(obj(vec![
                    ("released", Value::Bool(false)),
                    ("seat_required", Value::Bool(false)),
                ]));
            }
            return Err(gfail("gemini_subscription_oauth_only", 409));
        }
        let candidate = self
            .host
            .call("license-release-candidate", id_payload())
            .await?;
        let Some(sha) = candidate
            .get("permit_sha256")
            .and_then(Value::as_str)
            .filter(|s| is_hex64(s))
            .map(str::to_owned)
        else {
            if ignore_missing {
                return Ok(obj(vec![
                    ("released", Value::Bool(false)),
                    ("seat_required", Value::Bool(true)),
                ]));
            }
            return Err(gfail("license_required", 409));
        };
        let persist_deferred = || -> GResult<Value> {
            let h = self.resolve_host_id(true)?;
            self.save_deferred(&h, env_id, &sha)?;
            *self.deferred_flush_backoff_until.lock() = 0;
            Ok(obj(vec![
                ("released", Value::Bool(false)),
                ("reclaim_pending", Value::Bool(true)),
                ("deferred", Value::Bool(true)),
            ]))
        };
        let authority = match self.package_authority() {
            Ok(a) => a,
            Err(e) if defer_on_failure && e.code() == "gemini_subscription_package_unready" => {
                return persist_deferred();
            }
            Err(e) => return Err(e),
        };
        let host = self.resolve_host_id(false)?;
        let Some(local) = self.read_local(&authority)? else {
            if ignore_missing {
                self.host.call("license-clear", id_payload()).await?;
                return Ok(obj(vec![
                    ("released", Value::Bool(false)),
                    ("cleared_local", Value::Bool(true)),
                ]));
            }
            return Err(gfail("gemini_subscription_not_active", 409));
        };
        if local.claims.version != 2 {
            if ignore_missing {
                self.host.call("license-clear", id_payload()).await?;
                return Ok(obj(vec![
                    ("released", Value::Bool(false)),
                    ("reclaim_supported", Value::Bool(false)),
                    ("cleared_local", Value::Bool(true)),
                ]));
            }
            return Err(gfail("gemini_subscription_reclaim_unsupported", 409));
        }
        let cred = match self.resolve_credential(&host, false) {
            Ok(c) => c,
            Err(_) if defer_on_failure => return persist_deferred(),
            Err(e) => return Err(e),
        };
        let had_marker = self.has_sync_marker();
        publish(&self.paths.sync_marker(), "pending\n", 0o644, false)?;
        let res: GResult<(Value, HostClaims, String)> = async {
            let mut body = Map::new();
            body.insert("vm_id".into(), Value::from(env_id));
            body.insert("permit_sha256".into(), Value::from(sha.as_str()));
            let data = self
                .call_authority_recovering("release", &host, &cred, body, Some(&local))
                .await?;
            let ent = data
                .get("entitlement")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let next =
                verify_host_entitlement(&ent, &host, &authority.public_key, true, self.now_s())?;
            if next.version != 2
                || next.revision < local.claims.revision
                || next.roster.iter().any(|(_, h)| *h == sha)
            {
                return Err(gfail("gemini_subscription_invalid_entitlement", 502));
            }
            let t = trim(&ent).to_owned();
            publish(&self.paths.entitlement(), &format!("{t}\n"), 0o644, false)?;
            if !had_marker {
                remove(&self.paths.sync_marker());
            }
            if self.has_deferred_releases() {
                let _ = self.remove_deferred(&host, env_id, &sha);
            }
            Ok((data, next, t))
        }
        .await;
        let (data, next, code) = match res {
            Ok(r) => r,
            Err(e) => {
                if defer_on_failure {
                    let deferred = persist_deferred();
                    if !had_marker {
                        remove(&self.paths.sync_marker());
                    }
                    return deferred;
                }
                if e.code() != "gemini_subscription_authority_unavailable" {
                    remove(&self.paths.sync_marker());
                }
                return Err(e);
            }
        };
        self.host.call("license-clear", id_payload()).await?;
        self.auto_bind_backoff.lock().clear();
        let l = Local {
            host_id: host.clone(),
            code,
            claims: next,
        };
        Ok(obj(vec![
            ("released", Value::Bool(true)),
            ("vm_id", Value::from(env_id)),
            (
                "subscription",
                self.format_status(Some(&host), Some(&authority), Some(&l), Some(&data), None),
            ),
        ]))
    }

    /// The background half of [`Self::reconcile_environment_seats`]: seats for the bound Google
    /// OAuth environments that lack one, without anyone opening the environment list.
    pub async fn reconcile_seats(&self) -> GResult<Vec<String>> {
        if !self.can_auto_bind_local() {
            return Ok(Vec::new());
        }
        let view = self.host.call("list", Value::Object(Map::new())).await?;
        if view.get("payload_mode").and_then(Value::as_str) != Some("crag_subscription") {
            return Ok(Vec::new());
        }
        let envs: Vec<Value> = view
            .get("environments")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|e| e.get("auth_state").and_then(Value::as_str) == Some("authorized"))
            .cloned()
            .collect();
        Ok(self
            .reconcile_environment_seats(&envs, Some("crag_subscription"))
            .await)
    }

    /// `reconcileEnvironmentSeats(environments, { payloadMode })` -> bound ids. The environment
    /// connected first is served first: the seats may not be enough for all.
    pub async fn reconcile_environment_seats(
        &self,
        envs: &[Value],
        payload_mode: Option<&str>,
    ) -> Vec<String> {
        if self.busy.load(Ordering::Acquire) {
            return Vec::new();
        }
        if self.has_deferred_releases()
            && self.now_ms() >= *self.deferred_flush_backoff_until.lock()
        {
            let _ = self.flush_deferred(true).await;
        }
        if envs.is_empty() || !self.can_auto_bind_local() {
            return Vec::new();
        }
        let mut waiting: Vec<&Value> = envs
            .iter()
            .filter(|env| Self::needs_auto_seat_bind(env, payload_mode))
            .collect();
        waiting.sort_by_key(|env| {
            let at = |k: &str| env.get(k).and_then(Value::as_str).unwrap_or("");
            // ISO timestamps of one writer sort as text; an unknown one goes last.
            (at("created_at").is_empty(), at("created_at"), at("id"))
        });
        let mut bound = Vec::new();
        for env in waiting {
            let id = env["id"].as_str().unwrap_or("").to_owned();
            let outcome = self
                .ensure_environment_seat(&id, Some(env), payload_mode)
                .await;
            if outcome.get("bound") == Some(&Value::Bool(true)) {
                bound.push(id);
                continue;
            }
            let reason = outcome.get("reason").and_then(Value::as_str);
            let code = outcome.get("error_code").and_then(Value::as_str);
            if matches!(reason, Some("inactive_or_full" | "busy"))
                || matches!(
                    code,
                    Some(
                        "slot_limit_reached"
                            | "host_subscription_inactive"
                            | "gemini_subscription_authority_unavailable"
                    )
                )
            {
                break;
            }
        }
        bound
    }

    /// `environmentStatus(envId)`.
    pub async fn environment_status(&self, env_id: &str) -> GResult<Value> {
        let id_payload = || crate::answer::obj([("id", Value::from(env_id))]);
        let env = self.host.call("get", id_payload()).await?;
        if env.get("auth_method").and_then(Value::as_str) == Some("api_key") {
            return Ok(crate::answer::obj([
                ("vm_id", Value::from(env_id)),
                ("auth_method", Value::from("api_key")),
                ("seat_required", Value::Bool(false)),
                (
                    "license",
                    crate::answer::obj([
                        ("product", Value::from(PRODUCT)),
                        ("status", Value::from("not_required")),
                        ("valid", Value::Bool(true)),
                        ("vm_id", Value::from(env_id)),
                    ]),
                ),
            ]));
        }
        let status = self.host.call("license-status", id_payload()).await?;
        let mut m = Map::new();
        m.insert("vm_id".into(), Value::from(env_id));
        m.insert("auth_method".into(), Value::from("oauth"));
        m.insert("seat_required".into(), Value::Bool(true));
        crate::panel::spread_into(&mut m, &status);
        Ok(Value::Object(m))
    }

    /// `activateEnvironment(envId, code)`.
    pub async fn activate_environment(&self, env_id: &str, code: Option<&Value>) -> GResult<Value> {
        let t = code
            .and_then(Value::as_str)
            .map(trim)
            .unwrap_or("")
            .to_owned();
        if t.is_empty()
            || !(t.starts_with("CRAGS1.") || t.starts_with("CRAGL1.") || t.starts_with("CRAGK1."))
        {
            return Err(gfail("gemini_subscription_invalid_code", 400));
        }
        let env = self
            .host
            .call("get", crate::answer::obj([("id", Value::from(env_id))]))
            .await?;
        if env.get("auth_method").and_then(Value::as_str) == Some("api_key") {
            return Err(gfail("gemini_subscription_oauth_only", 409));
        }
        let license = self
            .host
            .call(
                "license-activate",
                crate::answer::obj([("id", Value::from(env_id)), ("code", Value::from(t))]),
            )
            .await?;
        Ok(crate::answer::obj([
            ("vm_id", Value::from(env_id)),
            ("license", license),
        ]))
    }
}

impl GeminiCragSubscription {
    /// `rebuildLocalIdentity()`.
    fn rebuild_local_identity(&self) -> GResult<String> {
        self.ensure_storage()?;
        let previous = self.resolve_host_id(false).ok();
        let next = loop {
            let mut b = [0u8; 16];
            let _ = getrandom::getrandom(&mut b);
            let candidate = sha256_hex(format!("{HOST_DOMAIN}{}", hex::encode(b)).as_bytes());
            if previous.as_deref() != Some(candidate.as_str()) {
                break candidate;
            }
        };
        for f in [
            self.paths.entitlement(),
            self.paths.sync_marker(),
            self.paths.credential(),
            self.paths.deferred(),
        ] {
            remove(&f);
        }
        publish(&self.paths.host_id(), &format!("{next}\n"), 0o644, false)?;
        self.auto_bind_backoff.lock().clear();
        *self.deferred_flush_backoff_until.lock() = 0;
        *self.last_expiry_refresh.lock() = None;
        *self.last_credential_recovery.lock() = None;
        Ok(next)
    }

    /// `orders({ limit, offset })`.
    pub async fn orders(&self, limit: i64, offset: i64) -> GResult<Value> {
        let limit = if (1..=200).contains(&limit) {
            limit
        } else {
            50
        };
        let offset = if (0..=1_000_000).contains(&offset) {
            offset
        } else {
            0
        };
        let host = self.resolve_host_id(false)?;
        let read_state = || {
            let local = self
                .package_authority()
                .ok()
                .and_then(|a| self.read_local(&a).ok().flatten());
            (self.stored_credential(), local)
        };
        let bootstrap = || async {
            if let Ok(a) = self.ensure_package_authority().await
                && let Ok(_g) = self.lock()
            {
                let _ = self.sync_locked(&a).await;
            }
        };
        let (mut cred, mut local) = read_state();
        if cred.is_none() {
            bootstrap().await;
            (cred, local) = read_state();
        }
        let body = || {
            let mut m = Map::new();
            m.insert("limit".into(), Value::from(limit));
            m.insert("offset".into(), Value::from(offset));
            m
        };
        let data = match self
            .call_authority_recovering(
                "orders",
                &host,
                cred.as_deref().unwrap_or(""),
                body(),
                local.as_ref(),
            )
            .await
        {
            Ok(d) => d,
            Err(e) if e.code() == "auth_forbidden" => {
                bootstrap().await;
                (cred, local) = read_state();
                self.call_authority_recovering(
                    "orders",
                    &host,
                    cred.as_deref().unwrap_or(""),
                    body(),
                    local.as_ref(),
                )
                .await?
            }
            Err(e) => return Err(e),
        };
        let arr = |k: &str| match data.get(k) {
            Some(v @ Value::Array(_)) => v.clone(),
            _ => Value::Array(Vec::new()),
        };
        let safe =
            |k: &str, d: i64| crate::jsv::safe_int(data.get(k)).map_or(Value::from(d), Value::from);
        let mut m = Map::new();
        m.insert(
            "host_id".into(),
            data.get("host_id")
                .filter(|v| v.is_string())
                .cloned()
                .unwrap_or(Value::from(host)),
        );
        m.insert(
            "product".into(),
            data.get("product")
                .filter(|v| v.is_string())
                .cloned()
                .unwrap_or(Value::from(PRODUCT)),
        );
        m.insert("orders".into(), arr("orders"));
        m.insert("vouchers".into(), arr("vouchers"));
        m.insert("total".into(), safe("total", 0));
        m.insert("limit".into(), safe("limit", limit));
        m.insert("offset".into(), safe("offset", offset));
        Ok(Value::Object(m))
    }

    /// `claimByOrder(orderId)`.
    pub async fn claim_by_order(&self, order_id: Option<&Value>) -> GResult<Value> {
        static ORDER: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"^[0-9a-zA-Z_-]{1,64}$").expect("re"));
        let t = order_id
            .and_then(Value::as_str)
            .map(trim)
            .unwrap_or("")
            .to_owned();
        if !ORDER.is_match(&t) {
            return Err(gfail("invalid_request", 400));
        }
        let _g = self.lock()?;
        let authority = self.ensure_package_authority().await?;
        let mut host = self.resolve_host_id(true)?;
        let mut previous = self.read_local(&authority)?;
        let mut cred = self.resolve_credential(&host, true)?;
        publish(&self.paths.sync_marker(), "pending\n", 0o644, false)?;
        let body = |a: &PackageAuthority| {
            let mut m = Map::new();
            m.insert("order_id".into(), Value::from(t.as_str()));
            m.insert(
                "issuer_public_key_id".into(),
                Value::from(a.issuer_id.as_str()),
            );
            m.insert(
                "payload_key_id".into(),
                Value::from(a.payload_key_id.as_str()),
            );
            m
        };
        let res: GResult<Value> = async {
            let mut identity_rebuilt = false;
            let data = match self
                .call_authority_recovering(
                    "claim-by-order",
                    &host,
                    &cred,
                    body(&authority),
                    previous.as_ref(),
                )
                .await
            {
                Ok(d) => d,
                Err(e) if self.can_auto_rebuild_for_auth_rejection(previous.as_ref(), &e) => {
                    host = self.rebuild_local_identity()?;
                    previous = None;
                    identity_rebuilt = true;
                    cred = self.resolve_credential(&host, true)?;
                    publish(&self.paths.sync_marker(), "pending\n", 0o644, false)?;
                    self.call_authority(
                        "claim-by-order",
                        &host,
                        Some(&cred),
                        body(&authority),
                        false,
                    )
                    .await
                    .inspect_err(|retry_err| {
                        if retry_err.code() == "auth_forbidden" {
                            self.record_credential_recovery(&host, Some("host_id_collision"));
                        }
                    })?
                }
                Err(e) => {
                    if e.code() == "auth_forbidden" {
                        self.record_credential_recovery(
                            &host,
                            e.recovery.as_deref().or(Some("host_id_collision")),
                        );
                    }
                    return Err(e);
                }
            };
            let ent = data
                .get("entitlement")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let claims =
                verify_host_entitlement(&ent, &host, &authority.public_key, true, self.now_s())?;
            if previous
                .as_ref()
                .is_some_and(|p| claims.revision < p.claims.revision)
            {
                return Err(gfail("gemini_subscription_invalid_entitlement", 502));
            }
            publish(&self.paths.entitlement(), &format!("{ent}\n"), 0o644, false)?;
            remove(&self.paths.sync_marker());
            self.record_credential_recovery(&host, None);
            self.auto_bind_backoff.lock().clear();
            let l = Local {
                host_id: host.clone(),
                code: ent,
                claims,
            };
            let mut status =
                self.format_status(Some(&host), Some(&authority), Some(&l), Some(&data), None);
            if identity_rebuilt && let Some(o) = status.as_object_mut() {
                o.insert("identity_rebuilt".into(), Value::Bool(true));
            }
            Ok(status)
        }
        .await;
        if let Err(e) = &res
            && e.code() != "gemini_subscription_authority_unavailable"
        {
            remove(&self.paths.sync_marker());
        }
        res
    }

    /// `migrate(fromHostInput, proofInput)`.
    pub async fn migrate(&self, from: Option<&Value>, proof: &Value) -> GResult<Value> {
        static ORDER: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"^[0-9a-zA-Z_-]{1,64}$").expect("re"));
        let raw = from
            .and_then(Value::as_str)
            .map(|s| trim(s).to_lowercase())
            .unwrap_or_default();
        let from_host = if is_hex64(&raw) {
            Some(raw.clone())
        } else {
            let clean = raw.replace('-', "");
            (clean.len() == 32
                && clean.bytes().all(|b| b.is_ascii_hexdigit())
                && clean != "0".repeat(32)
                && clean != "f".repeat(32))
            .then(|| sha256_hex(format!("{HOST_DOMAIN}{clean}").as_bytes()))
        };
        let Some(from_host) = from_host else {
            return Err(gfail("invalid_request", 400));
        };
        let mut proof_body = Map::new();
        let s = |k: &str| {
            proof
                .get(k)
                .and_then(Value::as_str)
                .map(trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        if let Some(p) = s("proof") {
            if p.starts_with("CRAGR1.") {
                proof_body.insert("proof_redemption_code".into(), Value::from(p));
            } else if ORDER.is_match(&p) {
                proof_body.insert("proof_order_id".into(), Value::from(p));
            } else {
                return Err(gfail("invalid_request", 400));
            }
        }
        if let Some(o) = s("proof_order_id") {
            if !ORDER.is_match(&o) {
                return Err(gfail("invalid_request", 400));
            }
            proof_body.insert("proof_order_id".into(), Value::from(o));
        }
        if let Some(c) = s("proof_redemption_code") {
            if !c.starts_with("CRAGR1.") {
                return Err(gfail("invalid_request", 400));
            }
            proof_body.insert("proof_redemption_code".into(), Value::from(c));
        }
        if proof_body.is_empty() {
            return Err(gfail("invalid_request", 400));
        }
        let _g = self.lock()?;
        let authority = self.ensure_package_authority().await?;
        let host = self.resolve_host_id(true)?;
        if from_host == host {
            return Err(gfail("invalid_request", 400));
        }
        let previous = self.read_local(&authority)?;
        let dest = match self.stored_credential() {
            Some(c) => c,
            None => self.resolve_credential(&host, true)?,
        };
        let mut body = Map::new();
        body.insert("from_host_id".into(), Value::from(from_host.as_str()));
        body.insert("to_host_id".into(), Value::from(host.as_str()));
        for (k, v) in proof_body {
            body.insert(k, v);
        }
        let data = self
            .call_authority_recovering("migrate", &host, &dest, body, previous.as_ref())
            .await?;
        let mut local = previous.clone();
        let mut remote = None;
        if let Some(ent) = data
            .get("rights")
            .and_then(|r| r.get("entitlement"))
            .and_then(Value::as_str)
            .filter(|e| !trim(e).is_empty())
        {
            let next = self.adopt(&host, ent, &authority)?;
            if previous
                .as_ref()
                .is_some_and(|p| next.claims.revision < p.claims.revision)
            {
                return Err(gfail("gemini_subscription_invalid_entitlement", 502));
            }
            publish(
                &self.paths.entitlement(),
                &format!("{}\n", next.code),
                0o644,
                false,
            )?;
            remove(&self.paths.sync_marker());
            self.auto_bind_backoff.lock().clear();
            local = Some(next);
            remote = data.get("rights").cloned();
        }
        let safe = |k: &str| crate::jsv::safe_int(data.get(k)).map_or(Value::from(0), Value::from);
        let mut m = Map::new();
        m.insert(
            "from_host_id".into(),
            data.get("from_host_id")
                .filter(|v| v.is_string())
                .cloned()
                .unwrap_or(Value::from(from_host)),
        );
        m.insert(
            "to_host_id".into(),
            data.get("to_host_id")
                .filter(|v| v.is_string())
                .cloned()
                .unwrap_or(Value::from(host.as_str())),
        );
        m.insert("migrated_vouchers".into(), safe("migrated_vouchers"));
        m.insert("migrated_orders".into(), safe("migrated_orders"));
        m.insert(
            "status".into(),
            self.format_status(
                Some(&host),
                Some(&authority),
                local.as_ref(),
                remote.as_ref(),
                None,
            ),
        );
        Ok(Value::Object(m))
    }

    /// `rebuildIdentity()`.
    pub async fn rebuild_identity(&self) -> GResult<Value> {
        let _g = self.lock()?;
        let next = self.rebuild_local_identity()?;
        let authority = self.package_authority().ok();
        Ok(self.format_status(Some(&next), authority.as_ref(), None, None, None))
    }

    /// `upgrade()`.
    pub async fn upgrade(&self) -> GResult<Value> {
        let _g = self.lock()?;
        let authority = self.ensure_package_authority().await?;
        let host = self.resolve_host_id(false)?;
        let cred = self.resolve_credential(&host, false)?;
        let Some(previous) = self.read_local(&authority)? else {
            return Err(gfail("gemini_subscription_not_active", 409));
        };
        publish(&self.paths.sync_marker(), "pending\n", 0o644, false)?;
        let res: GResult<Value> = async {
            let data = self
                .call_authority("upgrade", &host, Some(&cred), Map::new(), false)
                .await?;
            let ent = data
                .get("entitlement")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let claims =
                verify_host_entitlement(&ent, &host, &authority.public_key, true, self.now_s())?;
            if claims.version != 2 || claims.revision < previous.claims.revision {
                return Err(gfail("gemini_subscription_invalid_entitlement", 502));
            }
            publish(&self.paths.entitlement(), &format!("{ent}\n"), 0o644, false)?;
            remove(&self.paths.sync_marker());
            self.auto_bind_backoff.lock().clear();
            let upgraded = Local {
                host_id: host.clone(),
                code: ent,
                claims,
            };
            let (h, l, r, _, _) = self
                .flush_deferred_locked(&authority, host.clone(), Some(upgraded), Some(data), true)
                .await;
            Ok(self.format_status(Some(&h), Some(&authority), l.as_ref(), r.as_ref(), None))
        }
        .await;
        if let Err(e) = &res
            && e.code() != "gemini_subscription_authority_unavailable"
        {
            remove(&self.paths.sync_marker());
        }
        res
    }

    /// `purchaseDeviceId()`.
    pub fn purchase_device_id(&self) -> GResult<String> {
        self.resolve_host_id(true)
    }

    /// `renewalProof()` (gemini/subscription.mjs:1409, the Gemini shop's renewal quote; G7).
    pub async fn renewal_proof(&self) -> GResult<String> {
        let authority = self.ensure_package_authority().await?;
        let host_id = self.resolve_host_id(false)?;
        let Some(local) = self.read_local(&authority)? else {
            return Err(gfail("host_subscription_inactive", 409));
        };
        let cred = self.resolve_credential(&host_id, false)?;
        let data = self
            .call_authority_recovering("renewal-proof", &host_id, &cred, Map::new(), Some(&local))
            .await?;
        let proof = data.get("proof").and_then(Value::as_str).unwrap_or("");
        let ok = proof.len() <= 2048
            && proof.strip_prefix("CRAGRP1.").is_some_and(|rest| {
                let mut parts = rest.split('.');
                let a = parts.next().unwrap_or("");
                let b = parts.next().unwrap_or("");
                let seg = |s: &str| {
                    !s.is_empty()
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
                };
                parts.next().is_none() && seg(a) && seg(b)
            });
        if !ok {
            return Err(gfail("gemini_subscription_invalid_entitlement", 502));
        }
        Ok(proof.to_owned())
    }

    /// `checkAdmission(environment, { payloadMode })` (the data plane's seat gate, G3).
    pub fn check_admission(environment: &Value, payload_mode: Option<&str>) -> Value {
        if environment.is_null()
            || environment.get("auth_method").and_then(Value::as_str) == Some("api_key")
        {
            return crate::answer::obj([
                ("ok", Value::Bool(true)),
                ("seat_required", Value::Bool(false)),
            ]);
        }
        let lic = environment.get("crag_license").filter(|l| truthy(l));
        if payload_mode != Some("crag_subscription") && lic.is_none() {
            return crate::answer::obj([
                ("ok", Value::Bool(true)),
                ("seat_required", Value::Bool(false)),
            ]);
        }
        if lic.and_then(|l| l.get("valid")) == Some(&Value::Bool(true)) {
            let seat = lic
                .and_then(|l| l.get("seat"))
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or(Value::Null);
            return crate::answer::obj([
                ("ok", Value::Bool(true)),
                ("seat_required", Value::Bool(true)),
                ("seat", seat),
            ]);
        }
        let code = lic.and_then(|l| l.get("code")).and_then(Value::as_str);
        let deny = |status: u16, code: &str, message: &str| {
            crate::answer::obj([
                ("ok", Value::Bool(false)),
                ("status", Value::from(status)),
                ("code", Value::from(code)),
                ("message", Value::from(message)),
            ])
        };
        if code == Some("gemini_host_resource_exhausted") {
            return deny(
                503,
                "gemini_host_resource_exhausted",
                "宿主机文件描述符耗尽（EMFILE/ENFILE），Gemini 许可进程无法启动；请重启 vm2api-gemini 服务并检查 Unix 控制连接池是否泄漏。",
            );
        }
        if let Some(
            c @ ("gemini_sandbox_apparmor_restricted"
            | "gemini_sandbox_unavailable"
            | "gemini_crag_host_dir_permission_denied"
            | "gemini_crag_host_dir_missing"),
        ) = code
        {
            let m = crate::gemini_host::host_tables::host_error(c).map_or("", |(_, m)| m);
            return deny(503, c, m);
        }
        let code = code
            .filter(|c| crate::gemini_host::license_messages::license_message(c).is_some())
            .unwrap_or("license_required");
        let status = if code == "gemini_subscription_sync_pending" {
            503
        } else {
            403
        };
        deny(
            status,
            code,
            crate::gemini_host::license_messages::license_message(code).unwrap_or(""),
        )
    }
}

struct BusyGuard<'a>(&'a AtomicBool);

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[async_trait]
impl crate::collab::GeminiSubscriptionApi for GeminiCragSubscription {
    async fn ensure_environment_seat(&self, env_id: &str, env: &Value) -> bool {
        self.ensure_environment_seat_detail(env_id, env).await.0
    }

    async fn ensure_environment_seat_detail(
        &self,
        env_id: &str,
        env: &Value,
    ) -> (bool, Option<String>) {
        let env = if env.is_null() { None } else { Some(env) };
        let res = GeminiCragSubscription::ensure_environment_seat(self, env_id, env, None).await;
        let bound = res.get("bound") == Some(&Value::Bool(true));
        let error_code = res
            .get("error_code")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        (bound, error_code)
    }

    async fn release_environment(
        &self,
        env_id: &str,
        ignore_missing: bool,
        defer_on_failure: bool,
    ) -> Result<Value, PanelError> {
        GeminiCragSubscription::release_environment(self, env_id, ignore_missing, defer_on_failure)
            .await
    }
}

#[async_trait]
impl crate::background::SubscriptionMaintenance for GeminiCragSubscription {
    fn has_sync_pending(&self) -> bool {
        GeminiCragSubscription::has_sync_pending(self)
    }
    fn has_deferred_releases(&self) -> bool {
        GeminiCragSubscription::has_deferred_releases(self)
    }
    async fn recover(&self) -> Result<(), PanelError> {
        GeminiCragSubscription::recover(self).await.map(|_| ())
    }
    async fn refresh_expired_entitlement(&self) -> Result<(), PanelError> {
        GeminiCragSubscription::refresh_expired_entitlement(self)
            .await
            .map(|_| ())
    }
    async fn reconcile_seats(&self) -> Result<(), PanelError> {
        GeminiCragSubscription::reconcile_seats(self)
            .await
            .map(|_| ())
    }
}
