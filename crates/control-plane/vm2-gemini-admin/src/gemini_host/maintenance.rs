//! Gemini maintenance socket (`/run/vm2api-gemini-maintenance/control.sock`, Python
//! `gemini-maintenance.py`, root-only service) and the panel view built on it.
//!
//! Ports src/lib/gemini/maintenance.mjs: `callGeminiMaintenance` (:39, `POST /status` with
//! `{}`, `POST /jobs {action, release_id?, force?}` -> 202, 256 KiB answer cap, 8 s, no retry),
//! `snapshotView` (:99) and the request validation of `createGeminiMaintenanceHandler` (:221).

use super::error::GeminiError;
use super::http1::{self, BodyError};
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::time::Duration;
use vm2_catalog::gemini_policy::js;

pub const DEFAULT_MAINTENANCE_SOCKET: &str = "/run/vm2api-gemini-maintenance/control.sock";
pub const MAX_MAINTENANCE_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const MAINTENANCE_TIMEOUT: Duration = Duration::from_millis(8_000);
pub const MAINTENANCE_ROOT: &str = "/api/panel/gemini/maintenance";
pub const ACTIONS: &[&str] = &[
    "diagnose",
    "install",
    "repair",
    "recover",
    "update_cli",
    "update_native",
    "rollback",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaintenanceOp {
    Status,
    Jobs,
}

impl MaintenanceOp {
    pub fn name(self) -> &'static str {
        match self {
            MaintenanceOp::Status => "status",
            MaintenanceOp::Jobs => "jobs",
        }
    }
}

fn failure(code: &str) -> GeminiError {
    GeminiError::coded(code, 503)
}

#[derive(Clone, Debug)]
pub struct MaintenanceClient {
    socket_path: PathBuf,
    check_platform: bool,
    timeout: Duration,
}

impl MaintenanceClient {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            check_platform: true,
            timeout: MAINTENANCE_TIMEOUT,
        }
    }

    /// `KIN_GEMINI_MAINTENANCE_SOCKET || default`.
    pub fn from_env() -> Self {
        let path = std::env::var("KIN_GEMINI_MAINTENANCE_SOCKET")
            .ok()
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| DEFAULT_MAINTENANCE_SOCKET.to_owned());
        Self::new(path)
    }

    pub fn with_platform_check(mut self, check: bool) -> Self {
        self.check_platform = check;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// `callGeminiMaintenance(operation, body)`.
    pub async fn call(&self, op: MaintenanceOp, body: &Value) -> Result<Value, GeminiError> {
        if self.check_platform && !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return Err(failure("gemini_maintenance_unsupported_platform"));
        }
        if !self.socket_path.is_absolute() {
            return Err(failure("gemini_maintenance_invalid_socket"));
        }
        let bytes = js::stringify(body);
        let head = http1::encode_head(
            "POST",
            &format!("/{}", op.name()),
            &[
                ("Content-Type".into(), "application/json".into()),
                ("Content-Length".into(), bytes.len().to_string()),
                ("Host".into(), "localhost".into()),
                ("Connection".into(), "keep-alive".into()),
            ],
        );
        let work = async {
            let stream = http1::connect(&self.socket_path)
                .await
                .map_err(|code| failure(socket_code(code)))?;
            let mut resp = http1::exchange(
                stream,
                &head,
                bytes.as_bytes(),
                super::host::EARLY_RESPONSE_GRACE,
            )
            .await
            .map_err(|e| failure(socket_code(e.code())))?;
            let mut data = Vec::new();
            loop {
                match resp.body.next_chunk().await {
                    Ok(Some(chunk)) => {
                        data.extend_from_slice(&chunk);
                        if data.len() > MAX_MAINTENANCE_RESPONSE_BYTES {
                            return Err(failure("gemini_maintenance_protocol_error"));
                        }
                    }
                    Ok(None) => break,
                    Err(BodyError::Aborted | BodyError::Io(_)) => {
                        return Err(GeminiError::response_aborted());
                    }
                    Err(BodyError::Malformed(code)) => return Err(failure(socket_code(code))),
                }
            }
            let result = js::parse_json_lossy(&data)
                .ok_or_else(|| failure("gemini_maintenance_protocol_error"))?;
            let status = resp.head.status;
            if status != 200 && !(op == MaintenanceOp::Jobs && status == 202) {
                let code = super::host::sanitize_gemini_code(js::prop(Some(&result), "code"))
                    .unwrap_or("gemini_maintenance_failed");
                let status = if matches!(status, 400 | 403 | 409 | 503) {
                    status
                } else {
                    503
                };
                return Err(GeminiError::coded(code, status));
            }
            Ok(result)
        };
        match tokio::time::timeout(self.timeout, work).await {
            Ok(r) => r,
            Err(_) => Err(failure("gemini_maintenance_timeout")),
        }
    }
}

fn socket_code(code: &str) -> &'static str {
    match code {
        "ABORT_ERR" => "gemini_maintenance_timeout",
        "EACCES" | "EPERM" => "gemini_maintenance_denied",
        "ENOENT" | "ECONNREFUSED" => "gemini_maintenance_unavailable",
        _ => "gemini_maintenance_transport_error",
    }
}

/// `codeOf`.
fn code_of(v: Option<&Value>) -> Value {
    super::host::sanitize_gemini_code(v).map_or(Value::Null, Value::from)
}

/// `/^[A-Za-z0-9][A-Za-z0-9._-]{0,95}$/`.
fn label_ok(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 96
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn label(v: Option<&Value>) -> Value {
    js::str_of(v)
        .filter(|s| label_ok(s))
        .map_or(Value::Null, Value::from)
}

/// `typeof v === 'string' && v.length <= 64 && Number.isFinite(Date.parse(v))`.
fn timestamp(v: Option<&Value>) -> Value {
    js::str_of(v)
        .filter(|s| js::utf16_len(s) <= 64 && date_parse_ok(s))
        .map_or(Value::Null, Value::from)
}

/// `Date.parse` accepts it. Implements the ECMAScript date-time string format and the
/// `YYYY-MM-DD HH:mm[:ss[.fff]]` form V8 also takes (what the Python host writes);
/// V8's legacy free-form fallback is not reproduced (DIFFERENCES.md).
pub fn date_parse_ok(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0usize;
    let digits = |i: &mut usize, n: usize| -> Option<u32> {
        if *i + n > b.len() || !b[*i..*i + n].iter().all(u8::is_ascii_digit) {
            return None;
        }
        let v = std::str::from_utf8(&b[*i..*i + n]).ok()?.parse().ok()?;
        *i += n;
        Some(v)
    };
    let year_ok = if b.first().is_some_and(|c| *c == b'+' || *c == b'-') {
        i = 1;
        digits(&mut i, 6).is_some()
    } else {
        digits(&mut i, 4).is_some()
    };
    if !year_ok {
        return false;
    }
    let mut month = 1;
    let mut day = 1;
    if b.get(i) == Some(&b'-') {
        i += 1;
        let Some(m) = digits(&mut i, 2) else {
            return false;
        };
        month = m;
        if b.get(i) == Some(&b'-') {
            i += 1;
            let Some(d) = digits(&mut i, 2) else {
                return false;
            };
            day = d;
        }
    }
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return false;
    }
    if i == b.len() {
        return true;
    }
    if !matches!(b[i], b'T' | b't' | b' ') {
        return false;
    }
    i += 1;
    let (Some(h), true) = (digits(&mut i, 2), b.get(i) == Some(&b':')) else {
        return false;
    };
    i += 1;
    let Some(min) = digits(&mut i, 2) else {
        return false;
    };
    let mut sec = 0;
    if b.get(i) == Some(&b':') {
        i += 1;
        let Some(s2) = digits(&mut i, 2) else {
            return false;
        };
        sec = s2;
        if b.get(i) == Some(&b'.') {
            i += 1;
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i == start {
                return false;
            }
        }
    }
    if h > 24 || min > 59 || sec > 59 || (h == 24 && (min > 0 || sec > 0)) {
        return false;
    }
    if i == b.len() {
        return true;
    }
    match b[i] {
        b'Z' | b'z' => i + 1 == b.len(),
        b'+' | b'-' => {
            i += 1;
            let Some(oh) = digits(&mut i, 2) else {
                return false;
            };
            if b.get(i) == Some(&b':') {
                i += 1;
            }
            let Some(om) = digits(&mut i, 2) else {
                return false;
            };
            oh <= 23 && om <= 59 && i == b.len()
        }
        _ => false,
    }
}

const RELEASE_RE_PARTS: usize = 3;

/// `normalizeReleaseVersion`: trim, drop a leading `v`, `^\d{1,9}\.\d{1,9}\.\d{1,9}(-rc\.\d{1,9})?$`.
pub fn normalize_release_version(v: Option<&Value>) -> Option<String> {
    let s = js::str_of(v)?;
    let t = js::trim(s);
    let t = t.strip_prefix('v').unwrap_or(t);
    parse_release(t).map(|_| t.to_owned())
}

fn parse_release(s: &str) -> Option<[u64; 5]> {
    let (core, rc) = match s.split_once("-rc.") {
        Some((core, rc)) => (core, Some(rc)),
        None => (s, None),
    };
    let nums: Vec<&str> = core.split('.').collect();
    let num_ok = |p: &str| (1..=9).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit());
    if nums.len() != RELEASE_RE_PARTS || !nums.iter().all(|p| num_ok(p)) {
        return None;
    }
    if let Some(rc) = rc {
        if !num_ok(rc) {
            return None;
        }
    }
    let n = |p: &str| p.parse::<u64>().unwrap_or(0);
    Some([
        n(nums[0]),
        n(nums[1]),
        n(nums[2]),
        if rc.is_some() { 0 } else { 1 },
        rc.map_or(0, n),
    ])
}

/// `compareReleaseVersion`.
pub fn compare_release_version(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    Some(parse_release(left)?.cmp(&parse_release(right)?))
}

/// What `snapshotView` can throw: the protocol error, or a JS TypeError (`null.id`), which
/// the handler reports as `gemini_maintenance_failed`.
fn type_error() -> GeminiError {
    GeminiError {
        name: Some("TypeError"),
        code: String::new(),
        message: "Cannot read properties of null".into(),
        ..GeminiError::default()
    }
}

/// `snapshotView(raw, { controlPlaneVersion })`.
pub fn snapshot_view(
    raw: &Value,
    control_plane_version: Option<&str>,
) -> Result<Value, GeminiError> {
    let proto = || failure("gemini_maintenance_protocol_error");
    let r = Some(raw);
    let service = js::prop(r, "service");
    let releases = js::prop(r, "releases");
    let checks = js::prop(r, "checks");
    if !js::is_true(js::prop(r, "available"))
        || js::bool_of(js::prop(service, "installed")).is_none()
        || js::bool_of(js::prop(service, "active")).is_none()
        || !js::truthy_opt(js::prop(r, "payload"))
        || !matches!(releases, Some(Value::Array(_)))
        || !matches!(checks, Some(Value::Array(_)))
        || !js::truthy_opt(js::prop(r, "rollback"))
    {
        return Err(proto());
    }
    let releases = releases
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let checks_raw = checks
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if releases.len() > 64 || checks_raw.len() > 64 {
        return Err(proto());
    }
    let job_raw = js::prop(r, "job");
    let job = if js::present(job_raw) {
        let id = label(js::prop(job_raw, "id"));
        let action = js::str_of(js::prop(job_raw, "action")).filter(|a| ACTIONS.contains(a));
        let status = js::str_of(js::prop(job_raw, "status"))
            .filter(|s| matches!(*s, "running" | "completed" | "failed"));
        let phase = label(js::prop(job_raw, "phase"));
        let started = timestamp(js::prop(job_raw, "started_at"));
        if id.is_null()
            || action.is_none()
            || status.is_none()
            || phase.is_null()
            || started.is_null()
        {
            return Err(proto());
        }
        let mut j = Map::new();
        j.insert("id".into(), id);
        j.insert("action".into(), Value::from(action.unwrap_or_default()));
        j.insert("status".into(), Value::from(status.unwrap_or_default()));
        j.insert("phase".into(), phase);
        j.insert(
            "error_code".into(),
            code_of(js::prop(job_raw, "error_code")),
        );
        j.insert("started_at".into(), started);
        j.insert(
            "finished_at".into(),
            timestamp(js::prop(job_raw, "finished_at")),
        );
        Value::Object(j)
    } else {
        Value::Null
    };
    let mut out = Map::new();
    out.insert("available".into(), Value::Bool(true));
    let install_dir = js::str_of(js::prop(r, "install_dir")).filter(|d| {
        let rest = d.strip_prefix('/').unwrap_or("");
        d.starts_with('/')
            && (1..=240).contains(&rest.len())
            && rest
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'/' | b'-'))
    });
    out.insert(
        "install_dir".into(),
        install_dir.map_or(Value::Null, Value::from),
    );
    let mut svc = Map::new();
    svc.insert(
        "installed".into(),
        service
            .and_then(|s| s.get("installed"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    svc.insert(
        "active".into(),
        service
            .and_then(|s| s.get("active"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert("service".into(), Value::Object(svc));
    let payload = js::prop(r, "payload");
    let mut p = Map::new();
    let state = label(js::prop(payload, "state"));
    p.insert(
        "state".into(),
        if state.is_null() {
            Value::from("unknown")
        } else {
            state
        },
    );
    p.insert("version".into(), label(js::prop(payload, "version")));
    p.insert(
        "cli_version".into(),
        label(js::prop(payload, "cli_version")),
    );
    p.insert(
        "activation_required".into(),
        Value::Bool(js::is_true(js::prop(payload, "activation_required"))),
    );
    p.insert("issue".into(), code_of(js::prop(payload, "issue")));
    out.insert("payload".into(), Value::Object(p));
    let mut rel_out = Vec::new();
    for release in &releases {
        if release.is_null() {
            return Err(type_error());
        }
        let rr = Some(release);
        let (id, version, cli) = (
            label(js::prop(rr, "id")),
            label(js::prop(rr, "version")),
            label(js::prop(rr, "cli_version")),
        );
        if id.is_null() || version.is_null() || cli.is_null() {
            return Err(proto());
        }
        let mut m = Map::new();
        m.insert("id".into(), id);
        m.insert("version".into(), version);
        m.insert("cli_version".into(), cli);
        m.insert(
            "installed".into(),
            Value::Bool(js::is_true(js::prop(rr, "installed"))),
        );
        m.insert(
            "compatible".into(),
            Value::Bool(js::is_true(js::prop(rr, "compatible"))),
        );
        rel_out.push(Value::Object(m));
    }
    out.insert("releases".into(), Value::Array(rel_out));
    let rollback = js::prop(r, "rollback");
    let mut rb = Map::new();
    rb.insert(
        "available".into(),
        Value::Bool(js::is_true(js::prop(rollback, "available"))),
    );
    rb.insert("version".into(), label(js::prop(rollback, "version")));
    out.insert("rollback".into(), Value::Object(rb));

    let mut mapped: Vec<(String, String, Value)> = Vec::new();
    for check in &checks_raw {
        if check.is_null() {
            return Err(type_error());
        }
        let cr = Some(check);
        let id = js::str_of(js::prop(cr, "id")).filter(|s| label_ok(s));
        let state =
            js::str_of(js::prop(cr, "state")).filter(|s| matches!(*s, "pass" | "fail" | "warning"));
        let (Some(id), Some(state)) = (id, state) else {
            return Err(proto());
        };
        mapped.push((
            id.to_owned(),
            state.to_owned(),
            code_of(js::prop(cr, "code")),
        ));
    }
    let host_ver = normalize_release_version(js::prop(r, "host_bundle_version"));
    let raw_control = normalize_release_version(js::prop(r, "control_plane_version"));
    let effective_control = control_plane_version
        .and_then(|v| normalize_release_version(Some(&Value::from(v))))
        .or_else(|| raw_control.clone());
    // The host compares its bundle with its own VERSION file and cannot know what this control
    // plane needs, so its verdict is always replaced.
    let verdict = host_bundle_verdict(
        js::prop(r, "host_bundle_version"),
        MIN_HOST_BUNDLE_VERSION,
        LATEST_HOST_BUNDLE_CHANGE,
    );
    let next = (
        "host_bundle".to_owned(),
        if verdict == Some(HOST_BUNDLE_OUTDATED) {
            "warning"
        } else {
            "pass"
        }
        .to_owned(),
        verdict.map_or(Value::Null, Value::from),
    );
    match mapped.iter_mut().find(|(id, _, _)| id == "host_bundle") {
        Some(check) => *check = next,
        None => mapped.push(next),
    }
    out.insert(
        "checks".into(),
        Value::Array(
            mapped
                .into_iter()
                .map(|(id, state, code)| {
                    let mut m = Map::new();
                    m.insert("id".into(), Value::from(id));
                    m.insert("state".into(), Value::from(state));
                    m.insert("code".into(), code);
                    Value::Object(m)
                })
                .collect(),
        ),
    );
    out.insert("job".into(), job);
    if js::is_true(js::prop(r, "supports_remote_releases")) {
        out.insert("supports_remote_releases".into(), Value::Bool(true));
    }
    // Absent = the host daemon has no `sync_host` action.
    if let Some(sync) = js::prop(r, "host_sync").filter(|v| v.is_object()) {
        out.insert("host_sync".into(), host_sync_view(sync));
    }
    let legacy = host_ver.is_none() && effective_control.is_some();
    if let Some(hv) = &host_ver {
        out.insert("host_bundle_version".into(), Value::from(hv.as_str()));
    } else if legacy {
        out.insert("host_bundle_version".into(), Value::Null);
    }
    if host_ver.is_some() || raw_control.is_some() || legacy {
        out.insert(
            "control_plane_version".into(),
            effective_control.map_or(Value::Null, Value::from),
        );
    }
    Ok(Value::Object(out))
}

/// The host's own account of its last sync, reduced to known shapes.
fn host_sync_view(sync: &Value) -> Value {
    let last = js::prop(Some(sync), "last").filter(|v| v.is_object());
    let number = |name| {
        js::prop(last, name)
            .and_then(Value::as_u64)
            .map_or(Value::Null, Value::from)
    };
    let last_view = last.map_or(Value::Null, |_| {
        serde_json::json!({
            "version": label(js::prop(last, "version")),
            "stage": label(js::prop(last, "stage")),
            "status": label(js::prop(last, "status")),
            "error_code": code_of(js::prop(last, "error_code")),
            "phase": label(js::prop(last, "phase")),
            "attempts": number("attempts"),
            "age_seconds": number("age_seconds"),
        })
    });
    serde_json::json!({
        "blocked": code_of(js::prop(Some(sync), "blocked")),
        "runtime": label(js::prop(Some(sync), "runtime")),
        "last": last_view,
    })
}

/// The panel answer of the maintenance endpoints: status + JSON body (+ `Cache-Control:
/// no-store`, always set by the handler).
#[derive(Clone, Debug, PartialEq)]
pub struct PanelAnswer {
    pub status: u16,
    pub body: Value,
}

pub(super) fn ok(data: Value) -> PanelAnswer {
    let mut m = Map::new();
    m.insert("ok".into(), Value::Bool(true));
    m.insert("data".into(), data);
    PanelAnswer {
        status: 200,
        body: Value::Object(m),
    }
}

fn fail(status: u16, code: &str) -> PanelAnswer {
    let mut e = Map::new();
    e.insert("code".into(), Value::from(code));
    e.insert("message".into(), Value::from(code));
    let mut m = Map::new();
    m.insert("ok".into(), Value::Bool(false));
    m.insert("error".into(), Value::Object(e));
    PanelAnswer {
        status,
        body: Value::Object(m),
    }
}

/// A failed socket call as the panel sees it.
pub(super) fn error_answer(error: &GeminiError) -> PanelAnswer {
    let code = Value::from(error.code.as_str());
    let code =
        super::host::sanitize_gemini_code(Some(&code)).unwrap_or("gemini_maintenance_failed");
    let status = match error.status {
        Some(413) => 413,
        Some(s @ (400 | 403 | 409)) => s,
        _ => 503,
    };
    fail(status, code)
}

/// On the "maintenance service unreachable" status answer only, add `host_installed`:
/// `install.sh` creates `share/gemini` when it sets the Google host up. `false` = plainly
/// absent; `null` = it could not be read, so nobody knows.
pub fn note_host_installed(body: &mut Value, install_dir: &std::path::Path) {
    let Some(data) = body.get_mut("data").and_then(Value::as_object_mut) else {
        return;
    };
    if data.get("code").and_then(Value::as_str) != Some("gemini_maintenance_unavailable") {
        return;
    }
    let installed = match std::fs::metadata(install_dir.join("share").join("gemini")) {
        Ok(meta) => Value::from(meta.is_dir()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Bool(false),
        Err(_) => Value::Null,
    };
    data.insert("host_installed".into(), installed);
}

/// Jobs that let the host maintenance bundle fetch or swap the CRAGGemini payload and its `agy`.
/// An older bundle runs older pairing rules (pre-2.0.232 bundles ignore the payload's
/// `min_agy_version`), so these jobs need a bundle of at least [`MIN_HOST_BUNDLE_VERSION`].
const PAYLOAD_ACTIONS: &[&str] = &["install", "repair", "update_cli", "update_native"];

/// Oldest host bundle that can still swap the payload and `agy` for this control plane. Raise it
/// when an older bundle would do that wrongly or fail, e.g. a new `kin-egress` pin.
/// `test/unit/gemini-host-bundle-compat.test.mjs` fails when the bundled files change and neither
/// version was handled.
pub(super) const MIN_HOST_BUNDLE_VERSION: &str = "2.0.284";
/// Release that last changed any file of the host bundle. An older bundle that still meets the
/// minimum keeps working and is synced on its own when it can be ([`super::host_sync`]).
pub(super) const LATEST_HOST_BUNDLE_CHANGE: &str = "2.0.287";

pub(super) const HOST_BUNDLE_OUTDATED: &str = "gemini_host_bundle_outdated";
const HOST_BUNDLE_UPDATE_AVAILABLE: &str = "gemini_host_bundle_update_available";

/// What to say about the bundle version a host reports: `HOST_BUNDLE_OUTDATED` (below `minimum`,
/// or no version) refuses payload jobs, `HOST_BUNDLE_UPDATE_AVAILABLE` is only a hint.
pub(super) fn host_bundle_verdict(
    reported: Option<&Value>,
    minimum: &str,
    latest: &str,
) -> Option<&'static str> {
    let Some(host) = normalize_release_version(reported) else {
        return Some(HOST_BUNDLE_OUTDATED);
    };
    let older_than =
        |other: &str| compare_release_version(&host, other) == Some(std::cmp::Ordering::Less);
    if older_than(minimum) {
        Some(HOST_BUNDLE_OUTDATED)
    } else if older_than(latest) {
        Some(HOST_BUNDLE_UPDATE_AVAILABLE)
    } else {
        None
    }
}

/// `{action, release_id?, force?}` with only those keys, a known action, a label release id and
/// a boolean `force`, which `diagnose` cannot set (the host's `FORCE_ACTIONS`).
pub fn valid_job_request(body: &Value) -> bool {
    let Value::Object(m) = body else { return false };
    if m.keys()
        .any(|k| !matches!(k.as_str(), "action" | "release_id" | "force"))
    {
        return false;
    }
    let Some(action) = js::str_of(m.get("action")).filter(|a| ACTIONS.contains(a)) else {
        return false;
    };
    match m.get("force") {
        None | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) if action != "diagnose" => {}
        _ => return false,
    }
    match m.get("release_id") {
        None => true,
        Some(v) => js::str_of(Some(v)).is_some_and(label_ok),
    }
}

/// `createGeminiMaintenanceHandler` (maintenance.mjs:221) minus HTTP plumbing. `body` is the
/// already-read request JSON for `POST .../jobs` (or the read error). `call` performs the
/// socket call ([`MaintenanceClient::call`] in production).
pub async fn handle<F, Fut>(
    method: &str,
    pathname: &str,
    body: Option<Result<Value, GeminiError>>,
    control_plane_version: Option<&str>,
    call: F,
) -> PanelAnswer
where
    F: Fn(MaintenanceOp, Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value, GeminiError>>,
{
    let status_request = method == "GET" && pathname == MAINTENANCE_ROOT;
    let result: Result<PanelAnswer, GeminiError> = async {
        if status_request {
            let raw = call(MaintenanceOp::Status, Value::Object(Map::new())).await?;
            return Ok(ok(snapshot_view(&raw, control_plane_version)?));
        }
        if pathname != format!("{MAINTENANCE_ROOT}/jobs") {
            return Ok(fail(404, "not_found"));
        }
        if method != "POST" {
            return Ok(fail(405, "method_not_allowed"));
        }
        let body = body.unwrap_or(Ok(Value::Null))?;
        if !valid_job_request(&body) {
            return Ok(fail(400, "gemini_maintenance_invalid_request"));
        }
        if js::str_of(body.get("action")).is_some_and(|a| PAYLOAD_ACTIONS.contains(&a)) {
            let status = call(MaintenanceOp::Status, Value::Object(Map::new())).await?;
            let verdict = host_bundle_verdict(
                status.get("host_bundle_version"),
                MIN_HOST_BUNDLE_VERSION,
                LATEST_HOST_BUNDLE_CHANGE,
            );
            if verdict == Some(HOST_BUNDLE_OUTDATED) {
                return Ok(fail(409, HOST_BUNDLE_OUTDATED));
            }
        }
        let raw = call(MaintenanceOp::Jobs, body).await?;
        Ok(ok(snapshot_view(&raw, control_plane_version)?))
    }
    .await;
    match result {
        Ok(answer) => answer,
        Err(error) => {
            let code = super::host::sanitize_gemini_code(Some(&Value::from(error.code.as_str())))
                .unwrap_or("gemini_maintenance_failed")
                .to_owned();
            if status_request
                && matches!(
                    code.as_str(),
                    "gemini_maintenance_unavailable"
                        | "gemini_maintenance_denied"
                        | "gemini_maintenance_timeout"
                        | "gemini_maintenance_transport_error"
                        | "gemini_maintenance_unsupported_platform"
                        | "gemini_maintenance_invalid_socket"
                )
            {
                let mut m = Map::new();
                m.insert("available".into(), Value::Bool(false));
                m.insert(
                    "bootstrap_required".into(),
                    Value::Bool(code == "gemini_maintenance_unavailable"),
                );
                m.insert("code".into(), Value::from(code));
                return ok(Value::Object(m));
            }
            error_answer(&error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    // The host daemon's `control_plane_version` is the host's own VERSION file; it can lag
    // behind (or be missing from) the running image.
    fn snapshot(host_bundle_version: Option<&str>, host_control: Option<&str>) -> Value {
        let mut raw = json!({
            "available": true,
            "service": {"installed": true, "active": true},
            "payload": {"state": "installed"},
            "releases": [],
            "checks": [],
            "rollback": {"available": false},
        });
        if let Some(v) = host_bundle_version {
            raw["host_bundle_version"] = Value::from(v);
        }
        if let Some(v) = host_control {
            raw["control_plane_version"] = Value::from(v);
        }
        raw
    }

    async fn request(
        method: &str,
        path: &str,
        body: Option<Value>,
        host: (Option<&str>, Option<&str>),
    ) -> (PanelAnswer, Vec<MaintenanceOp>) {
        let ops = Mutex::new(Vec::new());
        let answer = handle(method, path, body.map(Ok), Some("2.0.290"), |op, _body| {
            ops.lock().unwrap().push(op);
            let raw = snapshot(host.0, host.1);
            async move { Ok(raw) }
        })
        .await;
        (answer, ops.into_inner().unwrap())
    }

    async fn submit(action: &str, host: (Option<&str>, Option<&str>)) -> (u16, Vec<MaintenanceOp>) {
        let jobs = format!("{MAINTENANCE_ROOT}/jobs");
        let (answer, ops) = request("POST", &jobs, Some(json!({"action": action})), host).await;
        (answer.status, ops)
    }

    // #4773: an older host bundle swapped CRAGGemini 0.6.52 in but kept agy 1.5.27.
    // #4964: a newer control plane alone must not refuse a bundle that still works.
    #[tokio::test]
    async fn payload_jobs_need_a_host_bundle_of_the_minimum_version() {
        let outdated = json!([{"id": "host_bundle", "state": "warning", "code": "gemini_host_bundle_outdated"}]);
        for host in [
            (Some("2.0.283"), Some("2.0.290")),
            // Image-only upgrade: the host VERSION still says 2.0.283 too.
            (Some("2.0.283"), Some("2.0.283")),
            // Host daemon too old to report any version.
            (None, None),
        ] {
            let (status, ops) = submit("update_native", host).await;
            assert_eq!(status, 409, "host {host:?}");
            assert_eq!(
                ops,
                vec![MaintenanceOp::Status],
                "no job may reach an outdated bundle"
            );
            // GET must flag the same host and name the release to sync to.
            let (answer, _) = request("GET", MAINTENANCE_ROOT, None, host).await;
            let data = &answer.body["data"];
            assert_eq!(data["control_plane_version"], "2.0.290");
            assert_eq!(data["host_bundle_version"], json!(host.0));
            assert_eq!(data["checks"], outdated);
        }
        let (status, ops) = submit("rollback", (Some("2.0.283"), None)).await;
        assert_eq!(status, 200);
        assert_eq!(ops, vec![MaintenanceOp::Jobs]);

        let (status, ops) = submit("update_native", (Some("2.0.284"), Some("2.0.290"))).await;
        assert_eq!(status, 200);
        assert_eq!(ops, vec![MaintenanceOp::Status, MaintenanceOp::Jobs]);
        // The host compares with its own VERSION, so the newer control plane exposes an update hint.
        let mut raw = snapshot(Some("2.0.284"), Some("2.0.290"));
        raw["checks"] = outdated.clone();
        assert_eq!(
            snapshot_view(&raw, Some("2.0.290")).unwrap()["checks"],
            json!([{"id": "host_bundle", "state": "pass", "code": HOST_BUNDLE_UPDATE_AVAILABLE}])
        );
        // Between the two versions a bundle still works and only a hint is shown.
        let reported = Value::from("2.0.284");
        assert_eq!(
            host_bundle_verdict(Some(&reported), "2.0.284", "2.0.285"),
            Some(HOST_BUNDLE_UPDATE_AVAILABLE)
        );
        let mut raw_latest = snapshot(
            Some(LATEST_HOST_BUNDLE_CHANGE),
            Some(LATEST_HOST_BUNDLE_CHANGE),
        );
        raw_latest["checks"] = outdated;
        assert_eq!(
            snapshot_view(&raw_latest, Some(LATEST_HOST_BUNDLE_CHANGE)).unwrap()["checks"],
            json!([{"id": "host_bundle", "state": "pass", "code": null}])
        );
        let current = snapshot(Some(LATEST_HOST_BUNDLE_CHANGE), None);
        assert_eq!(
            snapshot_view(&current, Some("2.0.999")).unwrap()["checks"],
            json!([{"id": "host_bundle", "state": "pass", "code": null}])
        );
    }

    #[tokio::test]
    async fn force_jobs_reach_the_host_unchanged_and_bad_requests_do_not() {
        async fn post(body: &Value, host: &str) -> (u16, Vec<(MaintenanceOp, Value)>) {
            let calls = Mutex::new(Vec::new());
            let jobs = format!("{MAINTENANCE_ROOT}/jobs");
            let answer = handle(
                "POST",
                &jobs,
                Some(Ok(body.clone())),
                Some("2.0.238"),
                |op, sent| {
                    calls.lock().unwrap().push((op, sent));
                    let raw = snapshot(Some(host), None);
                    async move { Ok(raw) }
                },
            )
            .await;
            (answer.status, calls.into_inner().unwrap())
        }
        let status = (MaintenanceOp::Status, json!({}));

        let forced = json!({"action": "update_native", "release_id": "r1", "force": true});
        let (code, calls) = post(&forced, "2.0.999").await;
        assert_eq!(code, 200);
        assert_eq!(
            calls,
            vec![status.clone(), (MaintenanceOp::Jobs, forced.clone())]
        );
        // Forcing does not get past the host bundle version check.
        let (code, calls) = post(&forced, "2.0.231").await;
        assert_eq!(code, 409);
        assert_eq!(calls, vec![status]);

        for body in [
            json!({"action": "rollback", "force": "true"}),
            json!({"action": "rollback", "force": 1}),
            json!({"action": "rollback", "force": null}),
            json!({"action": "diagnose", "force": true}),
            json!({"action": "rollback", "extra": true}),
        ] {
            let (code, calls) = post(&body, "2.0.999").await;
            assert_eq!(code, 400, "{body}");
            assert!(calls.is_empty(), "{body}");
        }
    }
}
