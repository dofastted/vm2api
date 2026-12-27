//! Panel OAuth operations run inside the gateway. Only RefreshCoordinator may start an exchange.

mod credential;
mod exchange;
mod transport;

use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::credfile;
use crate::js;
use crate::mode::CodedError;
use tokio::time::Instant;
use transport::Client;

pub const DEFAULT_TIMEOUT_MS: u64 = 45_000;
/// Single push attempt timeout (`kin-slot-agent` / SFTP projection); strictly bounded so
/// refresh + publish never breaches `refresh::HOST_LOCK_TIMEOUT` (60 s).
pub const DEFAULT_PUBLISH_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
/// Delay between bounded publish retries inside the refresh lock.
pub const DEFAULT_PUBLISH_RETRY_DELAY: Duration = Duration::from_millis(200);
/// Total publish budget inside the 60 s host lock (`45s worker + 12s publish + 3s margin = 60s`).
pub const DEFAULT_PUBLISH_BUDGET: Duration = Duration::from_secs(12);
/// Safety headroom kept inside `HOST_LOCK_TIMEOUT` so a waiter never hits `oauth_refresh_lock_busy`.
pub const REFRESH_LOCK_SAFETY_MARGIN: Duration = Duration::from_secs(3);
pub const CURRENT_OAUTH_CLI_VERSION: &str = "2.1.354";

#[cfg(test)]
mod tests;

/// The operations the panel may ask the worker for (`OPS`). `session-code` is the slot-side browser stage and
/// is never run from the control plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkerOp {
    Refresh,
    Usage,
    Profile,
    Models,
    ResetStatus,
    ResetRedeem,
    GuardProbe,
}

impl WorkerOp {
    pub fn as_str(self) -> &'static str {
        match self {
            WorkerOp::Refresh => "refresh",
            WorkerOp::Usage => "usage",
            WorkerOp::Profile => "profile",
            WorkerOp::Models => "models",
            WorkerOp::ResetStatus => "reset-status",
            WorkerOp::ResetRedeem => "reset-redeem",
            WorkerOp::GuardProbe => "guard-probe",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "refresh" => WorkerOp::Refresh,
            "usage" => WorkerOp::Usage,
            "profile" => WorkerOp::Profile,
            "models" => WorkerOp::Models,
            "reset-status" => WorkerOp::ResetStatus,
            "reset-redeem" => WorkerOp::ResetRedeem,
            "guard-probe" => WorkerOp::GuardProbe,
            _ => return None,
        })
    }
}

/// The slot's exit as the slot package sees it; the decision of `resolvePanelOauthEgress`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressView {
    /// Caller passed `proxyUrl` explicitly (`''` = transparent, the slot's local default route).
    Explicit(String),
    /// `proxyBlockedReason(vm.proxy)` (e.g. `ipv6_disabled`).
    Blocked(String),
    /// Bound to local egress: `hostProxyUrlForVm` result (`Ok("")` = transparent) or its error message.
    Local(Result<String, String>),
    /// Bound SOCKS5/HTTP exit (`hostProxyUrlForVm`), non-empty.
    Bound(String),
    /// No exit: fail closed.
    Unbound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OauthEgress {
    pub egress_mode: &'static str,
    pub proxy_url: String,
    pub proxy_required: bool,
}

/// `resolvePanelOauthEgress`: strictly fail-closed, an unbound or blocked exit never falls back to direct.
pub fn resolve_panel_oauth_egress(view: &EgressView) -> Result<OauthEgress, CodedError> {
    let socks = |url: &str| OauthEgress {
        egress_mode: "socks",
        proxy_url: url.to_string(),
        proxy_required: true,
    };
    let transparent = || OauthEgress {
        egress_mode: "transparent",
        proxy_url: String::new(),
        proxy_required: false,
    };
    match view {
        EgressView::Explicit(url) => {
            let explicit = url.trim();
            Ok(if explicit.is_empty() {
                transparent()
            } else {
                socks(explicit)
            })
        }
        EgressView::Blocked(reason) => Err(CodedError::new(
            "proxy_required",
            &format!("slot proxy is blocked ({reason})"),
        )),
        EgressView::Local(Ok(url)) if !url.is_empty() => Ok(socks(url)),
        EgressView::Local(Ok(_)) => Ok(transparent()),
        EgressView::Local(Err(message)) => Err(CodedError::new(
            "proxy_required",
            if message.is_empty() {
                "node local egress is unavailable"
            } else {
                message
            },
        )),
        EgressView::Bound(url) if !url.is_empty() => Ok(socks(url)),
        EgressView::Bound(_) | EgressView::Unbound => {
            Err(CodedError::new("proxy_required", "slot SOCKS5 is required"))
        }
    }
}

static STALE_CLI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)2\.1\.(?:293|296|303|321|337|348)(?-u:\b)").expect("regex")
});

/// `normalizePanelCliVersion`.
pub fn normalize_panel_cli_version(raw: Option<&Value>) -> String {
    let version = js::str_or_empty(raw).trim().to_string();
    if version.is_empty() || STALE_CLI.is_match(&version) {
        CURRENT_OAUTH_CLI_VERSION.to_string()
    } else {
        version
    }
}

/// `normalizePanelOauthUserAgent`.
pub fn normalize_panel_oauth_user_agent(raw: Option<&Value>) -> String {
    let ua = js::str_or_empty(raw).trim().to_string();
    STALE_CLI
        .replace_all(&ua, CURRENT_OAUTH_CLI_VERSION)
        .into_owned()
}

/// `readExistingWorkerConfig(slotDir)`: `run/worker.json`, no symlinks anywhere.
pub fn read_existing_worker_config(slot_dir: &Path) -> Option<Map<String, Value>> {
    let run_dir = slot_dir.join("run");
    let st = fs::symlink_metadata(&run_dir).ok()?;
    if st.file_type().is_symlink() || !st.is_dir() {
        return None;
    }
    let path = run_dir.join("worker.json");
    let st = fs::symlink_metadata(&path).ok()?;
    if st.file_type().is_symlink() || !st.is_file() {
        return None;
    }
    let mut f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut raw = String::new();
    std::io::Read::read_to_string(&mut f, &mut raw).ok()?;
    match serde_json::from_str::<Value>(&raw).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// Node `path.resolve(p)`: absolute against the cwd, `.`/`..` folded lexically.
pub fn path_resolve(p: &Path) -> PathBuf {
    let base = if p.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().unwrap_or_default()
    };
    let mut out = PathBuf::from("/");
    for c in base.components().chain(p.components()) {
        match c {
            Component::RootDir | Component::Prefix(_) | Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

/// What one OAuth worker call runs against.
#[derive(Debug, Clone)]
pub struct WorkerTarget {
    /// `exec.vmId` (trimmed by the builder).
    pub vm_id: String,
    /// `vms/<id>/cli-home`; `None` only for `guard-probe`.
    pub home_dir: Option<PathBuf>,
    pub egress: EgressView,
}

/// `failure(code, message)`: the transport-error answer shape.
pub fn failure(code: &str, message: Option<&str>) -> Value {
    let mut error = Map::new();
    error.insert("code".into(), json!(code));
    if let Some(m) = message {
        error.insert("message".into(), json!(m));
    }
    json!({
        "ok": false,
        "status": 0,
        "body": { "error": Value::Object(error) },
        "headers": {},
        "via": "panel-worker",
        "transportError": true,
    })
}

/// One `oauth_attempt` notification to the slot kernel's telemetry (`kind: oauth`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptEvent {
    pub event_id: String,
    pub attempt_id: String,
    /// `refresh` (gateway) or `session_key` / `authorization_code` (kin-oauth-auth in the slot).
    pub operation: String,
    pub phase: String,
    pub error_code: Option<String>,
}

impl AttemptEvent {
    /// The notification body Node posts (`postRustKernelTelemetryEvent`).
    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("event_id".into(), json!(self.event_id));
        m.insert("kind".into(), json!("oauth"));
        m.insert("attempt_id".into(), json!(self.attempt_id));
        m.insert("operation".into(), json!(self.operation));
        m.insert("phase".into(), json!(self.phase));
        if let Some(c) = &self.error_code {
            m.insert("error_code".into(), json!(c));
        }
        Value::Object(m)
    }
}

/// Where refresh attempt events go (the slot kernel's `/internal/telemetry`); `false` = not recorded.
#[async_trait::async_trait]
pub trait AttemptTelemetry: Send + Sync {
    async fn post(&self, vm_id: &str, event: &AttemptEvent) -> bool;
}

/// Telemetry sink that records nothing and always succeeds (tests, slots without a kernel).
pub struct NoTelemetry;

#[async_trait::async_trait]
impl AttemptTelemetry for NoTelemetry {
    async fn post(&self, _vm_id: &str, _event: &AttemptEvent) -> bool {
        true
    }
}

/// After a rotated credential is sealed: mirror metadata to vm.json and project it down to the slot
/// (`mirrorWorkerCredentialsToVm` + `slotHost(vm).syncCredentials`). Implemented by the slot actor.
#[async_trait::async_trait]
pub trait RefreshPublisher: Send + Sync {
    /// Optional control-plane update after a successful rotation, separate from credential sync.
    fn publish_subscription(&self, _vm_id: &str, _profile: &Value) {}

    /// Only an actual exchange proves the grant live. A publication retry may replay an old file.
    async fn after_refresh(
        &self,
        vm_id: &str,
        slot_dir: &Path,
        refreshed: bool,
    ) -> Result<(), String>;
}

pub struct NoPublish;

#[async_trait::async_trait]
impl RefreshPublisher for NoPublish {
    async fn after_refresh(
        &self,
        _vm_id: &str,
        _slot_dir: &Path,
        _refreshed: bool,
    ) -> Result<(), String> {
        Ok(())
    }
}

/// One exchange per guarded call. A dropped or timed-out exchange closes its open attempt.
struct AttemptTracker {
    pending: Option<String>,
    sink: tokio::sync::mpsc::Sender<AttemptEvent>,
}

impl AttemptTracker {
    fn start(&mut self, id: String) {
        self.post(&id, "start", None);
        self.pending = Some(id);
    }

    fn finish(&mut self, error: Option<&str>) {
        if let Some(id) = self.pending.take() {
            self.post(
                &id,
                if error.is_some() {
                    "failure"
                } else {
                    "success"
                },
                error,
            );
        }
    }

    fn close_unfinished(&mut self) {
        self.finish(Some("refresh_outcome_unknown"));
    }

    fn post(&self, id: &str, phase: &str, error: Option<&str>) {
        // Exactly two events fit, even if the telemetry sink has not been polled yet.
        let _ = self.sink.try_send(AttemptEvent {
            event_id: uuid::Uuid::new_v4().to_string(),
            attempt_id: id.to_owned(),
            operation: "refresh".into(),
            phase: phase.into(),
            error_code: error.map(str::to_owned),
        });
    }
}

#[derive(Debug, Clone, Default)]
pub struct WorkerCall {
    /// `reset-redeem`: `{organization_uuid, grant_id, request_id}`.
    pub body: Option<Value>,
    pub force: bool,
    pub timeout_ms: Option<u64>,
}

pub struct WorkerExecutor {
    pub telemetry: Arc<dyn AttemptTelemetry>,
    pub publisher: Arc<dyn RefreshPublisher>,
    pub publish_budget: Duration,
    #[cfg(test)]
    test_addr: Option<std::net::SocketAddr>,
}

fn deadline(timeout_ms: Option<u64>) -> Instant {
    let ms = timeout_ms.filter(|t| *t > 0).unwrap_or(DEFAULT_TIMEOUT_MS);
    Instant::now() + Duration::from_millis(ms.min(30_000))
}

fn success(body: Value) -> Value {
    json!({"ok": true, "status": 200, "headers": {}, "via": "panel-worker", "body": body})
}

fn error(code: &str, status: u16) -> Value {
    let message = match code {
        "credential_required" => "credential is required",
        "config_failed" => "worker config failed",
        "invalid_arguments" => "invalid reset redeem request",
        "proxy_required" => "slot SOCKS5 is required",
        "refresh_failed" => "OAuth refresh failed",
        "refresh_outcome_unknown" => {
            "an earlier OAuth refresh has no recorded result; re-authorize the slot"
        }
        "upstream_transport_error" => "upstream transport failed",
        _ => code,
    };
    if status == 0 {
        return failure(code, Some(message));
    }
    json!({"ok":false, "status":status, "headers":{}, "via":"panel-worker",
           "body":{"error":{"code":code,"message":message}}})
}

impl WorkerExecutor {
    pub fn new(_project_root: &Path) -> Self {
        Self {
            telemetry: Arc::new(NoTelemetry),
            publisher: Arc::new(NoPublish),
            publish_budget: DEFAULT_PUBLISH_BUDGET,
            #[cfg(test)]
            test_addr: None,
        }
    }

    /// Retry a failed publication without exchanging the grant again.
    pub async fn publish_sealed(
        &self,
        vm_id: &str,
        home_dir: &Path,
        budget: Option<Duration>,
    ) -> Result<(), String> {
        credfile::seal_worker_credential_file(home_dir).map_err(|e| e.message)?;
        self.publish(
            vm_id,
            home_dir,
            false,
            budget.unwrap_or(self.publish_budget),
        )
        .await
    }

    async fn publish(
        &self,
        vm_id: &str,
        home_dir: &Path,
        refreshed: bool,
        cap: Duration,
    ) -> Result<(), String> {
        let Some(slot_dir) = home_dir.parent() else {
            return Ok(());
        };
        tokio::time::timeout(
            cap,
            self.publisher.after_refresh(vm_id, slot_dir, refreshed),
        )
        .await
        .map_err(|_| format!("credential publish timed out after {}ms", cap.as_millis()))?
    }

    pub async fn run_read_only(
        &self,
        target: &WorkerTarget,
        op: WorkerOp,
        call: &WorkerCall,
    ) -> Value {
        match op {
            WorkerOp::Refresh => {
                return failure(
                    "worker_op_invalid",
                    Some("refresh goes through the refresh coordinator"),
                );
            }
            WorkerOp::GuardProbe => return success(json!({"attempt_guard":true})),
            _ => {}
        }
        let deadline = deadline(call.timeout_ms);
        let client = match Client::new(self, target) {
            Ok(client) => client,
            Err(e) => return e,
        };
        client.query(op, call.body.as_ref(), deadline).await
    }

    pub async fn probe_attempt_guard(&self) -> bool {
        true
    }

    /// The coordinator owns the detached task, slot serializer and host lock.
    pub(crate) async fn run_refresh_guarded(
        &self,
        target: &WorkerTarget,
        force: bool,
        timeout_ms: Option<u64>,
    ) -> Value {
        let deadline = deadline(timeout_ms);
        let vm_id = target.vm_id.trim();
        let client = match Client::new(self, target) {
            Ok(client) => client,
            Err(mut e) => {
                e["attempt_guard"] = json!(true);
                return e;
            }
        };
        let (sink, mut events) = tokio::sync::mpsc::channel::<AttemptEvent>(2);
        let run = async move {
            let mut tracker = AttemptTracker {
                pending: None,
                sink,
            };
            let result = exchange::refresh(&client, force, deadline, &mut tracker).await;
            tracker.close_unfinished();
            result
        };
        let report = async {
            let mut failed = false;
            while let Some(event) = events.recv().await {
                failed |= !matches!(
                    tokio::time::timeout_at(deadline, self.telemetry.post(vm_id, &event)).await,
                    Ok(true)
                );
            }
            failed
        };
        let (mut response, telemetry_error) = tokio::join!(run, report);
        if response["ok"] == true
            && let Some(home) = target.home_dir.as_deref()
        {
            let refreshed = response["body"]["refreshed"] == true;
            if let Err(e) = credfile::seal_worker_credential_file(home) {
                response = failure(
                    "credential_sync_failed",
                    Some(&js::slice_utf16(&e.message, 300)),
                );
            } else if let Err(e) = self
                .publish(vm_id, home, refreshed, self.publish_budget)
                .await
            {
                response = failure("credential_sync_failed", Some(&js::slice_utf16(&e, 300)));
                response["sealed"] = json!(true);
                response["publish_failed"] = json!(true);
            }
        }
        if telemetry_error {
            response["telemetry_error"] = json!("oauth_telemetry_unavailable");
        }
        response["attempt_guard"] = json!(true);
        response
    }
}
