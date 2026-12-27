use super::{
    DEFAULT_BREAKER_COOLDOWN_MS, DEFAULT_MAX_REQUEST_BYTES, DEFAULT_SHARED_MAX_ACCOUNTS,
    atomic_write_file,
};
use gateway_upstream::codex_uds::{CodexUdsJsonResponse, is_codex_per_slot_mode};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodexKernelMode {
    Shared,
    PerSlot,
}

impl CodexKernelMode {
    pub fn from_env() -> Self {
        if is_codex_per_slot_mode() {
            Self::PerSlot
        } else {
            Self::Shared
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::PerSlot => "per-slot",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SharedCodexKernelPaths {
    pub run_dir: PathBuf,
    pub sock_path: PathBuf,
    pub cfg_path: PathBuf,
    pub token_path: PathBuf,
    pub bin_marker_path: PathBuf,
    pub log_path: PathBuf,
}

impl SharedCodexKernelPaths {
    pub fn for_project(project_root: &Path) -> Self {
        Self::in_dir(project_root.join("vms/run"))
    }

    pub(super) fn in_dir(run_dir: PathBuf) -> Self {
        Self {
            sock_path: run_dir.join("codex-shared-kernel.sock"),
            cfg_path: run_dir.join("codex-shared-kernel.json"),
            token_path: run_dir.join("codex-shared-kernel.token"),
            bin_marker_path: run_dir.join("codex-shared-kernel.bin"),
            log_path: run_dir.join("codex-shared-kernel.log"),
            run_dir,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PerSlotCodexKernelPaths {
    pub run_dir: PathBuf,
    pub sock_path: PathBuf,
    pub cfg_path: PathBuf,
    pub bin_marker_path: PathBuf,
    pub token_path: PathBuf,
    pub cred_path: PathBuf,
    pub installation_id_path: PathBuf,
    pub log_path: PathBuf,
}

impl PerSlotCodexKernelPaths {
    pub fn for_slot(project_root: &Path, vm_id: &str) -> Self {
        let vm_dir = project_root.join("vms").join(vm_id);
        let run_dir = vm_dir.join("run");
        Self {
            sock_path: run_dir.join("codex-kernel.sock"),
            cfg_path: run_dir.join("codex-kernel.json"),
            bin_marker_path: run_dir.join("codex-kernel.bin"),
            token_path: run_dir.join("internal.token"),
            cred_path: vm_dir.join("codex-credentials.json"),
            installation_id_path: run_dir.join("codex-installation-id"),
            log_path: run_dir.join("codex-kernel.log"),
            run_dir,
        }
    }
}

pub(super) fn looks_like_uuid(value: &str) -> bool {
    let mut groups = value.split('-');
    let lens = [8usize, 4, 4, 4, 12];
    for expected in lens {
        let Some(group) = groups.next() else {
            return false;
        };
        if group.len() != expected || !group.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
    }
    groups.next().is_none()
}

fn resolve_device_id(vm: &Value, path: &Path, preferred_id: Option<&str>) -> String {
    if let Some(pref) = preferred_id.map(str::trim).filter(|s| looks_like_uuid(s)) {
        return pref.to_owned();
    }
    if let Ok(raw) = fs::read_to_string(path) {
        let trimmed = raw.trim();
        if looks_like_uuid(trimmed) {
            return trimmed.to_owned();
        }
    }
    let vm_candidate = vm
        .get("codex")
        .and_then(|c| c.get("installation_id"))
        .or_else(|| vm.get("device_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| looks_like_uuid(s))
        .map(str::to_owned);
    let id = vm_candidate.unwrap_or_else(|| Uuid::new_v4().to_string());
    let _ = atomic_write_file(path, format!("{id}\n").as_bytes(), 0o600);
    id
}

#[derive(Clone, Debug)]
pub(super) struct CodexResolvedIdentity {
    pub(super) device_id: String,
    pub(super) client_environment: Option<Value>,
    pub(super) telemetry_runtime: Option<Value>,
}

/// Resolve Codex slot identity (`device_id`, `client_environment`, `telemetry_runtime`)
/// from `<project_root>/data/computers/<vm_id>/computer-profile.json` via `vm2-slot` SSOT
/// (`codex-kernel-supervisor.mjs:resolveCodexIdentity`).
pub(super) fn resolve_codex_identity(
    project_root: &Path,
    vm: &Value,
    installation_id_path: &Path,
) -> CodexResolvedIdentity {
    let vm_id = vm.get("id").and_then(Value::as_str).unwrap_or("").trim();
    if !vm_id.is_empty() {
        let comp_dir = project_root.join("data").join("computers").join(vm_id);
        let comp_dir_s = comp_dir.to_string_lossy().to_string();
        if let Some(profile) = vm2_slot::identity::unified::read_computer_profile(&comp_dir_s) {
            let existing_id = fs::read_to_string(installation_id_path)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let profile_js = vm2_slot::jscompat_local::json::JsValue::Object(profile.clone());
            let fallback_js = existing_id.as_deref().map(|eid| {
                let mut o = vm2_slot::jscompat_local::json::JsObject::new();
                o.set("installationId", eid);
                vm2_slot::jscompat_local::json::JsValue::Object(o)
            });
            let derived = vm2_slot::identity::native::derive_codex_identity_from_computer_profile(
                Some(&profile_js),
                fallback_js.as_ref(),
            );
            let derived_serde = vm2_slot::json_bridge::to_serde(
                &vm2_slot::jscompat_local::json::JsValue::Object(derived),
            );
            let preferred_id = derived_serde
                .get("deviceId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| looks_like_uuid(s));
            let device_id = resolve_device_id(vm, installation_id_path, preferred_id);
            let profile_serde = vm2_slot::json_bridge::to_serde(&profile_js);
            let mut client_env = derived_serde.get("clientEnvironment").cloned();
            if let Some(explicit) = profile_serde
                .get("codex")
                .and_then(|c| c.get("client_environment"))
                .and_then(Value::as_object)
            {
                let mut merged = client_env
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                if let Some(os_rel) = explicit.get("os_release").and_then(Value::as_object) {
                    let mut cur_os = merged
                        .get("os_release")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    for k in ["id", "version_id"] {
                        if let Some(v) = os_rel
                            .get(k)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            cur_os.insert(k.into(), json!(v));
                        }
                    }
                    merged.insert("os_release".into(), Value::Object(cur_os));
                }
                for k in ["machine", "term", "term_program", "term_program_version"] {
                    if let Some(v) = explicit
                        .get(k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        merged.insert(k.into(), json!(v));
                    }
                }
                client_env = Some(Value::Object(merged));
            }
            let telemetry_runtime = derived_serde
                .get("telemetryRuntime")
                .filter(|v| v.is_object())
                .cloned()
                .or_else(|| telemetry_runtime_for_vm(vm));
            return CodexResolvedIdentity {
                device_id,
                client_environment: client_env.filter(|v| v.is_object()),
                telemetry_runtime,
            };
        }
    }
    CodexResolvedIdentity {
        device_id: resolve_device_id(vm, installation_id_path, None),
        client_environment: None,
        telemetry_runtime: telemetry_runtime_for_vm(vm),
    }
}

pub(super) fn max_request_bytes_for_routing(routing: &Value) -> u64 {
    let bytes =
        vm2_core::config::max_request_bytes(Some(routing), DEFAULT_MAX_REQUEST_BYTES as f64);
    if bytes.is_finite() && bytes > 0.0 {
        bytes as u64
    } else {
        DEFAULT_MAX_REQUEST_BYTES
    }
}

pub(super) fn codex_upstream_transport(routing: &Value) -> &'static str {
    gateway_proto::resolve_codex_upstream_transport(routing)
}

fn telemetry_runtime_for_vm(vm: &Value) -> Option<Value> {
    let rt = vm.get("runtime")?.as_object()?;
    let collected = rt.get("identity_collected_at")?;
    if collected.is_null() || collected == &Value::Bool(false) || collected.as_str() == Some("") {
        return None;
    }
    let os = rt
        .get("guest_platform")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let version = rt
        .get("guest_os_version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let arch = rt
        .get("guest_arch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(json!({
        "runtime_os": os,
        "runtime_os_version": version,
        "runtime_arch": arch,
    }))
}

/// The error code of a `kin-codex-kernel` answer: `{"error":{"code":...}}` (0.5.9 `ErrorBody`),
/// falling back to a top-level `code` or string `error`. Only an identifier-shaped value
/// ([`is_error_code`]) is a code: a free-text string `error` can echo the upstream body, and the
/// code is shown and persisted unmasked (`Display`, `refresh_error`), #4635 review P2-3. That
/// text still reaches the (masked) message.
pub fn kernel_error_code(resp: &CodexUdsJsonResponse) -> Option<String> {
    let json = resp.json.as_ref()?;
    json.get("error")
        .and_then(|e| e.get("code"))
        .or_else(|| json.get("code"))
        .or_else(|| json.get("error").filter(|e| e.is_string()))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| is_error_code(s))
        .map(str::to_owned)
}

/// A short machine code (`account_not_found`, `invalid_grant`, `kernel.busy`): ASCII letters,
/// digits and `_` `-` `.` only. A colon can introduce a credential value.
fn is_error_code(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// The kernel's error text with credential-shaped substrings masked: it reaches logs and the
/// panel (`GPT OAuth 刷新失败: {message}`), and a kernel may echo the upstream OAuth error.
fn kernel_error_message(resp: &CodexUdsJsonResponse) -> String {
    let raw = resp
        .json
        .as_ref()
        .and_then(|j| {
            j.get("error")
                .and_then(|e| e.get("message"))
                .or_else(|| j.get("error").filter(|e| e.is_string()))
                .or_else(|| j.get("message"))
        })
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| resp.error.clone())
        .unwrap_or_else(|| format!("codex kernel HTTP {}", resp.status));
    crate::cp_wire::diagnose::redact_secrets(&raw)
}

/// A failed `kin-codex-kernel` account command (credential import / forced refresh).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexKernelOpError {
    /// Kernel HTTP status; `0` = transport failure (result unknown).
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl CodexKernelOpError {
    pub(super) fn new(status: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
        }
    }

    pub(super) fn from_resp(resp: &CodexUdsJsonResponse, fallback: &str) -> Self {
        Self {
            status: resp.status,
            code: kernel_error_code(resp).unwrap_or_else(|| {
                if resp.status == 0 {
                    "codex_kernel_unreachable".to_owned()
                } else {
                    fallback.to_owned()
                }
            }),
            message: kernel_error_message(resp),
        }
    }
}

impl std::fmt::Display for CodexKernelOpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (HTTP {}): {}", self.code, self.status, self.message)
    }
}

/// `CredentialAck` of `PUT /internal/v1/accounts/{ref}/credential`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialPushAck {
    pub env_generation: u64,
    pub credential_generation: u64,
}

/// `RefreshAck` of `POST /internal/v1/accounts/{ref}/ops/refresh` (no token is returned).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefreshPushAck {
    pub env_generation: u64,
    pub credential_generation: u64,
    /// Unix milliseconds of the new access token, when the kernel could read it.
    pub expires_at: Option<u64>,
}

/// `credential.expires_at` for `CredentialPut`: the kernel only takes integer Unix milliseconds
/// (`crates/credentials/src/stored.rs` `import`); seconds are scaled, ISO strings parsed, anything
/// else dropped (the kernel then derives it from the JWT `exp`).
pub fn normalize_credential_expires_at_ms(raw: Option<&Value>) -> Option<u64> {
    let scale = |n: f64| -> Option<u64> {
        (n.is_finite() && n > 0.0).then_some(if n > 1e11 {
            n as u64
        } else {
            (n * 1000.0) as u64
        })
    };
    match raw? {
        Value::Number(n) => scale(n.as_f64()?),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            if let Ok(n) = t.parse::<f64>() {
                return scale(n);
            }
            vm2_core::jscompat_local::time::date_parse(t)
                .filter(|ms| ms.is_finite() && *ms > 0.0)
                .map(|ms| ms as u64)
        }
        _ => None,
    }
}

/// Build the `CredentialPut.credential` map (the kernel's `accounts[0]`) from a flat account row:
/// token / identity fields only, `expires_at` as integer milliseconds.
pub fn credential_put_payload(account: &Map<String, Value>) -> Map<String, Value> {
    const KEYS: [&str; 9] = [
        "access_token",
        "refresh_token",
        "id_token",
        "chatgpt_account_id",
        "email",
        "account_id",
        "chatgpt_plan_type",
        "chatgpt_subscription_active_until",
        "id",
    ];
    let mut out = Map::new();
    for k in KEYS {
        if let Some(v) = account.get(k).filter(|v| match v {
            Value::String(s) => !s.trim().is_empty(),
            Value::Null => false,
            _ => true,
        }) {
            out.insert(k.to_owned(), v.clone());
        }
    }
    if let Some(ms) = normalize_credential_expires_at_ms(account.get("expires_at")) {
        out.insert("expires_at".to_owned(), json!(ms));
    }
    out
}

/// Slot statuses that do not keep a registration in the shared daemon (`HARD_DOWN_CODEX`,
/// `src/server.mjs` startup reconcile).
const HARD_DOWN_CODEX: [&str; 4] = ["stopped", "dead", "error", "disabled"];

/// Local (non-node) Codex slot records under `<project_root>/vms`, optionally without the
/// hard-down ones (startup / registry-empty reconcile, `server.mjs:3761`).
pub fn local_codex_vm_records(project_root: &Path, include_down: bool) -> Vec<Value> {
    let dir = project_root.join("vms");
    vm2_slot::vm_file::scan_vm_records(&dir.to_string_lossy())
        .0
        .into_iter()
        .filter_map(|(_, vm)| {
            let js = vm2_slot::jscompat_local::json::JsValue::Object(vm);
            if !vm2_slot::kind::is_codex_vm(&js) {
                return None;
            }
            let val = vm2_slot::json_bridge::to_serde(&js);
            let remote = val
                .get("node_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            let status = val
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let down = HARD_DOWN_CODEX.contains(&status.as_str());
            (!remote && (include_down || !down)).then_some(val)
        })
        .collect()
}

/// Deployment proxy behind a host-local egress slot (`localEgressProxyUrl`): the kernel runs
/// with ambient proxy variables stripped (`codex_kernel_env`), so the slot's exit must be passed
/// explicitly as its `proxy_url`.
pub(super) fn local_egress_proxy_url_from(lookup: impl Fn(&str) -> Option<String>) -> String {
    for key in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        if let Some(v) = lookup(key)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
        {
            return match v.get(..9) {
                Some(head) if head.eq_ignore_ascii_case("socks5://") => {
                    format!("socks5h://{}", &v[9..])
                }
                _ => v,
            };
        }
    }
    String::new()
}

/// `resolveSlotProxy` for a local Codex slot: `(proxy_url, proxy_required)`.
///
/// A host-local egress binding exits through the deployment proxy and requires it when one is
/// configured; a bound proxy is the slot's exit and is always required (fail closed instead of
/// going direct). No binding at all registers a direct account — callers unbinding a running
/// slot remove its account instead (`rebind_exit`).
pub fn resolve_slot_proxy(vm: &Value) -> (String, bool) {
    let local_exit = crate::cp_routes::vm_codex::is_local_egress_proxy(vm.get("proxy"));
    if local_exit && vm2_hostports::host::node_id(vm).is_none() {
        let url = local_egress_proxy_url_from(|k| std::env::var(k).ok());
        let required = !url.is_empty();
        return (url, required);
    }
    let url = crate::cp_routes::vm_codex::host_proxy_url_for_vm(vm).unwrap_or_default();
    let required = !url.is_empty();
    (url, required)
}

pub fn default_codex_ws_limits_json(routing: Option<&Value>) -> Value {
    let mut map = Map::new();
    map.insert("global_connecting".into(), json!(0u64));
    map.insert("proxy_connecting".into(), json!(0u64));
    map.insert("proxy_retries_per_second".into(), json!(8u64));
    map.insert("proxy_connections".into(), json!(0u64));
    map.insert("fallback_after_ms".into(), json!(800u64));
    // A single high-effort Codex step can stay silent for well over five minutes.
    map.insert("read_idle_ms".into(), json!(1_200_000u64));
    map.insert("max_age_ms".into(), json!(3_300_000u64));
    map.insert("idle_ttl_ms".into(), json!(240_000u64));
    map.insert("idle_limit".into(), json!(0u64));
    if let Some(overrides) = routing
        .and_then(|r| r.get("codex"))
        .and_then(|c| c.get("ws_limits"))
        .and_then(Value::as_object)
    {
        for key in [
            "global_connecting",
            "proxy_connecting",
            "proxy_retries_per_second",
            "proxy_connections",
            "fallback_after_ms",
            "read_idle_ms",
            "max_age_ms",
            "idle_ttl_ms",
            "idle_limit",
        ] {
            if let Some(v) = overrides.get(key).and_then(Value::as_u64) {
                map.insert(key.into(), json!(v));
            }
        }
    }
    Value::Object(map)
}

pub fn default_codex_ingress_limits_json(routing: Option<&Value>) -> Value {
    let mut map = Map::new();
    map.insert("requests".into(), json!(128u64));
    map.insert("body_mib".into(), json!(256u64));
    map.insert("images".into(), json!(4u64));
    if let Some(overrides) = routing
        .and_then(|r| r.get("codex"))
        .and_then(|c| c.get("ingress_limits"))
        .and_then(Value::as_object)
    {
        for key in ["requests", "body_mib", "images"] {
            if let Some(v) = overrides.get(key).and_then(Value::as_u64) {
                map.insert(key.into(), json!(v));
            }
        }
    }
    Value::Object(map)
}

fn shared_ws_limits(routing: &Value) -> Value {
    let mut ws = default_codex_ws_limits_json(Some(routing));
    ws.as_object_mut().unwrap().extend(warm_settings(routing));
    ws
}

pub(super) fn warm_settings(routing: &Value) -> Map<String, Value> {
    let mut ws = Map::new();
    let legacy;
    let policy = if routing["vendors"].is_object() {
        &routing["vendors"]["openai"]
    } else {
        legacy = vm2_core::routing::vendors::legacy_policy(routing, "openai");
        &legacy
    };
    let session = &policy["session"];
    let scheduler = &policy["scheduler"];
    let quota = &routing["codex"]["quota"];
    let number = |v: &Value| v.as_f64().filter(|n| n.fract() == 0.0).map(|n| n as u64);
    let target = routing["codex"]["ws_limits"]["warm_target"]
        .as_u64()
        .unwrap_or(10)
        .min(128);
    ws.insert(
        "warm_target".into(),
        json!(if codex_upstream_transport(routing) == "http" {
            0
        } else {
            target
        }),
    );
    ws.insert(
        "sticky_ttl_ms".into(),
        json!(if session["enabled"] == false {
            0
        } else {
            number(&session["session_ttl_seconds"])
                .unwrap_or(3600)
                .min(604_800)
                * 1000
        }),
    );

    let global = [
        &quota["max_sessions"],
        &scheduler["max_primary_sessions"],
        &scheduler["account_max_concurrency"],
    ];
    let cap = global
        .into_iter()
        .filter_map(number)
        .filter(|&n| n > 0)
        .min()
        .unwrap_or(0);
    ws.insert("warm_account_limit".into(), json!(cap.min(u32::MAX as u64)));
    ws
}

/// `SharedConfig`. `oauth_token_url` is the contract-test token endpoint (Node `oauthTokenUrl`);
/// the kernel honours it only with `test_endpoints` on, which also forces it here.
pub fn build_shared_kernel_config_doc_with_routing(
    sock_path: &Path,
    token: &str,
    oauth_token_url: Option<&str>,
    routing: Option<&Value>,
) -> Value {
    let test_endpoints = oauth_token_url.is_some()
        || std::env::var("KIN_CODEX_TEST_ENDPOINTS").ok().as_deref() == Some("1");
    let mut doc = json!({
        "socket_path": sock_path.to_string_lossy(),
        "internal_token": token,
        "max_accounts": DEFAULT_SHARED_MAX_ACCOUNTS,
        "breaker_cooldown_ms": DEFAULT_BREAKER_COOLDOWN_MS,
        "ws_limits": routing.map_or_else(|| default_codex_ws_limits_json(None), shared_ws_limits),
        "ingress_limits": default_codex_ingress_limits_json(routing),
        "test_endpoints": test_endpoints,
    });
    if let Some(url) = oauth_token_url {
        doc["oauth_token_url"] = json!(url);
    }
    doc
}

/// Build clean environment for `kin-codex-kernel` (strips ambient proxy env vars so outbound
/// egress strictly follows per-account `proxy_url` / direct config).
pub fn codex_kernel_env() -> Vec<(String, String)> {
    std::env::vars()
        .filter(|(k, _)| {
            !matches!(
                k.to_ascii_lowercase().as_str(),
                "http_proxy" | "https_proxy" | "all_proxy" | "no_proxy"
            )
        })
        .collect()
}

#[cfg(test)]
mod kernel_error_redaction_tests {

    /// P2-3 (#4649 review): a string `error` shaped like `<short field>:<value>` passes the
    /// identifier check (`:` is allowed) and reaches `code` and `Display` unmasked.
    #[test]
    fn a_short_field_colon_value_error_is_not_taken_as_a_code() {
        for raw in [
            "rt:fake-refresh-value-0311",
            "token:fake-refresh-value-0311",
        ] {
            let resp = CodexUdsJsonResponse {
                status: 502,
                ok: false,
                json: Some(json!({ "error": raw })),
                raw: String::new(),
                error: None,
            };
            let err = CodexKernelOpError::from_resp(&resp, "refresh_failed");
            let shown = err.to_string();
            assert!(
                !err.code.contains("fake-refresh-value-0311"),
                "code leaks: {}",
                err.code
            );
            assert!(
                !shown.contains("fake-refresh-value-0311"),
                "display leaks: {shown}"
            );
        }
    }
    use super::*;

    /// A kernel error body that echoes credential material (an upstream OAuth error carrying the
    /// bearer, a token field) must not reach logs (`warn!(error = %e)`) or the panel response
    /// (`GPT OAuth 刷新失败: {message}`) verbatim.
    #[test]
    fn kernel_error_message_never_carries_credentials() {
        let resp = CodexUdsJsonResponse {
            status: 502,
            ok: false,
            json: Some(json!({ "error": {
                "code": "refresh_failed",
                "message": "upstream 401: Authorization: Bearer fake-bearer-value-0001 refresh_token=fake-refresh-value-0002",
            } })),
            raw: String::new(),
            error: None,
        };

        let err = CodexKernelOpError::from_resp(&resp, "refresh_failed");
        let shown = err.to_string();

        assert_eq!(err.code, "refresh_failed");
        for secret in ["fake-bearer-value-0001", "fake-refresh-value-0002"] {
            assert!(
                !err.message.contains(secret),
                "message leaks: {}",
                err.message
            );
            assert!(!shown.contains(secret), "display leaks: {shown}");
        }
        assert!(
            shown.contains("upstream 401"),
            "keeps the diagnosis: {shown}"
        );
    }

    /// The kernel often embeds the upstream body as an escaped JSON string, and a Cookie header
    /// carries several `name=value` pairs: every credential value is masked, not only the first.
    #[test]
    fn round5_kernel_display_masks_compound_values() {
        let mut leaked = Vec::new();
        for (kind, message) in [
            ("basic", "Authorization: Basic FakeRoundFive=="),
            ("password", r#"{"password":"fake word FakeRoundFive"}"#),
            ("cookie", "Cookie: 'session=part'FakeRoundFive; next=fake"),
        ] {
            let resp = CodexUdsJsonResponse {
                status: 502,
                ok: false,
                json: Some(json!({ "error": { "message": message } })),
                raw: String::new(),
                error: None,
            };
            let shown = CodexKernelOpError::from_resp(&resp, "refresh_failed").to_string();
            if shown.contains("FakeRoundFive") {
                leaked.push(kind);
            }
        }
        assert!(leaked.is_empty(), "unmasked fields: {leaked:?}");
    }

    #[test]
    fn kernel_error_message_masks_escaped_json_and_every_cookie_pair() {
        let resp = CodexUdsJsonResponse {
            status: 502,
            ok: false,
            json: Some(json!({ "error": {
                "code": "refresh_failed",
                "message": concat!(
                    r#"upstream body: {\"error\":\"invalid_request\",\"refresh_token\":\"fake-refresh-value-0003\"} "#,
                    "Cookie: session=fake-cookie-value-0004; __Secure-next-auth=fake-cookie-value-0005",
                ),
            } })),
            raw: String::new(),
            error: None,
        };

        let err = CodexKernelOpError::from_resp(&resp, "refresh_failed");

        for secret in [
            "fake-refresh-value-0003",
            "fake-cookie-value-0004",
            "fake-cookie-value-0005",
        ] {
            assert!(
                !err.message.contains(secret),
                "message leaks: {}",
                err.message
            );
        }
        assert!(err.message.contains("invalid_request"), "{}", err.message);
    }

    /// P2-3 (#4635 review): a kernel answer whose `error` is a plain string becomes the error's
    /// `code`, which `Display` prints next to the message. The string can echo the upstream body:
    /// neither the code nor the Display may carry its credential values.
    #[test]
    fn a_string_kernel_error_does_not_reach_display_verbatim() {
        let resp = CodexUdsJsonResponse {
            status: 502,
            ok: false,
            json: Some(json!({
                "error": "upstream 400: refresh_token=fake-refresh-value-0201 Authorization: Bearer fake-bearer-value-0202",
            })),
            raw: String::new(),
            error: None,
        };

        let err = CodexKernelOpError::from_resp(&resp, "refresh_failed");
        let shown = err.to_string();

        for secret in ["fake-refresh-value-0201", "fake-bearer-value-0202"] {
            assert!(!err.code.contains(secret), "code leaks: {}", err.code);
            assert!(!shown.contains(secret), "display leaks: {shown}");
        }
        assert!(
            shown.contains("upstream 400"),
            "keeps the diagnosis: {shown}"
        );
    }
}
