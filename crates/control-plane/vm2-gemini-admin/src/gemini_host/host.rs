use super::error::{CancelToken, GeminiError};
use super::host_tables::{is_auth_stage, is_auth_stage_code, is_host_error};
use super::http1::{self, BodyError};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;
use vm2_catalog::gemini_policy::js;

pub const DEFAULT_GEMINI_HOST_SOCKET: &str = "/run/vm2api-gemini/control.sock";
pub const MAX_HOST_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_CONNECT_RETRY_DELAYS_MS: [u64; 4] = [150, 350, 700, 1000];
pub const EARLY_RESPONSE_GRACE: Duration = Duration::from_secs(2);

const FAILURE: &str = "gemini_host_unavailable";
const PROTOCOL_ERROR: &str = "gemini_host_protocol_error";

macro_rules! host_ops {
    ($($variant:ident => $name:literal),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum HostOp { $($variant),* }

        impl HostOp {
            pub const ALL: &'static [HostOp] = &[$(HostOp::$variant),*];

            pub fn name(self) -> &'static str {
                match self { $(HostOp::$variant => $name),* }
            }

            pub fn parse(name: &str) -> Option<Self> {
                match name { $($name => Some(HostOp::$variant),)* _ => None }
            }
        }
    };
}

host_ops! {
    List => "list",
    Redeem => "redeem",
    Get => "get",
    CredentialJson => "credential-json",
    Create => "create",
    AuthorizeRt => "authorize-rt",
    Refresh => "refresh",
    TokenRefresh => "token-refresh",
    Disable => "disable",
    Enable => "enable",
    Delete => "delete",
    TerminalStart => "terminal-start",
    TerminalIo => "terminal-io",
    TerminalStop => "terminal-stop",
    OnboardingGet => "onboarding-get",
    OnboardingReset => "onboarding-reset",
    OnboardingStep => "onboarding-step",
    InstallPayload => "install-payload",
    EnsurePayload => "ensure-payload",
    MaintenanceStatus => "maintenance-status",
    MaintenanceQuiesce => "maintenance-quiesce",
    MaintenanceSandbox => "maintenance-sandbox",
    ProxyProbe => "proxy-probe",
    ProxyBind => "proxy-bind",
    FingerprintReset => "fingerprint-reset",
    TelemetrySet => "telemetry-set",
    ConcurrencySet => "concurrency-set",
    Models => "models",
    UsageProbe => "usage-probe",
    InferTarget => "infer-target",
    Warm => "warm",
    ApplyPolicy => "apply-policy",
    DaemonStatus => "daemon-status",
    DaemonAction => "daemon-action",
    LicenseMachineCode => "license-machine-code",
    LicenseActivate => "license-activate",
    LicenseStatus => "license-status",
    LicenseReleaseCandidate => "license-release-candidate",
    LicenseClear => "license-clear",
    ReapOrphanDirs => "reap_orphan_dirs",
}

impl HostOp {
    pub fn max_request_bytes(self) -> usize {
        match self {
            HostOp::Create
            | HostOp::AuthorizeRt
            | HostOp::ProxyBind
            | HostOp::FingerprintReset
            | HostOp::TelemetrySet => 131_072,
            HostOp::LicenseActivate => 16_384,
            _ => 8_192,
        }
    }

    pub fn requires_root(self) -> bool {
        matches!(
            self,
            HostOp::InstallPayload
                | HostOp::MaintenanceStatus
                | HostOp::MaintenanceQuiesce
                | HostOp::MaintenanceSandbox
        )
    }

    fn panel_timeout_ms(self) -> u64 {
        match self {
            HostOp::Models | HostOp::Refresh => 45_000,
            HostOp::Create | HostOp::Redeem | HostOp::TerminalStart => 60_000,
            // Host caps onboarding turns at 75 s and the request socket at 180 s.
            HostOp::OnboardingStep => 150_000,
            _ => 30_000,
        }
    }
}

fn standalone_timeout_ms(op: &str) -> u64 {
    match op {
        "models" => 40_000,
        "usage-probe" => 25_000,
        "create" | "redeem" | "terminal-start" => 60_000,
        _ => 30_000,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostFlavor {
    #[default]
    Panel,
    Standalone,
}

#[derive(Clone, Debug, Default)]
pub struct HostCallOptions {
    pub cancel: Option<CancelToken>,
    pub timeout_ms: Option<f64>,
    pub connect_retry_delays_ms: Option<Vec<u64>>,
}

pub fn connect_retry_delays_from(raw: Option<&str>) -> Vec<u64> {
    let raw = js::trim(raw.unwrap_or(""));
    if raw.is_empty() {
        return DEFAULT_CONNECT_RETRY_DELAYS_MS.to_vec();
    }
    if raw == "none" {
        return Vec::new();
    }
    let parts: Vec<&str> = raw.split(',').map(js::trim).collect();
    if parts
        .iter()
        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        parts
            .iter()
            .map(|p| p.parse::<u64>().unwrap_or(u64::MAX))
            .collect()
    } else {
        DEFAULT_CONNECT_RETRY_DELAYS_MS.to_vec()
    }
}

fn node_timer_ms(ms: u64) -> u64 {
    if ms > 2_147_483_647 { 1 } else { ms }
}

fn platform_supported() -> bool {
    cfg!(all(target_os = "linux", target_arch = "x86_64"))
}

#[derive(Clone, Debug)]
pub struct HostClient {
    socket_path: PathBuf,
    flavor: HostFlavor,
    retry_delays_ms: Vec<u64>,
    check_platform: bool,
}

impl HostClient {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            flavor: HostFlavor::Panel,
            retry_delays_ms: connect_retry_delays_from(
                std::env::var("KIN_GEMINI_HOST_CONNECT_RETRY_MS")
                    .ok()
                    .as_deref(),
            ),
            check_platform: true,
        }
    }

    pub fn from_env() -> Self {
        let path = std::env::var("KIN_GEMINI_HOST_SOCKET")
            .unwrap_or_else(|_| DEFAULT_GEMINI_HOST_SOCKET.to_owned());
        Self::new(path)
    }

    pub fn with_flavor(mut self, flavor: HostFlavor) -> Self {
        self.flavor = flavor;
        self
    }

    pub fn with_platform_check(mut self, check: bool) -> Self {
        self.check_platform = check;
        self
    }

    pub fn with_retry_delays(mut self, delays_ms: Vec<u64>) -> Self {
        self.retry_delays_ms = delays_ms;
        self
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn flavor(&self) -> HostFlavor {
        self.flavor
    }

    pub async fn call(
        &self,
        op: HostOp,
        payload: &Value,
        opts: &HostCallOptions,
    ) -> Result<Value, GeminiError> {
        self.call_inner(op.name(), Some(op), payload, opts).await
    }

    pub async fn call_named(
        &self,
        op: &str,
        payload: &Value,
        opts: &HostCallOptions,
    ) -> Result<Value, GeminiError> {
        let name = match self.flavor {
            HostFlavor::Standalone => op.trim_start_matches('/'),
            HostFlavor::Panel => op,
        };
        self.precheck()?;
        if name.is_empty() && self.flavor == HostFlavor::Standalone {
            return Err(GeminiError::coded(PROTOCOL_ERROR, 502));
        }
        let parsed = HostOp::parse(name);
        self.call_inner(name, parsed, payload, opts).await
    }

    fn precheck(&self) -> Result<(), GeminiError> {
        if self.check_platform && !platform_supported() {
            return Err(GeminiError::coded("gemini_host_unsupported_platform", 503));
        }
        if !self.socket_path.is_absolute() {
            return Err(GeminiError::coded("gemini_host_invalid_socket", 503));
        }
        Ok(())
    }

    async fn call_inner(
        &self,
        name: &str,
        op: Option<HostOp>,
        payload: &Value,
        opts: &HostCallOptions,
    ) -> Result<Value, GeminiError> {
        self.precheck()?;
        let timeout_ms = match self.flavor {
            HostFlavor::Panel => match (op, opts.timeout_ms) {
                (Some(HostOp::UsageProbe), Some(t)) if t.is_finite() && t > 0.0 => {
                    js::math_round(t).clamp(1_000.0, 120_000.0) as u64
                }
                (Some(op), _) => op.panel_timeout_ms(),
                (None, _) => 30_000,
            },
            HostFlavor::Standalone => match opts.timeout_ms {
                Some(t) if t.is_finite() && t > 0.0 => {
                    js::math_round(t).clamp(1_000.0, 120_000.0) as u64
                }
                _ => standalone_timeout_ms(name),
            },
        };
        let body = js::stringify(payload);
        let local_status = match op {
            Some(op) if body.is_empty() || body.len() > op.max_request_bytes() => Some(400),
            Some(_) => None,
            None if body.is_empty() || body.len() > 8_192 => Some(400),
            None => Some(404),
        };
        if let Some(status) = local_status {
            let empty = Value::Object(Map::new());
            return self.map_response(name, status, &empty).map(|()| empty);
        }
        let head = request_head(name, body.len());
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let delays = opts
            .connect_retry_delays_ms
            .clone()
            .unwrap_or_else(|| self.retry_delays_ms.clone());
        let cancel = opts.cancel.as_ref();
        let head_ref: &[u8] = &head;
        let body_ref: &[u8] = body.as_bytes();
        with_connect_retry(&delays, cancel, deadline, move || async move {
            self.attempt(name, head_ref, body_ref, cancel, deadline)
                .await
        })
        .await
    }

    async fn attempt(
        &self,
        name: &str,
        head: &[u8],
        body: &[u8],
        cancel: Option<&CancelToken>,
        deadline: Instant,
    ) -> Result<Value, GeminiError> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(self.abort_error());
        }
        let work = async {
            let stream = http1::connect(&self.socket_path)
                .await
                .map_err(|code| self.socket_error(code))?;
            let mut resp = http1::exchange(stream, head, body, EARLY_RESPONSE_GRACE)
                .await
                .map_err(|e| self.socket_error(e.code()))?;
            let mut data = Vec::new();
            loop {
                match resp.body.next_chunk().await {
                    Ok(Some(chunk)) => {
                        data.extend_from_slice(&chunk);
                        if data.len() > MAX_HOST_RESPONSE_BYTES {
                            return Err(self.protocol_error());
                        }
                    }
                    Ok(None) => break,
                    Err(BodyError::Aborted | BodyError::Io(_)) => {
                        return Err(GeminiError::response_aborted());
                    }
                    Err(BodyError::Malformed(code)) => return Err(self.socket_error(code)),
                }
            }
            let parsed = js::parse_json_lossy(&data).ok_or_else(|| self.protocol_error())?;
            self.map_response(name, resp.head.status, &parsed)?;
            Ok(parsed)
        };
        tokio::select! {
            biased;
            _ = super::error::cancelled(cancel) => Err(self.abort_error()),
            _ = tokio::time::sleep_until(deadline) => Err(self.deadline_error()),
            r = work => r,
        }
    }

    fn protocol_error(&self) -> GeminiError {
        match self.flavor {
            HostFlavor::Panel => GeminiError::coded(PROTOCOL_ERROR, 503),
            HostFlavor::Standalone => GeminiError::coded(PROTOCOL_ERROR, 502),
        }
    }

    fn abort_error(&self) -> GeminiError {
        match self.flavor {
            HostFlavor::Panel => GeminiError::coded("gemini_host_timeout", 503),
            HostFlavor::Standalone => GeminiError::abort(),
        }
    }

    fn deadline_error(&self) -> GeminiError {
        match self.flavor {
            HostFlavor::Panel => GeminiError::coded("gemini_host_timeout", 503),
            HostFlavor::Standalone => GeminiError::coded("gemini_inference_timeout", 504),
        }
    }

    fn socket_error(&self, code: &'static str) -> GeminiError {
        let mapped = match self.flavor {
            HostFlavor::Panel => match code {
                "ENOENT" => "gemini_host_socket_missing",
                "ECONNREFUSED" => "gemini_host_socket_refused",
                "EACCES" | "EPERM" => "gemini_host_socket_denied",
                "ABORT_ERR" => "gemini_host_timeout",
                _ => FAILURE,
            },
            HostFlavor::Standalone => match code {
                "ENOENT" | "ECONNREFUSED" => "gemini_host_unavailable",
                "EACCES" | "EPERM" => "gemini_host_denied",
                "ABORT_ERR" => "gemini_inference_timeout",
                _ => "gemini_host_failed",
            },
        };
        let mut err = GeminiError::coded(mapped, 503);
        if matches!(code, "ENOENT" | "ECONNREFUSED") {
            err.raw_socket_code = Some(code);
        }
        err
    }

    pub fn map_response(&self, op: &str, status: u16, data: &Value) -> Result<(), GeminiError> {
        match self.flavor {
            HostFlavor::Panel => map_panel_response(op, status, data),
            HostFlavor::Standalone => map_standalone_response(status, data),
        }
    }

    pub async fn refresh_account(
        &self,
        id: &str,
        env: &EnvCallArgs,
        cancel: Option<CancelToken>,
    ) -> Result<Value, GeminiError> {
        let (payload, opts) = env_call_refresh_or_models(id, env, cancel)?;
        self.call(HostOp::Refresh, &payload, &opts).await
    }

    pub async fn pull_models(
        &self,
        id: &str,
        env: &EnvCallArgs,
        cancel: Option<CancelToken>,
    ) -> Result<Value, GeminiError> {
        let (payload, opts) = env_call_refresh_or_models(id, env, cancel)?;
        self.call(HostOp::Models, &payload, &opts).await
    }

    pub async fn usage_probe(
        &self,
        id: &str,
        env: &EnvCallArgs,
        cancel: Option<CancelToken>,
    ) -> Result<Value, GeminiError> {
        let (payload, opts) = env_call_usage_probe(id, env, cancel)?;
        self.call(HostOp::UsageProbe, &payload, &opts).await
    }
}

pub fn request_head(op: &str, content_length: usize) -> Vec<u8> {
    http1::encode_head(
        "POST",
        &format!("/{op}"),
        &[
            ("Content-Type".into(), "application/json".into()),
            ("Content-Length".into(), content_length.to_string()),
            ("Host".into(), "localhost".into()),
            ("Connection".into(), "keep-alive".into()),
        ],
    )
}

pub fn map_panel_response(op: &str, status: u16, data: &Value) -> Result<(), GeminiError> {
    let terminal = op.starts_with("terminal-");
    let code = js::prop(Some(data), "code");
    let known_stage = js::str_of(js::prop(Some(data), "stage")).filter(|s| is_auth_stage(s));
    if status != 200 {
        if let Some(code) = js::str_of(code).filter(|c| is_host_error(c)) {
            let mut err = GeminiError::coded(code, status);
            if is_auth_stage_code(code) {
                err.stage = known_stage.map(str::to_owned);
            }
            return Err(err);
        }
    }
    let has_code = js::truthy_opt(code);
    if status == 503 && !has_code {
        if let Some(stage) = known_stage {
            let mut err = GeminiError::coded("gemini_egress_setup_failed", 503);
            err.stage = Some(stage.to_owned());
            return Err(err);
        }
    }
    let plain = !terminal && op != "redeem";
    if plain && status == 401 && !has_code {
        return Err(GeminiError::coded("gemini_oauth_required", 401));
    }
    if plain && status == 403 && !has_code {
        return Err(GeminiError::coded("gemini_account_ineligible", 403));
    }
    if plain && status == 404 {
        return Err(GeminiError::coded("gemini_environment_not_found", 404));
    }
    if plain && status == 409 {
        return Err(GeminiError::coded("gemini_environment_conflict", 409));
    }
    if plain && status == 429 && !has_code {
        return Err(GeminiError::coded("gemini_quota_exhausted", 429));
    }
    if terminal && status == 404 {
        return Err(GeminiError::coded("gemini_terminal_unavailable", 503));
    }
    if status != 200 {
        return Err(GeminiError::coded(FAILURE, 503));
    }
    Ok(())
}

pub const KNOWN_HOST_STAGES: &[&str] = &[
    "network_prepare",
    "relay_start",
    "proxy_probe",
    "egress_start",
    "sandbox_denied",
    "cli_launch",
    "cli_early_exit",
    "challenge_wait",
];

pub fn sanitize_gemini_code(v: Option<&Value>) -> Option<&str> {
    let s = js::str_of(v)?;
    let rest = s.strip_prefix("gemini_")?;
    (!rest.is_empty()
        && rest.len() <= 80
        && rest
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
    .then_some(s)
}

pub fn map_standalone_response(status: u16, data: &Value) -> Result<(), GeminiError> {
    if status == 200 {
        return Ok(());
    }
    let stage = js::str_of(js::prop(Some(data), "stage")).filter(|s| KNOWN_HOST_STAGES.contains(s));
    if let Some(code) = sanitize_gemini_code(js::prop(Some(data), "code")) {
        let mut err = GeminiError::coded(code, status);
        err.stage = stage.map(str::to_owned);
        err.detail = js::str_of(js::prop(Some(data), "message")).map(str::to_owned);
        return Err(err);
    }
    if status == 503 {
        if let Some(stage) = stage {
            let mut err = GeminiError::coded("gemini_egress_setup_failed", 503);
            err.stage = Some(stage.to_owned());
            return Err(err);
        }
    }
    Err(match status {
        401 => GeminiError::coded("gemini_oauth_required", 401),
        403 => GeminiError::coded("gemini_account_ineligible", 403),
        404 => GeminiError::coded("gemini_environment_not_found", 404),
        409 => GeminiError::coded("gemini_environment_conflict", 409),
        429 => GeminiError::coded("gemini_quota_exhausted", 429),
        504 => GeminiError::coded("gemini_inference_timeout", 504),
        other => GeminiError::coded("gemini_host_failed", other),
    })
}

pub async fn with_connect_retry<T, F, Fut>(
    delays_ms: &[u64],
    cancel: Option<&CancelToken>,
    deadline: Instant,
    mut attempt: F,
) -> Result<T, GeminiError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, GeminiError>>,
{
    let mut n = 0usize;
    loop {
        match attempt().await {
            Ok(v) => return Ok(v),
            Err(err) => {
                let transient = matches!(err.raw_socket_code, Some("ENOENT" | "ECONNREFUSED"));
                let cancelled = cancel.is_some_and(CancelToken::is_cancelled);
                if n >= delays_ms.len() || !transient || cancelled || Instant::now() >= deadline {
                    return Err(err);
                }
                let delay = node_timer_ms(delays_ms[n]);
                n += 1;
                if delay > 0 {
                    let wake = Instant::now() + Duration::from_millis(delay);
                    tokio::select! {
                        biased;
                        _ = super::error::cancelled(cancel) => return Err(GeminiError::abort()),
                        _ = tokio::time::sleep_until(deadline), if deadline < wake => return Err(err),
                        _ = tokio::time::sleep_until(wake) => {}
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct EnvCallArgs {
    pub proxy_url: Option<String>,
    pub egress_options: Option<Value>,
    pub timeout_ms: Option<f64>,
}

pub fn build_env_payload(
    id: &str,
    args: &EnvCallArgs,
    with_timeout: bool,
) -> Result<Value, GeminiError> {
    let env_id = js::trim(id);
    if env_id.is_empty() {
        return Err(GeminiError::coded("gemini_invalid_environment_id", 400));
    }
    let mut payload = Map::new();
    payload.insert("id".into(), Value::from(env_id));
    if let Some(url) = args
        .proxy_url
        .as_deref()
        .map(js::trim)
        .filter(|u| !u.is_empty())
    {
        payload.insert("proxy_url".into(), Value::from(url));
    }
    if let Some(Value::Object(eo)) = &args.egress_options {
        payload.insert("egress_options".into(), Value::Object(eo.clone()));
    }
    if with_timeout {
        if let Some(t) = args.timeout_ms.filter(|t| t.is_finite() && *t > 0.0) {
            let clamped = js::math_round(t).clamp(5_000.0, 60_000.0);
            payload.insert("timeout_ms".into(), Value::from(clamped as u64));
        }
    }
    Ok(Value::Object(payload))
}

pub fn env_call_refresh_or_models(
    id: &str,
    args: &EnvCallArgs,
    cancel: Option<CancelToken>,
) -> Result<(Value, HostCallOptions), GeminiError> {
    let payload = build_env_payload(id, args, false)?;
    Ok((
        payload,
        HostCallOptions {
            cancel,
            timeout_ms: args.timeout_ms,
            connect_retry_delays_ms: None,
        },
    ))
}

pub fn env_call_usage_probe(
    id: &str,
    args: &EnvCallArgs,
    cancel: Option<CancelToken>,
) -> Result<(Value, HostCallOptions), GeminiError> {
    let payload = build_env_payload(id, args, true)?;
    let transport = payload
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .map(|t| (t + 5_000).min(120_000) as f64);
    Ok((
        payload,
        HostCallOptions {
            cancel,
            timeout_ms: transport,
            connect_retry_delays_ms: None,
        },
    ))
}
