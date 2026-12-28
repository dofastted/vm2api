//! Client latest-release version gate (`routing.compatibility.client_version_gate`).
//!
//! Enforces or shadows minimum release versions for official Claude Code CLI (standalone and
//! IDE/embedded entrypoints) and Claude Desktop (Electron app and headless `claude-desktop-3p` /
//! `local-agent` requests) using cached upstream release metadata polled asynchronously off the
//! request hot path.
//!
//! Design invariants:
//! - Independent of `claude_code_only` / `claude_client_policy`.
//! - Hot path reads an in-memory [`ReleaseSnapshot`] via a lock-free/short-read `RwLock`; no
//!   network I/O ever occurs while serving a request.
//! - Fail-open when upstream release feeds are unreachable and no static `min_version` fallback is
//!   configured.
//! - Anti-spoofing: cross-checks `User-Agent` `claude-cli/<ver>` against `body.system`
//!   `x-anthropic-billing-header: ... cc_version=<ver>` and takes the lower semver.

use crate::errors::{ErrorResult, PERMISSION_ERROR};
use crate::headers::NodeHeaders;
use crate::js;
use crate::system::each_system_text;
use parking_lot::RwLock;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::cmp::Ordering;
use std::sync::LazyLock;

pub const CLIENT_VERSION_OUTDATED: &str = "client_version_outdated";

pub const CLAUDE_CLI_GCS_URL: &str = "https://storage.googleapis.com/claude-code-dist-86c565f3-f756-42ad-8dfa-d59b1c096819/claude-code-releases/latest";
pub const CLAUDE_CLI_NPM_URL: &str = "https://registry.npmjs.org/@anthropic-ai/claude-code/latest";
pub const CLAUDE_DESKTOP_DARWIN_URL: &str =
    "https://downloads.claude.ai/releases/darwin/universal/RELEASES.json";
pub const CLAUDE_DESKTOP_WIN_URL: &str = "https://downloads.claude.ai/releases/win32/x64/RELEASES";

pub const DEFAULT_GRACE_MINUTES: u64 = 60;
pub const DEFAULT_REFRESH_MINUTES: u64 = 10;
pub const DEFAULT_MAX_CLI_PATCH_LAG: u32 = 5;
pub const DEFAULT_MAX_EMBEDDED_PATCH_LAG: u32 = 5;

pub const STANDALONE_CLI_ENTRYPOINTS: &[&str] = &["cli", "sdk-cli", "cli-bg"];
pub const DESKTOP_ENTRYPOINTS: &[&str] = &[
    "claude-desktop",
    "claude-desktop-3p",
    "desktop",
    "cowork",
    "local-agent",
];

static SEMVER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*v?(\d+)\.(\d+)\.(\d+)(?:[-+][^\s]*)?\s*$").unwrap());
static DESKTOP_ELECTRON_UA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^Mozilla/5\.0 .*\bClaude/(\d+\.\d+\.\d+)\b.*\bElectron/\d+\.\d+\.\d+\b")
        .unwrap()
});
static CLAUDE_CLI_UA_FULL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^claude-cli/(\d+\.\d+\.\d+)\s*\(\s*external\s*,\s*([a-z0-9_-]+)(?:[^)]*)\)")
        .unwrap()
});
static CLAUDE_CLI_UA_BARE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^claude-cli/(\d+\.\d+\.\d+)(?:\s|$)").unwrap());
static BILLING_CC_VERSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)x-anthropic-billing-header:[^\n]*\bcc_version=(\d+\.\d+\.\d+)").unwrap()
});
static BILLING_CC_ENTRYPOINT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)x-anthropic-billing-header:[^\n]*\bcc_entrypoint=([a-z0-9_-]+)").unwrap()
});
static WIN_RELEASES_NUPKG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"AnthropicClaude-(\d+\.\d+\.\d+)-full\.nupkg").unwrap());

// ----------------------------------------------------------------------------- Semver

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Semver {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Semver {
    pub fn to_canonical(self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.patch)
    }
}

pub fn parse_semver(raw: &str) -> Option<Semver> {
    let caps = SEMVER_RE.captures(raw)?;
    let major = caps.get(1)?.as_str().parse::<u64>().ok()?;
    let minor = caps.get(2)?.as_str().parse::<u64>().ok()?;
    let patch = caps.get(3)?.as_str().parse::<u64>().ok()?;
    Some(Semver {
        major,
        minor,
        patch,
    })
}

pub fn normalize_semver(raw: &str) -> Option<String> {
    parse_semver(raw).map(Semver::to_canonical)
}

pub fn compare_semver(a: &str, b: &str) -> Option<Ordering> {
    Some(parse_semver(a)?.cmp(&parse_semver(b)?))
}

pub fn subtract_patch_lag(version: &str, lag: u32) -> Option<String> {
    let mut sv = parse_semver(version)?;
    sv.patch = sv.patch.saturating_sub(u64::from(lag));
    Some(sv.to_canonical())
}

// ----------------------------------------------------------------------------- Time / ISO-8601

/// Format UTC epoch milliseconds as `YYYY-MM-DDTHH:MM:SS.sssZ` without external crates.
pub fn format_iso_millis(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000) as u32;
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Parse an RFC 3339 / ISO-8601 timestamp (e.g. `2026-12-24T00:00:00Z` or
/// `2026-12-24T08:00:00.123+08:00`) into UTC epoch milliseconds.
pub fn parse_iso_millis(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 19 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: u32 = s[11..13].parse().ok()?;
    let minute: u32 = s[14..16].parse().ok()?;
    let second: u32 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut rest = &s[19..];
    let mut millis: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return None;
        }
        let frac = &after_dot[..frac_len];
        let padded = match frac.len() {
            1 => format!("{frac}00"),
            2 => format!("{frac}0"),
            _ => frac[..3].to_owned(),
        };
        millis = padded.parse().ok()?;
        rest = &after_dot[frac_len..];
    }
    let offset_secs: i64 = if rest.is_empty() || rest.eq_ignore_ascii_case("z") {
        0
    } else {
        let sign = match rest.as_bytes().first()? {
            b'+' => 1_i64,
            b'-' => -1_i64,
            _ => return None,
        };
        let tz = &rest[1..];
        let (oh, om) = if let Some((h, m)) = tz.split_once(':') {
            (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)
        } else if tz.len() == 4 {
            (tz[0..2].parse::<i64>().ok()?, tz[2..4].parse::<i64>().ok()?)
        } else if tz.len() == 2 {
            (tz.parse::<i64>().ok()?, 0)
        } else {
            return None;
        };
        if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
            return None;
        }
        sign * (oh * 3600 + om * 60)
    };
    let days = days_from_civil(year, month, day)?;
    let total_secs =
        days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second)
            - offset_secs;
    total_secs.checked_mul(1000)?.checked_add(millis)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            if leap { 29 } else { 28 }
        }
        _ => return None,
    };
    if day == 0 || day > max_day {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy as u64;
    Some(era * 146_097 + doe as i64 - 719_468)
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

// ----------------------------------------------------------------------------- Config

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateMode {
    Shadow,
    Enforce,
}

impl GateMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shadow => "shadow",
            Self::Enforce => "enforce",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelPolicy {
    Latest,
    MinVersion,
}

impl ChannelPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Latest => "latest",
            Self::MinVersion => "min_version",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbeddedCliPolicy {
    Lag,
    Latest,
    MinVersion,
    Off,
}

impl EmbeddedCliPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lag => "lag",
            Self::Latest => "latest",
            Self::MinVersion => "min_version",
            Self::Off => "off",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeCliGateConfig {
    pub enabled: bool,
    pub policy: ChannelPolicy,
    pub min_version: String,
    pub max_embedded_patch_lag: u32,
}

impl Default for ClaudeCliGateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            policy: ChannelPolicy::Latest,
            min_version: String::new(),
            max_embedded_patch_lag: DEFAULT_MAX_EMBEDDED_PATCH_LAG,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeDesktopGateConfig {
    pub enabled: bool,
    pub policy: ChannelPolicy,
    pub min_version: String,
    pub embedded_cli_policy: EmbeddedCliPolicy,
    pub max_cli_patch_lag: u32,
    pub min_embedded_cli: String,
    pub gate_connection_probe: bool,
}

impl Default for ClaudeDesktopGateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            policy: ChannelPolicy::Latest,
            min_version: String::new(),
            embedded_cli_policy: EmbeddedCliPolicy::Lag,
            max_cli_patch_lag: DEFAULT_MAX_CLI_PATCH_LAG,
            min_embedded_cli: String::new(),
            gate_connection_probe: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientVersionGateConfig {
    pub enabled: bool,
    pub mode: GateMode,
    pub grace_minutes: u64,
    pub refresh_minutes: u64,
    pub reject_unknown_version: bool,
    pub claude_cli: ClaudeCliGateConfig,
    pub claude_desktop: ClaudeDesktopGateConfig,
}

impl Default for ClientVersionGateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: GateMode::Shadow,
            grace_minutes: DEFAULT_GRACE_MINUTES,
            refresh_minutes: DEFAULT_REFRESH_MINUTES,
            reject_unknown_version: false,
            claude_cli: ClaudeCliGateConfig::default(),
            claude_desktop: ClaudeDesktopGateConfig::default(),
        }
    }
}

fn clamp_int(raw: Option<&Value>, min: i64, max: i64, fallback: i64) -> i64 {
    let Some(v) = raw else {
        return fallback;
    };
    if v.is_null() || matches!(v, Value::String(s) if s.trim().is_empty()) {
        return fallback;
    }
    let n = match v {
        Value::Number(num) => num.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    let Some(n) = n.filter(|x| x.is_finite()) else {
        return fallback;
    };
    (n.floor() as i64).clamp(min, max)
}

fn norm_semver_or_empty(raw: Option<&Value>) -> String {
    raw.and_then(Value::as_str)
        .and_then(normalize_semver)
        .unwrap_or_default()
}

fn parse_channel_policy(raw: Option<&Value>) -> ChannelPolicy {
    match raw
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("min_version") => ChannelPolicy::MinVersion,
        _ => ChannelPolicy::Latest,
    }
}

fn parse_embedded_cli_policy(raw: Option<&Value>) -> EmbeddedCliPolicy {
    match raw
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("latest") => EmbeddedCliPolicy::Latest,
        Some("min_version") => EmbeddedCliPolicy::MinVersion,
        Some("off") => EmbeddedCliPolicy::Off,
        _ => EmbeddedCliPolicy::Lag,
    }
}

impl ClientVersionGateConfig {
    pub fn from_value(raw: Option<&Value>) -> Self {
        let Some(obj) = raw.and_then(Value::as_object) else {
            return Self::default();
        };
        let mode = match obj
            .get("mode")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("enforce") => GateMode::Enforce,
            _ => GateMode::Shadow,
        };
        let cli_obj = obj.get("claude_cli").and_then(Value::as_object);
        let claude_cli = ClaudeCliGateConfig {
            enabled: cli_obj
                .and_then(|c| c.get("enabled"))
                .map(|v| v != &Value::Bool(false))
                .unwrap_or(true),
            policy: parse_channel_policy(cli_obj.and_then(|c| c.get("policy"))),
            min_version: norm_semver_or_empty(cli_obj.and_then(|c| c.get("min_version"))),
            max_embedded_patch_lag: clamp_int(
                cli_obj.and_then(|c| c.get("max_embedded_patch_lag")),
                0,
                500,
                i64::from(DEFAULT_MAX_EMBEDDED_PATCH_LAG),
            ) as u32,
        };
        let desktop_obj = obj.get("claude_desktop").and_then(Value::as_object);
        let claude_desktop = ClaudeDesktopGateConfig {
            enabled: desktop_obj
                .and_then(|d| d.get("enabled"))
                .map(|v| v != &Value::Bool(false))
                .unwrap_or(true),
            policy: parse_channel_policy(desktop_obj.and_then(|d| d.get("policy"))),
            min_version: norm_semver_or_empty(desktop_obj.and_then(|d| d.get("min_version"))),
            embedded_cli_policy: parse_embedded_cli_policy(
                desktop_obj.and_then(|d| d.get("embedded_cli_policy")),
            ),
            max_cli_patch_lag: clamp_int(
                desktop_obj.and_then(|d| d.get("max_cli_patch_lag")),
                0,
                500,
                i64::from(DEFAULT_MAX_CLI_PATCH_LAG),
            ) as u32,
            min_embedded_cli: norm_semver_or_empty(
                desktop_obj.and_then(|d| d.get("min_embedded_cli")),
            ),
            gate_connection_probe: desktop_obj.and_then(|d| d.get("gate_connection_probe"))
                == Some(&Value::Bool(true)),
        };
        Self {
            enabled: obj.get("enabled") == Some(&Value::Bool(true)),
            mode,
            grace_minutes: clamp_int(
                obj.get("grace_minutes"),
                0,
                1440,
                DEFAULT_GRACE_MINUTES as i64,
            ) as u64,
            refresh_minutes: clamp_int(
                obj.get("refresh_minutes"),
                1,
                1440,
                DEFAULT_REFRESH_MINUTES as i64,
            ) as u64,
            reject_unknown_version: obj.get("reject_unknown_version") == Some(&Value::Bool(true)),
            claude_cli,
            claude_desktop,
        }
    }

    pub fn from_routing(routing: Option<&Value>) -> Self {
        let raw = routing
            .and_then(|r| r.get("compatibility"))
            .and_then(|c| c.get("client_version_gate"));
        Self::from_value(raw)
    }

    pub fn to_value(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "mode": self.mode.as_str(),
            "grace_minutes": self.grace_minutes,
            "refresh_minutes": self.refresh_minutes,
            "reject_unknown_version": self.reject_unknown_version,
            "claude_cli": {
                "enabled": self.claude_cli.enabled,
                "policy": self.claude_cli.policy.as_str(),
                "min_version": self.claude_cli.min_version,
                "max_embedded_patch_lag": self.claude_cli.max_embedded_patch_lag,
            },
            "claude_desktop": {
                "enabled": self.claude_desktop.enabled,
                "policy": self.claude_desktop.policy.as_str(),
                "min_version": self.claude_desktop.min_version,
                "embedded_cli_policy": self.claude_desktop.embedded_cli_policy.as_str(),
                "max_cli_patch_lag": self.claude_desktop.max_cli_patch_lag,
                "min_embedded_cli": self.claude_desktop.min_embedded_cli,
                "gate_connection_probe": self.claude_desktop.gate_connection_probe,
            },
        })
    }
}

pub fn normalize_client_version_gate_config(raw: Option<&Value>) -> Value {
    ClientVersionGateConfig::from_value(raw).to_value()
}

pub fn client_version_gate_from_routing(routing: Option<&Value>) -> Value {
    ClientVersionGateConfig::from_routing(routing).to_value()
}

pub fn merge_client_version_gate_patch(previous: Option<&Value>, patch: Option<&Value>) -> Value {
    let base = normalize_client_version_gate_config(previous);
    let Some(pm) = patch.and_then(Value::as_object) else {
        return base;
    };
    let mut merged = base.as_object().cloned().unwrap_or_default();
    for (k, v) in pm {
        if matches!(k.as_str(), "claude_cli" | "claude_desktop") {
            let mut sub = merged
                .get(k)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(sub_patch) = v.as_object() {
                for (sk, sv) in sub_patch {
                    sub.insert(sk.clone(), sv.clone());
                }
            }
            merged.insert(k.clone(), Value::Object(sub));
        } else {
            merged.insert(k.clone(), v.clone());
        }
    }
    normalize_client_version_gate_config(Some(&Value::Object(merged)))
}

fn check_int_range(v: &Value, min: i64, max: i64) -> bool {
    match v {
        Value::Number(n) => n.as_f64().is_some_and(|x| {
            x.is_finite() && x.fract() == 0.0 && (min as f64..=max as f64).contains(&x)
        }),
        _ => false,
    }
}

pub fn validate_client_version_gate_config(raw: Option<&Value>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    if raw.is_null() {
        return Vec::new();
    }
    let Some(obj) = raw.as_object() else {
        return vec!["client_version_gate 必须是对象".into()];
    };
    let mut problems = Vec::new();
    for key in ["enabled", "reject_unknown_version"] {
        if let Some(v) = obj.get(key) {
            if !v.is_null() && !v.is_boolean() {
                problems.push(format!("client_version_gate.{key} 必须是布尔"));
            }
        }
    }
    if let Some(mode) = obj.get("mode") {
        if !mode.is_null()
            && !matches!(mode, Value::String(s) if matches!(s.as_str(), "shadow" | "enforce"))
        {
            problems.push("client_version_gate.mode 必须是 shadow / enforce".into());
        }
    }
    if let Some(v) = obj.get("grace_minutes") {
        if !v.is_null() && !check_int_range(v, 0, 1440) {
            problems.push("client_version_gate.grace_minutes 必须是 0–1440 的整数".into());
        }
    }
    if let Some(v) = obj.get("refresh_minutes") {
        if !v.is_null() && !check_int_range(v, 1, 1440) {
            problems.push("client_version_gate.refresh_minutes 必须是 1–1440 的整数".into());
        }
    }
    if let Some(cli_val) = obj.get("claude_cli") {
        if !cli_val.is_null() {
            match cli_val.as_object() {
                None => problems.push("client_version_gate.claude_cli 必须是对象".into()),
                Some(cli) => {
                    if let Some(v) = cli.get("enabled") {
                        if !v.is_null() && !v.is_boolean() {
                            problems
                                .push("client_version_gate.claude_cli.enabled 必须是布尔".into());
                        }
                    }
                    if let Some(v) = cli.get("policy") {
                        if !v.is_null()
                            && !matches!(v, Value::String(s) if matches!(s.as_str(), "latest" | "min_version"))
                        {
                            problems.push(
                                "client_version_gate.claude_cli.policy 必须是 latest / min_version"
                                    .into(),
                            );
                        }
                    }
                    if let Some(v) = cli.get("min_version") {
                        if !v.is_null() {
                            match v.as_str() {
                                Some("") => {}
                                Some(s) if parse_semver(s).is_some() => {}
                                _ => problems.push(
                                    "client_version_gate.claude_cli.min_version 必须是语义版本号（如 2.1.357）"
                                        .into(),
                                ),
                            }
                        }
                    }
                    if let Some(v) = cli.get("max_embedded_patch_lag") {
                        if !v.is_null() && !check_int_range(v, 0, 500) {
                            problems.push(
                                "client_version_gate.claude_cli.max_embedded_patch_lag 必须是 0–500 的整数"
                                    .into(),
                            );
                        }
                    }
                }
            }
        }
    }
    if let Some(desktop_val) = obj.get("claude_desktop") {
        if !desktop_val.is_null() {
            match desktop_val.as_object() {
                None => problems.push("client_version_gate.claude_desktop 必须是对象".into()),
                Some(desktop) => {
                    for key in ["enabled", "gate_connection_probe"] {
                        if let Some(v) = desktop.get(key) {
                            if !v.is_null() && !v.is_boolean() {
                                problems.push(format!(
                                    "client_version_gate.claude_desktop.{key} 必须是布尔"
                                ));
                            }
                        }
                    }
                    if let Some(v) = desktop.get("policy") {
                        if !v.is_null()
                            && !matches!(v, Value::String(s) if matches!(s.as_str(), "latest" | "min_version"))
                        {
                            problems.push(
                                "client_version_gate.claude_desktop.policy 必须是 latest / min_version"
                                    .into(),
                            );
                        }
                    }
                    if let Some(v) = desktop.get("min_version") {
                        if !v.is_null() {
                            match v.as_str() {
                                Some("") => {}
                                Some(s) if parse_semver(s).is_some() => {}
                                _ => problems.push(
                                    "client_version_gate.claude_desktop.min_version 必须是语义版本号（如 19.56994.1）"
                                        .into(),
                                ),
                            }
                        }
                    }
                    if let Some(v) = desktop.get("embedded_cli_policy") {
                        if !v.is_null()
                            && !matches!(v, Value::String(s) if matches!(s.as_str(), "lag" | "latest" | "min_version" | "off"))
                        {
                            problems.push(
                                "client_version_gate.claude_desktop.embedded_cli_policy 必须是 lag / latest / min_version / off"
                                    .into(),
                            );
                        }
                    }
                    if let Some(v) = desktop.get("max_cli_patch_lag") {
                        if !v.is_null() && !check_int_range(v, 0, 500) {
                            problems.push(
                                "client_version_gate.claude_desktop.max_cli_patch_lag 必须是 0–500 的整数"
                                    .into(),
                            );
                        }
                    }
                    if let Some(v) = desktop.get("min_embedded_cli") {
                        if !v.is_null() {
                            match v.as_str() {
                                Some("") => {}
                                Some(s) if parse_semver(s).is_some() => {}
                                _ => problems.push(
                                    "client_version_gate.claude_desktop.min_embedded_cli 必须是语义版本号（如 2.1.355）"
                                        .into(),
                                ),
                            }
                        }
                    }
                }
            }
        }
    }
    problems
}

// ----------------------------------------------------------------------------- Upstream feed parsers

pub fn parse_claude_cli_gcs_body(text: &str) -> Option<String> {
    normalize_semver(text)
}

pub fn parse_claude_cli_npm_body(body: &Value) -> Option<String> {
    body.get("version")
        .and_then(Value::as_str)
        .and_then(normalize_semver)
}

pub fn parse_claude_desktop_darwin_body(body: &Value) -> Option<(String, Option<i64>)> {
    let version = body
        .get("currentRelease")
        .and_then(Value::as_str)
        .and_then(normalize_semver)?;
    let pub_date_ms = body
        .get("releases")
        .and_then(Value::as_array)
        .and_then(|releases| {
            releases.iter().find(|entry| {
                entry
                    .get("version")
                    .and_then(Value::as_str)
                    .and_then(normalize_semver)
                    .as_deref()
                    == Some(version.as_str())
            })
        })
        .and_then(|entry| {
            entry
                .get("updateTo")
                .and_then(|u| u.get("pub_date"))
                .or_else(|| entry.get("pub_date"))
                .and_then(Value::as_str)
        })
        .and_then(parse_iso_millis);
    Some((version, pub_date_ms))
}

pub fn parse_claude_desktop_win_body(text: &str) -> Option<String> {
    let mut best: Option<(Semver, String)> = None;
    for caps in WIN_RELEASES_NUPKG_RE.captures_iter(text) {
        if let Some(m) = caps.get(1) {
            if let Some(sv) = parse_semver(m.as_str()) {
                if best.as_ref().is_none_or(|(b, _)| sv > *b) {
                    best = Some((sv, sv.to_canonical()));
                }
            }
        }
    }
    best.map(|(_, s)| s)
}

// ----------------------------------------------------------------------------- Snapshot & Store

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChannelReleaseSnapshot {
    pub latest: Option<String>,
    pub previous: Option<String>,
    pub pub_date_ms: Option<i64>,
    pub first_seen_at_ms: Option<i64>,
    pub fetched_at_ms: Option<i64>,
    pub source: Option<String>,
    pub last_error: Option<String>,
}

impl ChannelReleaseSnapshot {
    pub fn apply_success(
        &mut self,
        version: &str,
        pub_date_ms: Option<i64>,
        source: impl Into<String>,
        now_ms: i64,
    ) {
        let Some(next) = normalize_semver(version) else {
            return;
        };
        let source = source.into();
        let order = self
            .latest
            .as_deref()
            .and_then(|latest| compare_semver(&next, latest));
        self.fetched_at_ms = Some(now_ms);
        self.last_error = None;
        match order {
            Some(Ordering::Less) if self.source.as_deref() != Some(source.as_str()) => {
                // A lagging mirror must not take ownership of the cached release.
                return;
            }
            Some(Ordering::Equal) => {
                self.first_seen_at_ms.get_or_insert(now_ms);
                self.pub_date_ms = self.pub_date_ms.or(pub_date_ms);
                return;
            }
            Some(Ordering::Greater) => self.previous = self.latest.take(),
            // A withdrawal invalidates the grace window for the superseded release.
            Some(Ordering::Less) | None => self.previous = None,
        }
        self.latest = Some(next);
        self.first_seen_at_ms = Some(now_ms);
        self.pub_date_ms = pub_date_ms;
        self.source = Some(source);
    }

    pub fn apply_error(&mut self, error: impl Into<String>, now_ms: i64) {
        self.fetched_at_ms = Some(now_ms);
        self.last_error = Some(error.into());
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReleaseSnapshot {
    pub claude_cli: ChannelReleaseSnapshot,
    pub claude_desktop: ChannelReleaseSnapshot,
}

/// Thread-safe in-memory release snapshot shared between the background poller,
/// panel HTTP routes, and the hot-path admission gate.
#[derive(Debug, Default)]
pub struct ClientReleaseStore {
    inner: RwLock<ReleaseSnapshot>,
}

impl ClientReleaseStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> ReleaseSnapshot {
        self.inner.read().clone()
    }

    pub fn set_snapshot(&self, snap: ReleaseSnapshot) {
        *self.inner.write() = snap;
    }

    pub fn apply_cli_ok(&self, version: &str, source: &str, now_ms: i64) {
        self.inner
            .write()
            .claude_cli
            .apply_success(version, None, source, now_ms);
    }

    pub fn apply_cli_err(&self, err: impl Into<String>, now_ms: i64) {
        self.inner.write().claude_cli.apply_error(err, now_ms);
    }

    pub fn apply_desktop_ok(
        &self,
        version: &str,
        pub_date_ms: Option<i64>,
        source: &str,
        now_ms: i64,
    ) {
        self.inner
            .write()
            .claude_desktop
            .apply_success(version, pub_date_ms, source, now_ms);
    }

    pub fn apply_desktop_err(&self, err: impl Into<String>, now_ms: i64) {
        self.inner.write().claude_desktop.apply_error(err, now_ms);
    }
}

// ----------------------------------------------------------------------------- Inbound Extraction

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientKind {
    ClaudeCli,
    ClaudeCliEmbedded,
    ClaudeDesktop,
    Unknown,
}

impl ClientKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCli => "claude_cli",
            Self::ClaudeCliEmbedded => "claude_cli_embedded",
            Self::ClaudeDesktop => "claude_desktop",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientVersionInfo {
    pub kind: ClientKind,
    pub subkind: &'static str,
    pub entrypoint: Option<String>,
    pub cli_version: Option<String>,
    pub desktop_version: Option<String>,
    pub ua_cli_version: Option<String>,
    pub billing_cli_version: Option<String>,
    pub ua_spoofed: bool,
}

fn extract_billing_header_meta(body: &Value) -> (Option<String>, Option<String>) {
    let mut version: Option<String> = None;
    let mut entrypoint: Option<String> = None;
    for text in each_system_text(body.get("system")) {
        if version.is_none() {
            if let Some(caps) = BILLING_CC_VERSION_RE.captures(text) {
                if let Some(m) = caps.get(1) {
                    version = normalize_semver(m.as_str());
                }
            }
        }
        if entrypoint.is_none() {
            if let Some(caps) = BILLING_CC_ENTRYPOINT_RE.captures(text) {
                if let Some(m) = caps.get(1) {
                    entrypoint = Some(m.as_str().to_ascii_lowercase());
                }
            }
        }
        if version.is_some() && entrypoint.is_some() {
            break;
        }
    }
    (version, entrypoint)
}

pub fn extract_client_version_info(headers: &NodeHeaders, body: &Value) -> ClientVersionInfo {
    let ua = headers.text("user-agent");
    let header_client_version = headers.text("anthropic-client-version");
    let header_client_platform = headers
        .text("anthropic-client-platform")
        .to_ascii_lowercase();

    let (billing_version, billing_entrypoint) = extract_billing_header_meta(body);

    let (ua_cli_version, ua_entrypoint) = if let Some(caps) = CLAUDE_CLI_UA_FULL_RE.captures(ua) {
        (
            caps.get(1).and_then(|m| normalize_semver(m.as_str())),
            caps.get(2).map(|m| m.as_str().to_ascii_lowercase()),
        )
    } else if let Some(caps) = CLAUDE_CLI_UA_BARE_RE.captures(ua) {
        (caps.get(1).and_then(|m| normalize_semver(m.as_str())), None)
    } else {
        (None, None)
    };

    let ua_desktop_version = DESKTOP_ELECTRON_UA_RE
        .captures(ua)
        .and_then(|c| c.get(1))
        .and_then(|m| normalize_semver(m.as_str()));

    let header_desktop_version =
        if header_client_platform == "desktop_app" || ua_desktop_version.is_some() {
            normalize_semver(header_client_version)
        } else {
            None
        };

    let desktop_version = header_desktop_version.or(ua_desktop_version);

    // Anti-spoofing: take the lower of User-Agent version and billing header cc_version.
    let mut ua_spoofed = false;
    let cli_version = match (&ua_cli_version, &billing_version) {
        (Some(u), Some(b)) => match compare_semver(u, b) {
            Some(Ordering::Greater) => {
                ua_spoofed = true;
                Some(b.clone())
            }
            _ => Some(u.clone()),
        },
        (Some(u), None) => Some(u.clone()),
        (None, Some(b)) => Some(b.clone()),
        (None, None) => None,
    };

    let entrypoint = ua_entrypoint.clone().or_else(|| billing_entrypoint.clone());
    let is_desktop_ep = entrypoint
        .as_deref()
        .is_some_and(|ep| DESKTOP_ENTRYPOINTS.contains(&ep));

    let (kind, subkind) =
        if desktop_version.is_some() || header_client_platform == "desktop_app" || is_desktop_ep {
            (
                ClientKind::ClaudeDesktop,
                if desktop_version.is_some() {
                    "desktop_electron"
                } else {
                    "desktop_headless"
                },
            )
        } else if ua_cli_version.is_some() {
            let standalone = match entrypoint.as_deref() {
                None | Some("") => true,
                Some(ep) => STANDALONE_CLI_ENTRYPOINTS.contains(&ep),
            };
            if standalone {
                (ClientKind::ClaudeCli, "standalone")
            } else {
                (ClientKind::ClaudeCliEmbedded, "embedded")
            }
        } else if billing_version.is_some() {
            let ep = billing_entrypoint.as_deref();
            if ep.is_some_and(|e| DESKTOP_ENTRYPOINTS.contains(&e)) {
                (ClientKind::ClaudeDesktop, "desktop_headless")
            } else if ep.is_none()
                || ep == Some("")
                || ep.is_some_and(|e| STANDALONE_CLI_ENTRYPOINTS.contains(&e))
            {
                (ClientKind::ClaudeCli, "proxied_standalone")
            } else {
                (ClientKind::ClaudeCliEmbedded, "proxied_embedded")
            }
        } else {
            (ClientKind::Unknown, "unknown")
        };

    ClientVersionInfo {
        kind,
        subkind,
        entrypoint,
        cli_version,
        desktop_version,
        ua_cli_version,
        billing_cli_version: billing_version,
        ua_spoofed,
    }
}

// ----------------------------------------------------------------------------- Evaluation

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectiveTarget {
    pub required_version: Option<String>,
    pub latest_version: Option<String>,
    pub previous_version: Option<String>,
    pub in_grace_window: bool,
    pub source: &'static str,
}

pub fn resolve_effective_target(
    policy: ChannelPolicy,
    min_version: &str,
    snap: &ChannelReleaseSnapshot,
    grace_minutes: u64,
    now_ms: i64,
) -> EffectiveTarget {
    let min_ver = normalize_semver(min_version);
    if policy == ChannelPolicy::MinVersion {
        return EffectiveTarget {
            required_version: min_ver,
            latest_version: snap.latest.clone(),
            previous_version: snap.previous.clone(),
            in_grace_window: false,
            source: "min_version",
        };
    }
    let Some(latest) = snap.latest.clone() else {
        let source = if min_ver.is_some() {
            "min_version_fallback"
        } else {
            "unavailable"
        };
        return EffectiveTarget {
            required_version: min_ver,
            latest_version: None,
            previous_version: None,
            in_grace_window: false,
            source,
        };
    };
    let grace_ms = (grace_minutes as i64).saturating_mul(60_000);
    let anchor_ms = snap.pub_date_ms.or(snap.first_seen_at_ms);
    if grace_ms > 0 {
        if let (Some(prev), Some(anchor)) = (&snap.previous, anchor_ms) {
            if compare_semver(prev, &latest) == Some(Ordering::Less)
                && now_ms.saturating_sub(anchor) < grace_ms
            {
                return EffectiveTarget {
                    required_version: Some(prev.clone()),
                    latest_version: Some(latest),
                    previous_version: Some(prev.clone()),
                    in_grace_window: true,
                    source: "grace_window",
                };
            }
        }
    }
    EffectiveTarget {
        required_version: Some(latest.clone()),
        latest_version: Some(latest),
        previous_version: snap.previous.clone(),
        in_grace_window: false,
        source: "latest",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionGateAction {
    Skip,
    Allow,
    Shadow,
    Reject,
}

impl VersionGateAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Allow => "allow",
            Self::Shadow => "shadow",
            Self::Reject => "reject",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionGateDecision {
    pub action: VersionGateAction,
    pub reason: &'static str,
    pub client: ClientKind,
    pub entrypoint: Option<String>,
    pub current_version: Option<String>,
    pub required_version: Option<String>,
    pub latest_version: Option<String>,
    pub in_grace_window: bool,
    pub mode: GateMode,
}

impl VersionGateDecision {
    fn pass(
        action: VersionGateAction,
        reason: &'static str,
        client: ClientKind,
        mode: GateMode,
    ) -> Self {
        Self {
            action,
            reason,
            client,
            entrypoint: None,
            current_version: None,
            required_version: None,
            latest_version: None,
            in_grace_window: false,
            mode,
        }
    }

    pub fn to_log_value(&self) -> Value {
        json!({
            "action": self.action.as_str(),
            "reason": self.reason,
            "client": self.client.as_str(),
            "entrypoint": self.entrypoint,
            "current_version": self.current_version,
            "required_version": self.required_version,
            "latest_version": self.latest_version,
            "in_grace_window": self.in_grace_window,
            "mode": self.mode.as_str(),
        })
    }
}

pub fn evaluate_client_version_gate(
    headers: &NodeHeaders,
    body: &Value,
    routing: &Value,
    snapshot: &ReleaseSnapshot,
    now_ms: i64,
    is_desktop_probe: bool,
) -> VersionGateDecision {
    let cfg = ClientVersionGateConfig::from_routing(Some(routing));
    if !cfg.enabled {
        return VersionGateDecision::pass(
            VersionGateAction::Skip,
            "disabled",
            ClientKind::Unknown,
            cfg.mode,
        );
    }

    let info = extract_client_version_info(headers, body);
    let mode_action = match cfg.mode {
        GateMode::Enforce => VersionGateAction::Reject,
        GateMode::Shadow => VersionGateAction::Shadow,
    };

    if is_desktop_probe && !cfg.claude_desktop.gate_connection_probe {
        let mut d = VersionGateDecision::pass(
            VersionGateAction::Skip,
            "desktop_probe_exempt",
            info.kind,
            cfg.mode,
        );
        d.entrypoint = info.entrypoint;
        d.current_version = info.desktop_version.or(info.cli_version);
        return d;
    }

    match info.kind {
        ClientKind::Unknown => {
            if !cfg.reject_unknown_version {
                return VersionGateDecision::pass(
                    VersionGateAction::Allow,
                    "unknown_client_exempt",
                    ClientKind::Unknown,
                    cfg.mode,
                );
            }
            VersionGateDecision {
                action: mode_action,
                reason: "unknown_client_version",
                client: ClientKind::Unknown,
                entrypoint: None,
                current_version: None,
                required_version: None,
                latest_version: None,
                in_grace_window: false,
                mode: cfg.mode,
            }
        }
        ClientKind::ClaudeCli => {
            if !cfg.claude_cli.enabled {
                return VersionGateDecision::pass(
                    VersionGateAction::Skip,
                    "claude_cli_disabled",
                    ClientKind::ClaudeCli,
                    cfg.mode,
                );
            }
            let target = resolve_effective_target(
                cfg.claude_cli.policy,
                &cfg.claude_cli.min_version,
                &snapshot.claude_cli,
                cfg.grace_minutes,
                now_ms,
            );
            let Some(required) = target.required_version else {
                return VersionGateDecision {
                    action: VersionGateAction::Allow,
                    reason: "release_unavailable_fail_open",
                    client: ClientKind::ClaudeCli,
                    entrypoint: info.entrypoint,
                    current_version: info.cli_version,
                    required_version: None,
                    latest_version: target.latest_version,
                    in_grace_window: false,
                    mode: cfg.mode,
                };
            };
            let Some(current) = info.cli_version else {
                let action = if cfg.reject_unknown_version {
                    mode_action
                } else {
                    VersionGateAction::Allow
                };
                return VersionGateDecision {
                    action,
                    reason: "cli_version_missing",
                    client: ClientKind::ClaudeCli,
                    entrypoint: info.entrypoint,
                    current_version: None,
                    required_version: Some(required),
                    latest_version: target.latest_version,
                    in_grace_window: target.in_grace_window,
                    mode: cfg.mode,
                };
            };
            if compare_semver(&current, &required) == Some(Ordering::Less) {
                VersionGateDecision {
                    action: mode_action,
                    reason: if info.ua_spoofed {
                        "cli_version_outdated_spoofed_ua"
                    } else {
                        "cli_version_outdated"
                    },
                    client: ClientKind::ClaudeCli,
                    entrypoint: info.entrypoint,
                    current_version: Some(current),
                    required_version: Some(required),
                    latest_version: target.latest_version,
                    in_grace_window: target.in_grace_window,
                    mode: cfg.mode,
                }
            } else {
                VersionGateDecision {
                    action: VersionGateAction::Allow,
                    reason: "up_to_date",
                    client: ClientKind::ClaudeCli,
                    entrypoint: info.entrypoint,
                    current_version: Some(current),
                    required_version: Some(required),
                    latest_version: target.latest_version,
                    in_grace_window: target.in_grace_window,
                    mode: cfg.mode,
                }
            }
        }
        ClientKind::ClaudeCliEmbedded => {
            if !cfg.claude_cli.enabled {
                return VersionGateDecision::pass(
                    VersionGateAction::Skip,
                    "claude_cli_disabled",
                    ClientKind::ClaudeCliEmbedded,
                    cfg.mode,
                );
            }
            let target = resolve_effective_target(
                cfg.claude_cli.policy,
                &cfg.claude_cli.min_version,
                &snapshot.claude_cli,
                cfg.grace_minutes,
                now_ms,
            );
            let Some(base_required) = target.required_version else {
                return VersionGateDecision {
                    action: VersionGateAction::Allow,
                    reason: "release_unavailable_fail_open",
                    client: ClientKind::ClaudeCliEmbedded,
                    entrypoint: info.entrypoint,
                    current_version: info.cli_version,
                    required_version: None,
                    latest_version: target.latest_version,
                    in_grace_window: false,
                    mode: cfg.mode,
                };
            };
            let floor = if cfg.claude_cli.policy == ChannelPolicy::Latest {
                subtract_patch_lag(&base_required, cfg.claude_cli.max_embedded_patch_lag)
                    .unwrap_or(base_required)
            } else {
                base_required
            };
            let Some(current) = info.cli_version else {
                let action = if cfg.reject_unknown_version {
                    mode_action
                } else {
                    VersionGateAction::Allow
                };
                return VersionGateDecision {
                    action,
                    reason: "embedded_cli_version_missing",
                    client: ClientKind::ClaudeCliEmbedded,
                    entrypoint: info.entrypoint,
                    current_version: None,
                    required_version: Some(floor),
                    latest_version: target.latest_version,
                    in_grace_window: target.in_grace_window,
                    mode: cfg.mode,
                };
            };
            if compare_semver(&current, &floor) == Some(Ordering::Less) {
                VersionGateDecision {
                    action: mode_action,
                    reason: if info.ua_spoofed {
                        "embedded_cli_version_outdated_spoofed_ua"
                    } else {
                        "embedded_cli_version_outdated"
                    },
                    client: ClientKind::ClaudeCliEmbedded,
                    entrypoint: info.entrypoint,
                    current_version: Some(current),
                    required_version: Some(floor),
                    latest_version: target.latest_version,
                    in_grace_window: target.in_grace_window,
                    mode: cfg.mode,
                }
            } else {
                VersionGateDecision {
                    action: VersionGateAction::Allow,
                    reason: "up_to_date",
                    client: ClientKind::ClaudeCliEmbedded,
                    entrypoint: info.entrypoint,
                    current_version: Some(current),
                    required_version: Some(floor),
                    latest_version: target.latest_version,
                    in_grace_window: target.in_grace_window,
                    mode: cfg.mode,
                }
            }
        }
        ClientKind::ClaudeDesktop => {
            if !cfg.claude_desktop.enabled {
                return VersionGateDecision::pass(
                    VersionGateAction::Skip,
                    "claude_desktop_disabled",
                    ClientKind::ClaudeDesktop,
                    cfg.mode,
                );
            }
            if let Some(desktop_ver) = info.desktop_version {
                let target = resolve_effective_target(
                    cfg.claude_desktop.policy,
                    &cfg.claude_desktop.min_version,
                    &snapshot.claude_desktop,
                    cfg.grace_minutes,
                    now_ms,
                );
                let Some(required) = target.required_version else {
                    return VersionGateDecision {
                        action: VersionGateAction::Allow,
                        reason: "release_unavailable_fail_open",
                        client: ClientKind::ClaudeDesktop,
                        entrypoint: info.entrypoint,
                        current_version: Some(desktop_ver),
                        required_version: None,
                        latest_version: target.latest_version,
                        in_grace_window: false,
                        mode: cfg.mode,
                    };
                };
                if compare_semver(&desktop_ver, &required) == Some(Ordering::Less) {
                    return VersionGateDecision {
                        action: mode_action,
                        reason: "desktop_version_outdated",
                        client: ClientKind::ClaudeDesktop,
                        entrypoint: info.entrypoint,
                        current_version: Some(desktop_ver),
                        required_version: Some(required),
                        latest_version: target.latest_version,
                        in_grace_window: target.in_grace_window,
                        mode: cfg.mode,
                    };
                }
                return VersionGateDecision {
                    action: VersionGateAction::Allow,
                    reason: "up_to_date",
                    client: ClientKind::ClaudeDesktop,
                    entrypoint: info.entrypoint,
                    current_version: Some(desktop_ver),
                    required_version: Some(required),
                    latest_version: target.latest_version,
                    in_grace_window: target.in_grace_window,
                    mode: cfg.mode,
                };
            }

            // Headless Desktop (no desktop_version, only embedded claude-cli version).
            match cfg.claude_desktop.embedded_cli_policy {
                EmbeddedCliPolicy::Off => VersionGateDecision {
                    action: VersionGateAction::Skip,
                    reason: "desktop_embedded_cli_off",
                    client: ClientKind::ClaudeDesktop,
                    entrypoint: info.entrypoint,
                    current_version: info.cli_version,
                    required_version: None,
                    latest_version: snapshot.claude_cli.latest.clone(),
                    in_grace_window: false,
                    mode: cfg.mode,
                },
                EmbeddedCliPolicy::MinVersion => {
                    let Some(floor) = normalize_semver(&cfg.claude_desktop.min_embedded_cli) else {
                        return VersionGateDecision {
                            action: VersionGateAction::Allow,
                            reason: "desktop_embedded_cli_unconfigured",
                            client: ClientKind::ClaudeDesktop,
                            entrypoint: info.entrypoint,
                            current_version: info.cli_version,
                            required_version: None,
                            latest_version: snapshot.claude_cli.latest.clone(),
                            in_grace_window: false,
                            mode: cfg.mode,
                        };
                    };
                    evaluate_headless_desktop_cli(
                        &info,
                        floor,
                        snapshot.claude_cli.latest.clone(),
                        false,
                        cfg.reject_unknown_version,
                        cfg.mode,
                        mode_action,
                    )
                }
                EmbeddedCliPolicy::Latest | EmbeddedCliPolicy::Lag => {
                    let cli_target = resolve_effective_target(
                        cfg.claude_cli.policy,
                        &cfg.claude_cli.min_version,
                        &snapshot.claude_cli,
                        cfg.grace_minutes,
                        now_ms,
                    );
                    let Some(base_req) = cli_target.required_version else {
                        return VersionGateDecision {
                            action: VersionGateAction::Allow,
                            reason: "release_unavailable_fail_open",
                            client: ClientKind::ClaudeDesktop,
                            entrypoint: info.entrypoint,
                            current_version: info.cli_version,
                            required_version: None,
                            latest_version: cli_target.latest_version,
                            in_grace_window: false,
                            mode: cfg.mode,
                        };
                    };
                    let floor = if cfg.claude_desktop.embedded_cli_policy == EmbeddedCliPolicy::Lag
                    {
                        subtract_patch_lag(&base_req, cfg.claude_desktop.max_cli_patch_lag)
                            .unwrap_or(base_req)
                    } else {
                        base_req
                    };
                    evaluate_headless_desktop_cli(
                        &info,
                        floor,
                        cli_target.latest_version,
                        cli_target.in_grace_window,
                        cfg.reject_unknown_version,
                        cfg.mode,
                        mode_action,
                    )
                }
            }
        }
    }
}

fn evaluate_headless_desktop_cli(
    info: &ClientVersionInfo,
    floor: String,
    latest_version: Option<String>,
    in_grace_window: bool,
    reject_unknown_version: bool,
    mode: GateMode,
    mode_action: VersionGateAction,
) -> VersionGateDecision {
    let Some(current) = info.cli_version.clone() else {
        let action = if reject_unknown_version {
            mode_action
        } else {
            VersionGateAction::Allow
        };
        return VersionGateDecision {
            action,
            reason: "desktop_cli_version_missing",
            client: ClientKind::ClaudeDesktop,
            entrypoint: info.entrypoint.clone(),
            current_version: None,
            required_version: Some(floor),
            latest_version,
            in_grace_window,
            mode,
        };
    };
    if compare_semver(&current, &floor) == Some(Ordering::Less) {
        VersionGateDecision {
            action: mode_action,
            reason: "desktop_embedded_cli_outdated",
            client: ClientKind::ClaudeDesktop,
            entrypoint: info.entrypoint.clone(),
            current_version: Some(current),
            required_version: Some(floor),
            latest_version,
            in_grace_window,
            mode,
        }
    } else {
        VersionGateDecision {
            action: VersionGateAction::Allow,
            reason: "up_to_date",
            client: ClientKind::ClaudeDesktop,
            entrypoint: info.entrypoint.clone(),
            current_version: Some(current),
            required_version: Some(floor),
            latest_version,
            in_grace_window,
            mode,
        }
    }
}

// ----------------------------------------------------------------------------- Error Builder

pub fn client_version_outdated_error(decision: &VersionGateDecision) -> ErrorResult {
    let current = decision.current_version.as_deref().unwrap_or("未知");
    let required = decision.required_version.as_deref().unwrap_or("最新");
    let latest = decision.latest_version.as_deref().unwrap_or(required);

    let message = match decision.client {
        ClientKind::Unknown => {
            "无法识别当前客户端版本号，请升级到最新官方 Claude Code 或 Claude Desktop 客户端后重试。"
                .to_owned()
        }
        ClientKind::ClaudeDesktop if decision.reason == "desktop_version_outdated" => format!(
            "当前 Claude Desktop 版本（{current}）过旧，最低要求 {required}（最新 {latest}）。请更新 Claude Desktop 到最新 release 后重试。"
        ),
        ClientKind::ClaudeDesktop => format!(
            "当前 Claude Desktop 内嵌 Claude CLI 版本（{current}）过旧，最低要求 {required}（最新 CLI {latest}）。请升级 Claude Desktop 到最新版本后重试。"
        ),
        ClientKind::ClaudeCliEmbedded => {
            let ep = decision.entrypoint.as_deref().unwrap_or("embedded");
            format!(
                "当前内嵌 Claude CLI 客户端（{ep}，版本 {current}）过旧，最低要求 {required}（最新 {latest}）。请更新对应插件或客户端到最新版本后重试。"
            )
        }
        ClientKind::ClaudeCli => format!(
            "当前 Claude Code CLI 版本（{current}）过旧，最低要求 {required}（最新 {latest}）。请运行 `claude update` 或升级到最新 release 后重试。"
        ),
    };

    let mut details = Map::new();
    details.insert("client".into(), json!(decision.client.as_str()));
    if let Some(ref ep) = decision.entrypoint {
        if !js::trim(ep).is_empty() {
            details.insert("entrypoint".into(), json!(ep));
        }
    }
    details.insert("current_version".into(), json!(decision.current_version));
    details.insert("required_version".into(), json!(decision.required_version));
    details.insert("latest_version".into(), json!(decision.latest_version));
    details.insert("reason".into(), json!(decision.reason));

    let mut error = Map::new();
    error.insert("type".into(), PERMISSION_ERROR.into());
    error.insert("code".into(), CLIENT_VERSION_OUTDATED.into());
    error.insert("message".into(), message.into());
    error.insert("details".into(), Value::Object(details));

    ErrorResult {
        status: 403,
        body: json!({ "error": error }),
    }
}

// ----------------------------------------------------------------------------- Panel Payload Builder

pub fn build_client_releases_payload(
    snapshot: Option<&ReleaseSnapshot>,
    routing: &Value,
    now_ms: i64,
) -> Value {
    let default_snap = ReleaseSnapshot::default();
    let snap = snapshot.unwrap_or(&default_snap);
    let cfg = ClientVersionGateConfig::from_routing(Some(routing));

    let cli_target = resolve_effective_target(
        cfg.claude_cli.policy,
        &cfg.claude_cli.min_version,
        &snap.claude_cli,
        cfg.grace_minutes,
        now_ms,
    );
    let desktop_target = resolve_effective_target(
        cfg.claude_desktop.policy,
        &cfg.claude_desktop.min_version,
        &snap.claude_desktop,
        cfg.grace_minutes,
        now_ms,
    );

    let embedded_floor = cli_target.required_version.as_deref().and_then(|req| {
        if cfg.claude_cli.policy == ChannelPolicy::Latest {
            subtract_patch_lag(req, cfg.claude_cli.max_embedded_patch_lag)
        } else {
            Some(req.to_owned())
        }
    });

    let embedded_cli_floor = match cfg.claude_desktop.embedded_cli_policy {
        EmbeddedCliPolicy::Off => None,
        EmbeddedCliPolicy::MinVersion => normalize_semver(&cfg.claude_desktop.min_embedded_cli),
        EmbeddedCliPolicy::Latest => cli_target.required_version.clone(),
        EmbeddedCliPolicy::Lag => cli_target
            .required_version
            .as_deref()
            .and_then(|req| subtract_patch_lag(req, cfg.claude_desktop.max_cli_patch_lag)),
    };

    json!({
        "config": cfg.to_value(),
        "claude_cli": {
            "latest": snap.claude_cli.latest,
            "previous": snap.claude_cli.previous,
            "effective_required": cli_target.required_version,
            "embedded_floor": embedded_floor,
            "in_grace_window": cli_target.in_grace_window,
            "source": snap.claude_cli.source,
            "fetched_at": snap.claude_cli.fetched_at_ms.map(format_iso_millis),
            "last_error": snap.claude_cli.last_error,
        },
        "claude_desktop": {
            "latest": snap.claude_desktop.latest,
            "previous": snap.claude_desktop.previous,
            "effective_required": desktop_target.required_version,
            "embedded_cli_floor": embedded_cli_floor,
            "in_grace_window": desktop_target.in_grace_window,
            "pub_date": snap.claude_desktop.pub_date_ms.map(format_iso_millis),
            "source": snap.claude_desktop.source,
            "fetched_at": snap.claude_desktop.fetched_at_ms.map(format_iso_millis),
            "last_error": snap.claude_desktop.last_error,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> NodeHeaders {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn base_snapshot(now: i64) -> ReleaseSnapshot {
        ReleaseSnapshot {
            claude_cli: ChannelReleaseSnapshot {
                latest: Some("2.1.357".into()),
                previous: Some("2.1.356".into()),
                pub_date_ms: None,
                first_seen_at_ms: Some(now - 2 * 60 * 60 * 1000),
                fetched_at_ms: Some(now),
                source: Some("gcs".into()),
                last_error: None,
            },
            claude_desktop: ChannelReleaseSnapshot {
                latest: Some("19.56994.1".into()),
                previous: Some("19.56993.0".into()),
                pub_date_ms: Some(now - 3 * 60 * 60 * 1000),
                first_seen_at_ms: Some(now - 3 * 60 * 60 * 1000),
                fetched_at_ms: Some(now),
                source: Some("darwin_releases".into()),
                last_error: None,
            },
        }
    }

    #[test]
    fn semver_parsing_comparison_and_lag() {
        assert_eq!(normalize_semver("v2.1.357-beta.1"), Some("2.1.357".into()));
        assert_eq!(normalize_semver("not-a-ver"), None);
        assert_eq!(compare_semver("2.1.356", "2.1.357"), Some(Ordering::Less));
        assert_eq!(compare_semver("2.1.357", "2.1.357"), Some(Ordering::Equal));
        assert_eq!(
            compare_semver("19.56994.1", "19.56993.9"),
            Some(Ordering::Greater)
        );
        assert_eq!(subtract_patch_lag("2.1.357", 5), Some("2.1.352".into()));
        assert_eq!(subtract_patch_lag("2.1.2", 5), Some("2.1.0".into()));
    }

    #[test]
    fn iso_timestamp_roundtrip_and_offset() {
        let ts = parse_iso_millis("2026-12-24T00:00:00.000Z").unwrap();
        assert_eq!(format_iso_millis(ts), "2026-12-24T00:00:00.000Z");
        let ts_plus8 = parse_iso_millis("2026-12-24T08:00:00+08:00").unwrap();
        assert_eq!(ts_plus8, ts);
    }

    #[test]
    fn upstream_feed_parsers() {
        assert_eq!(
            parse_claude_cli_gcs_body("2.1.357\n"),
            Some("2.1.357".into())
        );
        assert_eq!(
            parse_claude_cli_npm_body(&json!({ "version": "2.1.358" })),
            Some("2.1.358".into())
        );
        let darwin = json!({
            "currentRelease": "19.56994.1",
            "releases": [
                { "version": "19.56993.0", "updateTo": { "pub_date": "2026-12-20T00:00:00Z" } },
                { "version": "19.56994.1", "updateTo": { "pub_date": "2026-12-24T00:00:00Z" } }
            ]
        });
        let (ver, pd) = parse_claude_desktop_darwin_body(&darwin).unwrap();
        assert_eq!(ver, "19.56994.1");
        assert_eq!(
            pd.map(format_iso_millis),
            Some("2026-12-24T00:00:00.000Z".into())
        );
        let win = "abc AnthropicClaude-19.56993.0-full.nupkg 123\ndef AnthropicClaude-19.56994.1-full.nupkg 456\n";
        assert_eq!(
            parse_claude_desktop_win_body(win),
            Some("19.56994.1".into())
        );
    }

    #[test]
    fn extract_all_client_shapes_and_anti_spoofing() {
        // 1. Standalone CLI
        let h = headers(&[("user-agent", "claude-cli/2.1.357 (external, cli)")]);
        let info = extract_client_version_info(&h, &json!({}));
        assert_eq!(info.kind, ClientKind::ClaudeCli);
        assert_eq!(info.cli_version.as_deref(), Some("2.1.357"));
        assert!(!info.ua_spoofed);

        // 2. Embedded IDE CLI
        let h = headers(&[("user-agent", "claude-cli/2.1.354 (external, claude-vscode)")]);
        let info = extract_client_version_info(&h, &json!({}));
        assert_eq!(info.kind, ClientKind::ClaudeCliEmbedded);
        assert_eq!(info.entrypoint.as_deref(), Some("claude-vscode"));

        // 3. Anti-spoofing: UA says 2.1.357, billing says 2.1.320 -> takes 2.1.320 + spoofed
        let h = headers(&[("user-agent", "claude-cli/2.1.357 (external, cli)")]);
        let body = json!({
            "system": [{ "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.320; cc_entrypoint=cli;" }]
        });
        let info = extract_client_version_info(&h, &body);
        assert_eq!(info.kind, ClientKind::ClaudeCli);
        assert_eq!(info.cli_version.as_deref(), Some("2.1.320"));
        assert!(info.ua_spoofed);

        // 4. Proxied official CC (non-cli UA + billing header)
        let h = headers(&[("user-agent", "python-httpx/0.27")]);
        let body = json!({
            "system": "x-anthropic-billing-header: cc_version=2.1.355; cc_entrypoint=sdk-cli;"
        });
        let info = extract_client_version_info(&h, &body);
        assert_eq!(info.kind, ClientKind::ClaudeCli);
        assert_eq!(info.subkind, "proxied_standalone");
        assert_eq!(info.cli_version.as_deref(), Some("2.1.355"));

        // 5. Desktop Electron UA + header
        let h = headers(&[
            (
                "user-agent",
                "Mozilla/5.0 (Macintosh) Claude/19.56994.1 Electron/34.0.0 Chrome/130.0.0.0",
            ),
            ("anthropic-client-platform", "desktop_app"),
            ("anthropic-client-version", "19.56994.1"),
        ]);
        let info = extract_client_version_info(&h, &json!({}));
        assert_eq!(info.kind, ClientKind::ClaudeDesktop);
        assert_eq!(info.subkind, "desktop_electron");
        assert_eq!(info.desktop_version.as_deref(), Some("19.56994.1"));

        // 6. Headless Desktop (claude-desktop-3p)
        let h = headers(&[(
            "user-agent",
            "claude-cli/2.1.353 (external, claude-desktop-3p)",
        )]);
        let info = extract_client_version_info(&h, &json!({}));
        assert_eq!(info.kind, ClientKind::ClaudeDesktop);
        assert_eq!(info.subkind, "desktop_headless");
        assert_eq!(info.desktop_version, None);
        assert_eq!(info.cli_version.as_deref(), Some("2.1.353"));

        // 7. Unknown client
        let h = headers(&[("user-agent", "curl/8.7.1")]);
        let info = extract_client_version_info(&h, &json!({}));
        assert_eq!(info.kind, ClientKind::Unknown);
    }

    #[test]
    fn evaluate_enforce_shadow_grace_lag_probe_and_fail_open() {
        let now = 1_766_534_400_000_i64;
        let snap = base_snapshot(now);
        let enforce_routing = json!({
            "compatibility": {
                "client_version_gate": {
                    "enabled": true,
                    "mode": "enforce",
                    "grace_minutes": 60,
                    "claude_cli": { "max_embedded_patch_lag": 5 },
                    "claude_desktop": { "embedded_cli_policy": "lag", "max_cli_patch_lag": 5 }
                }
            }
        });

        // Outdated standalone CLI rejected
        let d = evaluate_client_version_gate(
            &headers(&[("user-agent", "claude-cli/2.1.356 (external, cli)")]),
            &json!({}),
            &enforce_routing,
            &snap,
            now,
            false,
        );
        assert_eq!(d.action, VersionGateAction::Reject);
        assert_eq!(d.reason, "cli_version_outdated");
        let err = client_version_outdated_error(&d);
        assert_eq!(err.status, 403);
        assert_eq!(err.code(), CLIENT_VERSION_OUTDATED);
        assert!(err.message().contains("2.1.356"));
        assert!(err.message().contains("2.1.357"));

        // Latest standalone CLI allowed
        let d_ok = evaluate_client_version_gate(
            &headers(&[("user-agent", "claude-cli/2.1.357 (external, cli)")]),
            &json!({}),
            &enforce_routing,
            &snap,
            now,
            false,
        );
        assert_eq!(d_ok.action, VersionGateAction::Allow);

        // Embedded CLI within lag (2.1.352 >= 2.1.357 - 5) allowed; 2.1.351 rejected
        let d_emb_ok = evaluate_client_version_gate(
            &headers(&[("user-agent", "claude-cli/2.1.352 (external, claude-vscode)")]),
            &json!({}),
            &enforce_routing,
            &snap,
            now,
            false,
        );
        assert_eq!(d_emb_ok.action, VersionGateAction::Allow);
        let d_emb_bad = evaluate_client_version_gate(
            &headers(&[("user-agent", "claude-cli/2.1.351 (external, claude-vscode)")]),
            &json!({}),
            &enforce_routing,
            &snap,
            now,
            false,
        );
        assert_eq!(d_emb_bad.action, VersionGateAction::Reject);
        assert_eq!(d_emb_bad.reason, "embedded_cli_version_outdated");

        // Headless desktop within lag allowed; below lag rejected
        let d_desk_ok = evaluate_client_version_gate(
            &headers(&[(
                "user-agent",
                "claude-cli/2.1.352 (external, claude-desktop-3p)",
            )]),
            &json!({}),
            &enforce_routing,
            &snap,
            now,
            false,
        );
        assert_eq!(d_desk_ok.action, VersionGateAction::Allow);
        let d_desk_bad = evaluate_client_version_gate(
            &headers(&[(
                "user-agent",
                "claude-cli/2.1.351 (external, claude-desktop-3p)",
            )]),
            &json!({}),
            &enforce_routing,
            &snap,
            now,
            false,
        );
        assert_eq!(d_desk_bad.action, VersionGateAction::Reject);
        assert_eq!(d_desk_bad.reason, "desktop_embedded_cli_outdated");

        // Desktop Electron probe exempt by default, rejected when gate_connection_probe=true
        let probe_h = headers(&[(
            "user-agent",
            "Mozilla/5.0 (Macintosh) Claude/19.56993.0 Electron/34.0.0",
        )]);
        let d_probe_skip =
            evaluate_client_version_gate(&probe_h, &json!({}), &enforce_routing, &snap, now, true);
        assert_eq!(d_probe_skip.action, VersionGateAction::Skip);
        assert_eq!(d_probe_skip.reason, "desktop_probe_exempt");

        let probe_routing = json!({
            "compatibility": {
                "client_version_gate": {
                    "enabled": true,
                    "mode": "enforce",
                    "claude_desktop": { "gate_connection_probe": true }
                }
            }
        });
        let d_probe_rej =
            evaluate_client_version_gate(&probe_h, &json!({}), &probe_routing, &snap, now, true);
        assert_eq!(d_probe_rej.action, VersionGateAction::Reject);
        assert_eq!(d_probe_rej.reason, "desktop_version_outdated");

        // Grace window: just-released 2.1.357 allows previous 2.1.356
        let mut grace_snap = snap.clone();
        grace_snap.claude_cli.first_seen_at_ms = Some(now - 5 * 60 * 1000);
        let d_grace = evaluate_client_version_gate(
            &headers(&[("user-agent", "claude-cli/2.1.356 (external, cli)")]),
            &json!({}),
            &enforce_routing,
            &grace_snap,
            now,
            false,
        );
        assert_eq!(d_grace.action, VersionGateAction::Allow);
        assert!(d_grace.in_grace_window);

        // Shadow mode never rejects
        let shadow_routing = json!({
            "compatibility": {
                "client_version_gate": { "enabled": true, "mode": "shadow" }
            }
        });
        let d_shadow = evaluate_client_version_gate(
            &headers(&[("user-agent", "claude-cli/2.1.300 (external, cli)")]),
            &json!({}),
            &shadow_routing,
            &snap,
            now,
            false,
        );
        assert_eq!(d_shadow.action, VersionGateAction::Shadow);

        // Fail-open when snapshot empty and no min_version
        let d_open = evaluate_client_version_gate(
            &headers(&[("user-agent", "claude-cli/2.1.300 (external, cli)")]),
            &json!({}),
            &enforce_routing,
            &ReleaseSnapshot::default(),
            now,
            false,
        );
        assert_eq!(d_open.action, VersionGateAction::Allow);
        assert_eq!(d_open.reason, "release_unavailable_fail_open");
    }

    #[test]
    fn version_header_alone_does_not_identify_desktop() {
        let h = headers(&[
            ("user-agent", "custom-client/1.0"),
            ("anthropic-client-version", "1.0.0"),
        ]);
        let body = json!({});
        assert_eq!(
            extract_client_version_info(&h, &body).kind,
            ClientKind::Unknown
        );
        let routing = json!({"compatibility": {"client_version_gate": {
            "enabled": true, "mode": "enforce", "reject_unknown_version": false
        }}});
        let now = 1_766_534_400_000;
        let decision =
            evaluate_client_version_gate(&h, &body, &routing, &base_snapshot(now), now, false);
        assert_eq!(decision.action, VersionGateAction::Allow);
    }

    #[test]
    fn only_the_source_of_the_latest_release_can_roll_it_back() {
        let mut channel = ChannelReleaseSnapshot::default();
        channel.apply_success("2.1.356", Some(10), "gcs", 100);
        channel.apply_success("2.1.358", None, "gcs", 200);
        for now in [300, 400] {
            channel.apply_success("2.1.357", Some(20), "npm", now);
            assert_eq!(channel.latest.as_deref(), Some("2.1.358"));
            assert_eq!(channel.source.as_deref(), Some("gcs"));
            assert_eq!(channel.previous.as_deref(), Some("2.1.356"));
            assert_eq!(channel.pub_date_ms, None);
        }
        channel.apply_success("2.1.357", Some(20), "gcs", 500);
        assert_eq!(channel.latest.as_deref(), Some("2.1.357"));
        assert_eq!(channel.previous, None);
        assert_eq!(channel.first_seen_at_ms, Some(500));
        assert_eq!(channel.pub_date_ms, Some(20));
    }

    #[test]
    fn tracker_store_bump_and_failure_preserves_cache() {
        let store = ClientReleaseStore::new();
        let t0 = 1_766_534_400_000_i64;
        store.apply_cli_ok("2.1.356", "gcs", t0);
        assert_eq!(
            store.snapshot().claude_cli.latest.as_deref(),
            Some("2.1.356")
        );
        assert_eq!(store.snapshot().claude_cli.previous, None);

        store.apply_cli_ok("2.1.357", "gcs", t0 + 60_000);
        let s = store.snapshot();
        assert_eq!(s.claude_cli.latest.as_deref(), Some("2.1.357"));
        assert_eq!(s.claude_cli.previous.as_deref(), Some("2.1.356"));

        store.apply_cli_err("timeout", t0 + 120_000);
        let s2 = store.snapshot();
        assert_eq!(s2.claude_cli.latest.as_deref(), Some("2.1.357"));
        assert_eq!(s2.claude_cli.last_error.as_deref(), Some("timeout"));
    }

    #[test]
    fn validation_merge_and_panel_payload() {
        assert!(validate_client_version_gate_config(Some(&json!({
            "enabled": true,
            "mode": "enforce",
            "grace_minutes": 60,
            "refresh_minutes": 10,
            "claude_cli": { "policy": "latest", "min_version": "2.1.357", "max_embedded_patch_lag": 5 },
            "claude_desktop": { "embedded_cli_policy": "lag", "max_cli_patch_lag": 5, "min_embedded_cli": "2.1.355" }
        })))
        .is_empty());

        let bad = validate_client_version_gate_config(Some(&json!({
            "mode": "invalid",
            "grace_minutes": 9999,
            "claude_cli": { "min_version": "bad-ver" },
            "claude_desktop": { "embedded_cli_policy": "nope" }
        })));
        assert_eq!(bad.len(), 4);

        let merged = merge_client_version_gate_patch(
            Some(&json!({
                "enabled": true,
                "mode": "enforce",
                "claude_cli": { "min_version": "2.1.350", "max_embedded_patch_lag": 3 }
            })),
            Some(&json!({
                "grace_minutes": 30,
                "claude_cli": { "max_embedded_patch_lag": 7 }
            })),
        );
        assert_eq!(merged["enabled"], true);
        assert_eq!(merged["mode"], "enforce");
        assert_eq!(merged["grace_minutes"], 30);
        assert_eq!(merged["claude_cli"]["min_version"], "2.1.350");
        assert_eq!(merged["claude_cli"]["max_embedded_patch_lag"], 7);

        let now = 1_766_534_400_000_i64;
        let payload = build_client_releases_payload(
            Some(&base_snapshot(now)),
            &json!({ "compatibility": { "client_version_gate": merged } }),
            now,
        );
        assert_eq!(payload["claude_cli"]["latest"], "2.1.357");
        assert_eq!(payload["claude_cli"]["effective_required"], "2.1.357");
        assert_eq!(payload["claude_cli"]["embedded_floor"], "2.1.350");
        assert_eq!(payload["claude_desktop"]["latest"], "19.56994.1");
        assert_eq!(payload["claude_desktop"]["embedded_cli_floor"], "2.1.352");
    }
}
