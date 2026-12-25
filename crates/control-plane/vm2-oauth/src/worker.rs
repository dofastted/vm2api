//! `kin-worker oauth <op>` executor (control-plane `bin/kin-worker`).
//!
//! Ports transport/slot-oauth.mjs: `resolvePanelOauthEgress` (:200), `buildPanelOauthConfig` (:259),
//! `normalizePanelCliVersion`/`normalizePanelOauthUserAgent` (:241-257), `readExistingWorkerConfig` (:168),
//! `runPanelOauthProcess` (:386) and the response mapping (:512-558).
//!
//! Byte-for-byte the same argv, stdin and config JSON as Node (tests/golden/worker.json). Deliberate changes,
//! all listed in DIFFERENCES.md:
//! - the temp config lives in `<project>/data/run/tmp/` (0700 dir, 0600 file), not the system tmp;
//! - (HOTFIX2: same as Node again) a worker that rejects `--attempt-guard` gets the flag-less refresh;
//!   a transport failure of that call is `worker_upgrade_required` and is never retried;
//! - the `KIN_WORKER_TEST_ENDPOINTS` pass-through of `oauth_token_url`/`anthropic_base_url` is not ported.
//!
//! This module never talks to the network: the Go worker does, through the slot's bound exit.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::credfile;
use crate::js;
use crate::mode::CodedError;
use crate::process::{self, Captured};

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

/// The operations the panel may ask the worker for (`OPS`). `session-code` is the slot-side browser stage and
/// is never run from the control plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkerOp {
    Refresh,
    Usage,
    Profile,
    Models,
    CountTokens,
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
            WorkerOp::CountTokens => "count-tokens",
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
            "count-tokens" => WorkerOp::CountTokens,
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

static STALE_CLI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)2\.1\.(?:293|296|303|321|337)(?-u:\b)").expect("regex"));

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

/// `buildPanelOauthConfig`: the exact config object handed to `--config`.
pub fn build_panel_oauth_config(target: &WorkerTarget) -> Result<Value, CodedError> {
    build_panel_oauth_config_with(target, None)
}

/// [`build_panel_oauth_config`] with `credential_path` pointed elsewhere (the identity probe's temp file).
pub fn build_panel_oauth_config_with(
    target: &WorkerTarget,
    credential_override: Option<&Path>,
) -> Result<Value, CodedError> {
    let vm_id = target.vm_id.trim().to_string();
    if let Some(home) = &target.home_dir {
        credfile::assert_safe_slot_credential_paths(home)?;
    }
    let slot_dir = target
        .home_dir
        .as_ref()
        .and_then(|h| h.parent().map(Path::to_path_buf));
    let existing = slot_dir.as_deref().and_then(read_existing_worker_config);
    let egress = resolve_panel_oauth_egress(&target.egress)?;
    let cred_path = match credential_override {
        Some(p) => p.to_path_buf(),
        None => target
            .home_dir
            .as_ref()
            .map(|h| credfile::slot_worker_credential_path(h))
            .unwrap_or_else(|| PathBuf::from("/tmp/kin-panel-missing-credentials.json")),
    };
    let socket_path = match &slot_dir {
        Some(d) => path_resolve(&d.join("run").join("worker.sock")),
        None => PathBuf::from("/tmp/kin-panel-worker.sock"),
    };
    let ex = |k: &str| existing.as_ref().and_then(|m| m.get(k));
    let ua = normalize_panel_oauth_user_agent(ex("oauth_user_agent"));
    let cli_version = normalize_panel_cli_version(ex("cli_version"));
    let skew = js::to_number(ex("refresh_skew_seconds"));
    let vm_id_value = if !vm_id.is_empty() {
        Value::String(vm_id)
    } else if js::truthy(ex("vm_id")) {
        ex("vm_id").cloned().unwrap_or(Value::Null)
    } else {
        Value::String("panel".into())
    };
    let mut config = Map::new();
    config.insert("vm_id".into(), vm_id_value);
    config.insert("socket_path".into(), json!(socket_path.to_string_lossy()));
    config.insert(
        "credential_path".into(),
        json!(path_resolve(&cred_path).to_string_lossy()),
    );
    config.insert("egress_mode".into(), json!(egress.egress_mode));
    config.insert("proxy_url".into(), json!(egress.proxy_url));
    config.insert("proxy_required".into(), json!(egress.proxy_required));
    config.insert(
        "refresh_skew_seconds".into(),
        if skew > 0.0 {
            js::num(skew)
        } else {
            json!(300)
        },
    );
    if !ua.is_empty() {
        config.insert("oauth_user_agent".into(), json!(ua));
    }
    config.insert("cli_version".into(), json!(cli_version));
    Ok(Value::Object(config))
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
    /// `refresh` (kin-worker) or `session_key` / `authorization_code` (kin-oauth-auth in the slot).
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

static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
        .expect("regex")
});
static CODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_]{0,63}$").expect("regex"));

/// The stdout-line half of the attempt bookkeeping (`onStdoutLine`): accepted events in order, each also
/// sent to `sink` the moment it is accepted (Node posts while the worker still runs).
#[derive(Debug, Default)]
pub struct AttemptTracker {
    attempts: Vec<(String, String)>,
    pub events: Vec<AttemptEvent>,
    sink: Option<tokio::sync::mpsc::UnboundedSender<AttemptEvent>>,
}

impl AttemptTracker {
    pub fn with_sink(sink: tokio::sync::mpsc::UnboundedSender<AttemptEvent>) -> Self {
        Self {
            sink: Some(sink),
            ..Default::default()
        }
    }

    pub fn on_line(&mut self, line: &str) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return;
        };
        self.accept(&event);
    }

    fn accept(&mut self, event: &Value) {
        if event.get("type") != Some(&json!("oauth_attempt")) {
            return;
        }
        let id = match event.get("attempt_id") {
            Some(Value::String(s)) if UUID_RE.is_match(s) => s.clone(),
            _ => return,
        };
        let prior = self.attempts.iter().position(|(a, _)| *a == id);
        let phase = js::str_or_empty(event.get("phase"));
        match phase.as_str() {
            "start" => {
                if prior.is_some() || self.attempts.len() >= 64 {
                    return;
                }
                self.attempts.push((id.clone(), "start".into()));
            }
            "success" | "failure" => {
                let Some(i) = prior.filter(|i| self.attempts[*i].1 == "start") else {
                    return;
                };
                self.attempts[i].1 = phase.clone();
            }
            _ => return,
        }
        let error_code = (phase == "failure").then(|| match event.get("error_code") {
            Some(Value::String(c)) if CODE_RE.is_match(c) => c.clone(),
            _ => "refresh_failed".into(),
        });
        let event = AttemptEvent {
            event_id: uuid::Uuid::new_v4().to_string(),
            attempt_id: id,
            operation: "refresh".into(),
            phase,
            error_code,
        };
        if let Some(tx) = &self.sink {
            let _ = tx.send(event.clone());
        }
        self.events.push(event);
    }

    /// Started but never reported back: the worker may or may not have sent the token.
    pub fn close_unfinished(&mut self) {
        let open: Vec<String> = self
            .attempts
            .iter()
            .filter(|(_, p)| p == "start")
            .map(|(a, _)| a.clone())
            .collect();
        for id in open {
            self.accept(&json!({
                "type": "oauth_attempt",
                "attempt_id": id,
                "phase": "failure",
                "error_code": "refresh_outcome_unknown",
            }));
        }
    }
}

/// Inputs of one call (`opts` of `runPanelOauthProcess`).
#[derive(Debug, Clone, Default)]
pub struct WorkerCall {
    /// `count-tokens`: request body; `reset-redeem`: `{organization_uuid, grant_id, request_id}`.
    pub body: Option<Value>,
    /// `count-tokens` only.
    pub headers: Option<Value>,
    pub force: bool,
    pub timeout_ms: Option<u64>,
}

/// Raw process outcome plus the mapped answer (`{ raw, response }`).
#[derive(Debug, Clone)]
pub struct WorkerOutcome {
    pub raw: Option<Captured>,
    pub response: Value,
    pub argv: Vec<String>,
}

/// The control plane's `kin-worker` (`resolvePanelWorkerBin`: `KIN_PANEL_WORKER_BIN`, `KIN_WORKER_BIN`,
/// `<project>/bin/kin-worker`, `/opt/vm2api/bin/kin-worker`).
pub fn resolve_panel_worker_bin(project_root: &Path) -> PathBuf {
    for key in ["KIN_PANEL_WORKER_BIN", "KIN_WORKER_BIN"] {
        if let Ok(v) = std::env::var(key)
            && !v.trim().is_empty()
        {
            return PathBuf::from(v.trim());
        }
    }
    for c in [
        project_root.join("bin").join("kin-worker"),
        PathBuf::from("/opt/vm2api/bin/kin-worker"),
    ] {
        if c.exists() {
            return c;
        }
    }
    let legacy = PathBuf::from("/opt/kin-gateway/bin/kin-worker");
    if legacy.exists() {
        legacy
    } else {
        project_root.join("bin").join("kin-worker")
    }
}

/// A vm id usable inside a file name (`[A-Za-z0-9._-]`, else `slot`).
fn safe_vm_component(vm_id: &str) -> String {
    if !vm_id.is_empty()
        && vm_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && vm_id != "."
        && vm_id != ".."
    {
        vm_id.to_string()
    } else {
        "slot".into()
    }
}

/// Runs `kin-worker oauth <op>` processes. Holds no locks itself: refresh must go through
/// [`crate::refresh::RefreshCoordinator`], which is the only caller allowed to pass [`WorkerOp::Refresh`].
pub struct WorkerExecutor {
    pub bin: PathBuf,
    /// `<project>/data/run/tmp` (created 0700).
    pub tmp_dir: PathBuf,
    pub telemetry: Arc<dyn AttemptTelemetry>,
    pub publisher: Arc<dyn RefreshPublisher>,
    /// Hard total time cap for `publisher.after_refresh` inside the host refresh lock.
    pub publish_budget: Duration,
    /// Extra environment for the child (tests); `None` inherits like Node.
    pub env: Option<Vec<(OsString, OsString)>>,
}

impl WorkerExecutor {
    pub fn new(project_root: &Path) -> Self {
        Self {
            bin: resolve_panel_worker_bin(project_root),
            tmp_dir: project_root.join("data").join("run").join("tmp"),
            telemetry: Arc::new(NoTelemetry),
            publisher: Arc::new(NoPublish),
            publish_budget: DEFAULT_PUBLISH_BUDGET,
            env: None,
        }
    }

    /// Seal an already-written credential file on disk (`0400`, email stripped, `.credentials.json`
    /// symlink) and run [`RefreshPublisher::after_refresh`] bounded by `budget` (default
    /// `self.publish_budget`). Used both right after `kin-worker oauth refresh` and by
    /// [`crate::refresh::RefreshCoordinator`] when retrying a previously failed publish without
    /// re-spawning `kin-worker`.
    pub async fn publish_sealed(
        &self,
        vm_id: &str,
        home_dir: &Path,
        budget: Option<Duration>,
    ) -> Result<(), String> {
        credfile::seal_worker_credential_file(home_dir).map_err(|e| e.message)?;
        let Some(slot_dir) = home_dir.parent() else {
            return Ok(());
        };
        let cap = budget.unwrap_or(self.publish_budget);
        match tokio::time::timeout(cap, self.publisher.after_refresh(vm_id, slot_dir, false)).await
        {
            Ok(res) => res,
            Err(_) => Err(format!(
                "credential publish timed out after {}ms",
                cap.as_millis()
            )),
        }
    }

    fn write_temp_config(&self, vm_id: &str, config: &Value) -> std::io::Result<PathBuf> {
        let mut b = fs::DirBuilder::new();
        b.recursive(true).mode(0o700);
        b.create(&self.tmp_dir)?;
        let safe = safe_vm_component(vm_id);
        let path = self.tmp_dir.join(format!(
            "kin-panel-oauth-{safe}-{}.json",
            uuid::Uuid::new_v4()
        ));
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        f.write_all(format!("{}\n", js::stringify(config)).as_bytes())?;
        Ok(path)
    }

    /// One `bin/kin-worker` run (`runPanelOauthProcess`). `attempt_guard` adds `--attempt-guard`.
    pub(crate) async fn run_process(
        &self,
        target: &WorkerTarget,
        op: WorkerOp,
        call: &WorkerCall,
        attempt_guard: bool,
    ) -> WorkerOutcome {
        self.run_process_inner(target, op, call, attempt_guard, None)
            .await
    }

    async fn run_process_inner(
        &self,
        target: &WorkerTarget,
        op: WorkerOp,
        call: &WorkerCall,
        attempt_guard: bool,
        credential_override: Option<&Path>,
    ) -> WorkerOutcome {
        let vm_id = target.vm_id.trim().to_string();
        let mut tmp_config: Option<PathBuf> = None;
        let mut config_arg = "/dev/null".to_string();
        if op != WorkerOp::GuardProbe {
            let config = match build_panel_oauth_config_with(target, credential_override) {
                Ok(c) => c,
                Err(e) => {
                    let code = if e.code.is_empty() {
                        "proxy_required".to_string()
                    } else {
                        e.code
                    };
                    return WorkerOutcome {
                        raw: None,
                        response: failure(&code, Some(&e.message)),
                        argv: vec![],
                    };
                }
            };
            match self.write_temp_config(&vm_id, &config) {
                Ok(p) => {
                    config_arg = p.to_string_lossy().into_owned();
                    tmp_config = Some(p);
                }
                Err(e) => {
                    return WorkerOutcome {
                        raw: None,
                        response: failure(
                            "worker_exec_failed",
                            Some(&js::slice_utf16(&e.to_string(), 300)),
                        ),
                        argv: vec![],
                    };
                }
            }
        }
        let mut argv = vec![
            "oauth".to_string(),
            op.as_str().to_string(),
            "--config".to_string(),
            config_arg,
        ];
        if call.force {
            argv.push("--force".into());
        }
        if attempt_guard {
            argv.push("--attempt-guard".into());
        }
        let stdin = match op {
            WorkerOp::CountTokens => js::stringify(&json!({
                "body": call.body.clone().filter(|v| js::truthy(Some(v))).unwrap_or_else(|| json!({})),
                "headers": call.headers.clone().filter(|v| js::truthy(Some(v))).unwrap_or_else(|| json!({})),
            })),
            WorkerOp::ResetRedeem => js::stringify(
                &call
                    .body
                    .clone()
                    .filter(|v| js::truthy(Some(v)))
                    .unwrap_or_else(|| json!({})),
            ),
            _ => String::new(),
        };
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<AttemptEvent>();
        let telemetry = Arc::clone(&self.telemetry);
        let poster_vm = vm_id.clone();
        let poster = tokio::spawn(async move {
            let mut failed = false;
            while let Some(event) = ev_rx.recv().await {
                if !telemetry.post(&poster_vm, &event).await {
                    failed = true;
                }
            }
            failed
        });
        let mut tracker = AttemptTracker::with_sink(ev_tx);
        let timeout = Duration::from_millis(
            call.timeout_ms
                .filter(|t| *t > 0)
                .unwrap_or(DEFAULT_TIMEOUT_MS),
        );
        let mut raw = process::run_captured(
            &self.bin,
            &argv,
            stdin.as_bytes(),
            timeout,
            self.env.as_deref(),
            |line| tracker.on_line(line),
        )
        .await;
        if let Some(p) = &tmp_config {
            let _ = fs::remove_file(p);
        }
        tracker.close_unfinished();
        drop(tracker);
        let telemetry_error = poster.await.unwrap_or(true);
        // Node: a spawn failure resolves like an exit with the error text on stderr (→ worker_output_invalid).
        if let Some(e) = raw.spawn_error.take() {
            raw.stderr = e;
        }
        let with_telemetry = |mut v: Value| {
            if telemetry_error && let Some(m) = v.as_object_mut() {
                m.insert(
                    "telemetry_error".into(),
                    json!("oauth_telemetry_unavailable"),
                );
            }
            v
        };
        let failed = |code: &str, message: Option<&str>| with_telemetry(failure(code, message));
        let done = |response: Value, raw: Captured, argv: Vec<String>| WorkerOutcome {
            raw: Some(raw),
            response,
            argv,
        };
        if raw.timed_out {
            return done(failed("worker_timeout", None), raw, argv);
        }
        if raw.output_limit {
            return done(failed("worker_output_limit", None), raw, argv);
        }
        if attempt_guard && is_invalid_arguments(&raw) {
            return done(failed("invalid_arguments", None), raw, argv);
        }
        let payload = match process::last_json_line(&raw.stdout) {
            Some(p @ Value::Object(_)) => p,
            _ => {
                let msg = js::slice_utf16(&raw.stderr, 300);
                return done(failed("worker_output_invalid", Some(&msg)), raw, argv);
            }
        };
        let status = match payload.get("status") {
            Some(Value::Number(n)) if n.as_f64().is_some_and(|f| f.fract() == 0.0) => {
                js::num(n.as_f64().unwrap_or(0.0))
            }
            other => js::num(js::num_or_zero(other)),
        };
        let objectish = |v: Option<&Value>| match v {
            Some(o @ (Value::Object(_) | Value::Array(_))) => o.clone(),
            _ => json!({}),
        };
        let mut response = Map::new();
        response.insert("ok".into(), json!(js::truthy(payload.get("ok"))));
        response.insert("status".into(), status.clone());
        response.insert("body".into(), objectish(payload.get("body")));
        response.insert("headers".into(), objectish(payload.get("headers")));
        response.insert("via".into(), json!("panel-worker"));
        let ok = js::truthy(payload.get("ok"));
        if op == WorkerOp::Refresh && ok {
            if let Some(home) = &target.home_dir {
                if let Err(e) = credfile::seal_worker_credential_file(home) {
                    let r = failed(
                        "credential_sync_failed",
                        Some(&js::slice_utf16(&e.message, 300)),
                    );
                    return done(r, raw, argv);
                }
                if let Some(slot_dir) = home.parent() {
                    let cap = self.publish_budget;
                    let published = match tokio::time::timeout(
                        cap,
                        self.publisher.after_refresh(
                            &vm_id,
                            slot_dir,
                            js::truthy(payload.pointer("/body/refreshed")),
                        ),
                    )
                    .await
                    {
                        Ok(res) => res,
                        Err(_) => Err(format!(
                            "credential publish timed out after {}ms",
                            cap.as_millis()
                        )),
                    };
                    if let Err(e) = published {
                        let mut r =
                            failed("credential_sync_failed", Some(&js::slice_utf16(&e, 300)));
                        if let Some(m) = r.as_object_mut() {
                            m.insert("sealed".into(), json!(true));
                            m.insert("publish_failed".into(), json!(true));
                        }
                        return done(r, raw, argv);
                    }
                }
            }
        }
        if telemetry_error {
            response.insert(
                "telemetry_error".into(),
                json!("oauth_telemetry_unavailable"),
            );
        }
        if status == json!(0) {
            response.insert("transportError".into(), json!(true));
        }
        done(Value::Object(response), raw, argv)
    }

    /// A read-only operation (everything except `refresh`). Callers that need a fresh credential first go
    /// through [`crate::refresh::RefreshCoordinator::run_oauth_op`], which refreshes under the slot lock.
    pub async fn run_read_only(
        &self,
        target: &WorkerTarget,
        op: WorkerOp,
        call: &WorkerCall,
    ) -> Value {
        if op == WorkerOp::Refresh {
            return failure(
                "worker_op_invalid",
                Some("refresh goes through the refresh coordinator"),
            );
        }
        if op != WorkerOp::GuardProbe
            && let Some(home) = &target.home_dir
            && let Err(e) = credfile::assert_safe_slot_credential_paths(home)
        {
            return failure(&e.code, Some(&e.message));
        }
        self.run_process(target, op, call, false).await.response
    }

    /// `probeAttemptGuard`: does this `kin-worker` keep the refresh attempt journal (no token, no network)?
    pub async fn probe_attempt_guard(&self) -> bool {
        let target = WorkerTarget {
            vm_id: String::new(),
            home_dir: None,
            egress: EgressView::Unbound,
        };
        let call = WorkerCall {
            timeout_ms: Some(15_000),
            ..Default::default()
        };
        let r = self
            .run_process(&target, WorkerOp::GuardProbe, &call, false)
            .await
            .response;
        r.get("ok") == Some(&json!(true))
            && js::get(r.get("body"), "attempt_guard") == Some(&json!(true))
    }

    /// `kin-worker oauth profile` for a credential that is not on disk yet (the import identity fill, which
    /// Node did with its own bootstrap fetch — oauth-identity.mjs `fetchOauthBootstrapAccount`). The token goes
    /// into a 0600 temp file under `data/run/tmp/` that `--config`'s `credential_path` points at; the worker only
    /// reads it (non-refresh operations never write credentials) and both files are removed afterwards. Runs
    /// through the slot's exit exactly like every other operation; no refresh is possible on this path.
    pub async fn run_profile_for_credential(
        &self,
        target: &WorkerTarget,
        credential_doc: &Value,
        timeout_ms: Option<u64>,
    ) -> Value {
        if let Some(home) = &target.home_dir
            && let Err(e) = credfile::assert_safe_slot_credential_paths(home)
        {
            return failure(&e.code, Some(&e.message));
        }
        let dir = self.tmp_dir.join(format!(
            "kin-panel-identity-{}-{}",
            safe_vm_component(target.vm_id.trim()),
            uuid::Uuid::new_v4()
        ));
        let file = dir.join("credentials.json");
        let written = (|| {
            let mut b = fs::DirBuilder::new();
            b.recursive(true).mode(0o700);
            b.create(&dir)?;
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&file)?;
            f.write_all(js::stringify_pretty(credential_doc).as_bytes())?;
            f.sync_all()
        })();
        let response = match written {
            Ok(()) => {
                let call = WorkerCall {
                    timeout_ms,
                    ..Default::default()
                };
                self.run_process_inner(
                    target,
                    WorkerOp::Profile,
                    &call,
                    false,
                    Some(&path_resolve(&file)),
                )
                .await
                .response
            }
            Err(e) => failure(
                "worker_exec_failed",
                Some(&js::slice_utf16(&e.to_string(), 300)),
            ),
        };
        let _ = fs::remove_dir_all(&dir);
        response
    }

    /// Guarded refresh only. Crate-private: [`crate::refresh::RefreshCoordinator`] is the single caller.
    pub(crate) async fn run_refresh_guarded(
        &self,
        target: &WorkerTarget,
        force: bool,
        timeout_ms: Option<u64>,
    ) -> Value {
        if let Some(home) = &target.home_dir
            && let Err(e) = credfile::assert_safe_slot_credential_paths(home)
        {
            return failure(&e.code, Some(&e.message));
        }
        let call = WorkerCall {
            force,
            timeout_ms,
            ..Default::default()
        };
        let guarded = self
            .run_process(target, WorkerOp::Refresh, &call, true)
            .await;
        // HOTFIX2 (12-12, production): like Node (slot-oauth.mjs:379-382), an old worker that rejects
        // `--attempt-guard` before touching any token gets the flag-less call. Refusing it parked every
        // production slot at its first refresh (`worker_upgrade_required`) until its access token
        // expired. A transport failure of that unguarded call is still `worker_upgrade_required`
        // (`refresh_error_code_of` / `unguardedTransportFailure`), so a lost answer is never retried.
        let unguarded = guarded.raw.as_ref().is_some_and(is_invalid_arguments);
        let mut response = if unguarded {
            self.run_process(target, WorkerOp::Refresh, &call, false)
                .await
                .response
        } else {
            guarded.response
        };
        if let Some(m) = response.as_object_mut() {
            m.insert("attempt_guard".into(), json!(!unguarded));
        }
        response
    }
}

/// `isInvalidArguments`: the worker rejected the arguments before touching anything.
pub fn is_invalid_arguments(raw: &Captured) -> bool {
    let last = process::last_json_line(&raw.stdout);
    js::get(
        js::get(last.as_ref().and_then(|v| v.get("body")), "error"),
        "code",
    ) == Some(&json!("invalid_arguments"))
}
