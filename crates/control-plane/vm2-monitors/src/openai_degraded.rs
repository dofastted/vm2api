//! Built-in `openai-degraded` plugin monitor & auto proxy-rotator.
//!
//! Method (audio probe on `gpt-6.3-astra`, `reasoning.effort = "low"`, `stream = true`):
//! - Sends the clip chosen in [`OpenAiDegradedConfig::probe_audio`] via the Codex Responses slot
//!   test interface: 0.1s of silence, a voice reading three digits (default), or one uploaded WAV.
//!   Each attempt is pinned to one OpenAI/Codex slot with a fresh `x-session-id`
//!   (`audio-probe-<vm_id>-<uuid>`) so any upstream 400 refusal guard stays isolated to that
//!   throwaway session. A round keeps the clip it started with.
//! - The verdict is never the status code: a degraded account answers 200 but drops the audio.
//!   Spoken clips pass on what the model heard, the silent clip on whether its input tokens were
//!   counted ([`audio`]).
//! - Scheduled and manual "run all" rounds probe running slots that are degraded, restricted, or
//!   never probed ([`scheduled_eligible`]); healthy slots are probed only when picked one by one.
//!   Passive observation keeps watching them on real traffic.
//! - Recovery requires completed audio and a correct independent answer in the same round.
//!   Ordinary probes only ask the question when configured. Never change `schedule_level`.
//! - Unsupported audio, a misheard or dropped clip, a wrong answer or a passive hit each count
//!   as one signal. Only a streak reaching `degraded_threshold` (minimum and default 3) marks
//!   the slot degraded. At threshold, probes with `auto_switch_proxy` enabled (default) switch
//!   to another healthy non-local proxy (preferring untried / least-loaded),
//!   reset `consecutive_degraded` to 0 and refresh OpenAI quota (`schedule_level` unchanged).
//! - Everything else (other 400s, auth, quota, 429/502/503/504, `node_busy`, timeout, incomplete
//!   SSE) proves nothing: never increment `consecutive_degraded` and never overwrite the last known
//!   `normal`/`degraded` status with error (store error detail separately). Busy and transport
//!   errors retry with backoff (default `max_busy_retries = 2`).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use vm2_slot::exit::ProxySeats;
use vm2_slotjobs::world::BoxFut;
use vm2_store::repos::plugins::{PluginRecord, PluginRunRecord, PluginSlotStateRecord};

mod audio;
mod question;
use audio::CustomAudio;
use audio::ProbeAudio;
pub use audio::{AudioKind, CUSTOM_AUDIO_ID};
pub use question::CustomQuestion;

pub const PLUGIN_ID: &str = "openai-degraded";
pub const MANUAL_RESTRICTION: &str = "manual_pelican_degraded";

/// Whether an administrator holds this slot out of scheduling. Only an administrator lifts it.
fn is_manual_pelican_hold(rec: &PluginSlotStateRecord) -> bool {
    rec.restricted && rec.restricted_reason.as_deref() == Some(MANUAL_RESTRICTION)
}

pub const PLUGIN_NAME: &str = "OpenAI 降级检测";
pub const PLUGIN_VERSION: &str = "1.0.0";
pub const PLUGIN_CATEGORY: &str = "monitor";
pub const PLUGIN_DESCRIPTION: &str = "通过被动流量指纹和音频探针检测 OpenAI/Codex 降级。连续达阈值可限制调度或轮换代理。降级或受限账号须在同轮通过音频和答题才能自动恢复。";

pub const DEFAULT_INTERVAL_SEC: u64 = 3600;
pub const MIN_INTERVAL_SEC: u64 = 60;
pub const MAX_INTERVAL_SEC: u64 = 86_400;
pub const DEFAULT_MODEL: &str = "gpt-6.3-astra";
pub const DEFAULT_DEGRADED_THRESHOLD: u32 = 3;
pub const DEFAULT_MAX_BUSY_RETRIES: u32 = 2;
pub const DEFAULT_AUTO_SWITCH_PROXY: bool = true;
pub const DEFAULT_PASSIVE_DETECT_ENABLED: bool = true;
pub const DEFAULT_SCHEDULED_PROBE_ENABLED: bool = true;
pub const DEFAULT_RESTRICT_ON_DEGRADED: bool = true;
pub const DEFAULT_RECOVERY_WARMUP_CONCURRENCY: u32 = 0;
pub const MAX_RECOVERY_WARMUP_CONCURRENCY: u32 = 64;
pub const DEFAULT_RECOVERY_WARMUP_HOURS: u32 = 24;
pub const MIN_RECOVERY_WARMUP_HOURS: u32 = 1;
pub const MAX_RECOVERY_WARMUP_HOURS: u32 = 720;

fn default_scheduled_probe_enabled() -> bool {
    DEFAULT_SCHEDULED_PROBE_ENABLED
}

fn default_recovery_warmup_hours() -> u32 {
    DEFAULT_RECOVERY_WARMUP_HOURS
}

pub const DEFAULT_TIMEOUT_MS: u64 = 45_000;
pub const DEFAULT_CONCURRENCY: usize = 11;
/// Digits spoken in the built-in digits clip.
const PROBE_ANSWER: &str = "742";
/// Sessions with this prefix are graded on the final answer only; the gateway also keeps them out
/// of passive observation.
pub(crate) const PROBE_SESSION_PREFIX: &str = "audio-probe-";
pub(crate) const QUESTION_SESSION_PREFIX: &str = "audio-probe-question-";
pub const PROBE_REASONING_EFFORT: &str = "low";
pub const RESTRICT_REASON_OPENAI_DEGRADED: &str = "openai_degraded";

const MAX_TRIED_PROXIES: usize = 30;
const MAX_SWITCH_HISTORY: usize = 20;

/// Configuration for the `openai-degraded` plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAiDegradedConfig {
    pub interval_sec: u64,
    pub model: String,
    pub degraded_threshold: u32,
    pub max_busy_retries: u32,
    pub auto_switch_proxy: bool,
    pub passive_detect_enabled: bool,
    #[serde(default = "default_scheduled_probe_enabled")]
    pub scheduled_probe_enabled: bool,
    pub restrict_on_degraded: bool,
    #[serde(default)]
    pub restrict_images_on_degraded: bool,
    #[serde(default)]
    pub recovery_warmup_concurrency: u32,
    #[serde(default = "default_recovery_warmup_hours")]
    pub recovery_warmup_hours: u32,
    #[serde(default)]
    pub test_question_on_normal: bool,
    #[serde(default)]
    pub custom_question: Option<CustomQuestion>,
    pub timeout_ms: u64,
    pub concurrency: usize,
    #[serde(default)]
    pub probe_audio: AudioKind,
}

impl Default for OpenAiDegradedConfig {
    fn default() -> Self {
        Self {
            interval_sec: DEFAULT_INTERVAL_SEC,
            model: DEFAULT_MODEL.to_owned(),
            degraded_threshold: DEFAULT_DEGRADED_THRESHOLD,
            max_busy_retries: DEFAULT_MAX_BUSY_RETRIES,
            auto_switch_proxy: DEFAULT_AUTO_SWITCH_PROXY,
            passive_detect_enabled: DEFAULT_PASSIVE_DETECT_ENABLED,
            scheduled_probe_enabled: DEFAULT_SCHEDULED_PROBE_ENABLED,
            restrict_on_degraded: DEFAULT_RESTRICT_ON_DEGRADED,
            restrict_images_on_degraded: false,
            recovery_warmup_concurrency: DEFAULT_RECOVERY_WARMUP_CONCURRENCY,
            recovery_warmup_hours: DEFAULT_RECOVERY_WARMUP_HOURS,
            test_question_on_normal: false,
            custom_question: None,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            concurrency: DEFAULT_CONCURRENCY,
            probe_audio: AudioKind::default(),
        }
    }
}

impl OpenAiDegradedConfig {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }

    /// Parse stored config JSON leniently, filling missing/invalid fields with defaults.
    /// Retired keys (`auto_promote_enabled` / `auto_promote_level`) are ignored.
    pub fn from_stored(raw: Option<&Value>) -> Self {
        let mut cfg = Self::default();
        let Some(obj) = raw.and_then(Value::as_object) else {
            return cfg;
        };
        if let Some(v) = obj.get("interval_sec").and_then(Value::as_u64) {
            cfg.interval_sec = v.clamp(MIN_INTERVAL_SEC, MAX_INTERVAL_SEC);
        }
        if let Some(m) = obj
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            cfg.model = m.to_owned();
        }
        if let Some(v) = obj.get("degraded_threshold").and_then(Value::as_u64) {
            cfg.degraded_threshold = v.clamp(3, 20) as u32;
        }
        if let Some(v) = obj.get("max_busy_retries").and_then(Value::as_u64) {
            cfg.max_busy_retries = (v as u32).clamp(0, 10);
        }
        if let Some(v) = obj.get("auto_switch_proxy").and_then(Value::as_bool) {
            cfg.auto_switch_proxy = v;
        }
        if let Some(v) = obj.get("passive_detect_enabled").and_then(Value::as_bool) {
            cfg.passive_detect_enabled = v;
        }
        if let Some(v) = obj.get("scheduled_probe_enabled").and_then(Value::as_bool) {
            cfg.scheduled_probe_enabled = v;
        }
        if let Some(v) = obj.get("restrict_on_degraded").and_then(Value::as_bool) {
            cfg.restrict_on_degraded = v;
        }
        if let Some(v) = obj
            .get("restrict_images_on_degraded")
            .and_then(Value::as_bool)
        {
            cfg.restrict_images_on_degraded = v;
        }
        if let Some(v) = obj
            .get("recovery_warmup_concurrency")
            .and_then(Value::as_u64)
        {
            cfg.recovery_warmup_concurrency =
                v.min(u64::from(MAX_RECOVERY_WARMUP_CONCURRENCY)) as u32;
        }
        if let Some(v) = obj.get("recovery_warmup_hours").and_then(Value::as_u64) {
            cfg.recovery_warmup_hours = v.clamp(
                u64::from(MIN_RECOVERY_WARMUP_HOURS),
                u64::from(MAX_RECOVERY_WARMUP_HOURS),
            ) as u32;
        }
        if let Some(v) = obj.get("test_question_on_normal").and_then(Value::as_bool) {
            cfg.test_question_on_normal = v;
        }
        if let Some(v) = obj.get("custom_question") {
            match CustomQuestion::parse(v) {
                Ok(question) => cfg.custom_question = question,
                Err(_) => tracing::warn!(
                    "[plugin:openai-degraded] invalid stored question, using built-in candy question"
                ),
            }
        }
        if let Some(v) = obj.get("timeout_ms").and_then(Value::as_u64) {
            cfg.timeout_ms = v.clamp(10_000, 180_000);
        }
        if let Some(v) = obj.get("concurrency").and_then(Value::as_u64) {
            cfg.concurrency = (v as usize).clamp(1, 32);
        }
        if let Some(v) = obj.get("probe_audio") {
            cfg.probe_audio = AudioKind::deserialize(v).unwrap_or_default();
        }
        cfg
    }

    /// Strictly validate an incoming config patch over `base`.
    /// Retired keys (`auto_promote_enabled` / `auto_promote_level`) are accepted and ignored so
    /// older panels can still save.
    pub fn apply_patch(base: &Self, patch: &Value) -> Result<Self, String> {
        let Some(obj) = patch.as_object() else {
            return Err("config must be a JSON object".into());
        };
        let mut next = base.clone();
        if let Some(v) = obj.get("interval_sec") {
            let n = v
                .as_u64()
                .ok_or_else(|| "interval_sec must be an integer".to_owned())?;
            if !(MIN_INTERVAL_SEC..=MAX_INTERVAL_SEC).contains(&n) {
                return Err(format!(
                    "interval_sec must be between {MIN_INTERVAL_SEC} and {MAX_INTERVAL_SEC}"
                ));
            }
            next.interval_sec = n;
        }
        if let Some(v) = obj.get("model") {
            let m = v
                .as_str()
                .map(str::trim)
                .ok_or_else(|| "model must be a string".to_owned())?;
            if m.is_empty() || m.len() > 200 || !m.to_ascii_lowercase().starts_with("gpt") {
                return Err("model must be a valid GPT model id (e.g. gpt-6.3-astra)".into());
            }
            next.model = m.to_owned();
        }
        if let Some(v) = obj.get("degraded_threshold") {
            let n = v
                .as_u64()
                .ok_or_else(|| "degraded_threshold must be an integer".to_owned())?;
            if !(3..=20).contains(&n) {
                return Err("degraded_threshold must be between 3 and 20".into());
            }
            next.degraded_threshold = n as u32;
        }
        if let Some(v) = obj.get("max_busy_retries") {
            let n = v
                .as_u64()
                .ok_or_else(|| "max_busy_retries must be an integer".to_owned())?;
            if n > 10 {
                return Err("max_busy_retries must be between 0 and 10".into());
            }
            next.max_busy_retries = n as u32;
        }
        if let Some(v) = obj.get("auto_switch_proxy") {
            next.auto_switch_proxy = v
                .as_bool()
                .ok_or_else(|| "auto_switch_proxy must be a boolean".to_owned())?;
        }
        if let Some(v) = obj.get("passive_detect_enabled") {
            next.passive_detect_enabled = v
                .as_bool()
                .ok_or_else(|| "passive_detect_enabled must be a boolean".to_owned())?;
        }
        if let Some(v) = obj.get("scheduled_probe_enabled") {
            next.scheduled_probe_enabled = v
                .as_bool()
                .ok_or_else(|| "scheduled_probe_enabled must be a boolean".to_owned())?;
        }
        if let Some(v) = obj.get("restrict_on_degraded") {
            next.restrict_on_degraded = v
                .as_bool()
                .ok_or_else(|| "restrict_on_degraded must be a boolean".to_owned())?;
        }
        if let Some(v) = obj.get("restrict_images_on_degraded") {
            next.restrict_images_on_degraded = v
                .as_bool()
                .ok_or_else(|| "restrict_images_on_degraded must be a boolean".to_owned())?;
        }
        if let Some(v) = obj.get("recovery_warmup_concurrency") {
            let n = v
                .as_u64()
                .ok_or_else(|| "recovery_warmup_concurrency must be an integer".to_owned())?;
            if n > u64::from(MAX_RECOVERY_WARMUP_CONCURRENCY) {
                return Err(format!(
                    "recovery_warmup_concurrency must be between 0 and {MAX_RECOVERY_WARMUP_CONCURRENCY}"
                ));
            }
            next.recovery_warmup_concurrency = n as u32;
        }
        if let Some(v) = obj.get("recovery_warmup_hours") {
            let n = v
                .as_u64()
                .ok_or_else(|| "recovery_warmup_hours must be an integer".to_owned())?;
            if !(u64::from(MIN_RECOVERY_WARMUP_HOURS)..=u64::from(MAX_RECOVERY_WARMUP_HOURS))
                .contains(&n)
            {
                return Err(format!(
                    "recovery_warmup_hours must be between {MIN_RECOVERY_WARMUP_HOURS} and {MAX_RECOVERY_WARMUP_HOURS}"
                ));
            }
            next.recovery_warmup_hours = n as u32;
        }
        if let Some(v) = obj.get("test_question_on_normal") {
            next.test_question_on_normal = v.as_bool().ok_or("普通探测加测开关须为布尔值")?;
        }
        if let Some(v) = obj.get("custom_question") {
            next.custom_question = CustomQuestion::parse(v)?;
        }
        if let Some(v) = obj.get("timeout_ms") {
            let n = v
                .as_u64()
                .ok_or_else(|| "timeout_ms must be an integer".to_owned())?;
            if !(10_000..=180_000).contains(&n) {
                return Err("timeout_ms must be between 10000 and 180000".into());
            }
            next.timeout_ms = n;
        }
        if let Some(v) = obj.get("concurrency") {
            let n = v
                .as_u64()
                .ok_or_else(|| "concurrency must be an integer".to_owned())?;
            if !(1..=32).contains(&n) {
                return Err("concurrency must be between 1 and 32".into());
            }
            next.concurrency = n as usize;
        }
        if let Some(v) = obj.get("probe_audio") {
            next.probe_audio = AudioKind::deserialize(v)
                .map_err(|_| "probe_audio must be minimal, digits or custom".to_owned())?;
        }
        Ok(next)
    }

    pub fn recovery_warmup_window(&self, now_ms: i64) -> Option<RecoveryWarmup> {
        if self.recovery_warmup_concurrency == 0 || self.recovery_warmup_hours == 0 {
            return None;
        }
        let duration_ms = i64::from(self.recovery_warmup_hours).saturating_mul(3_600_000);
        Some(RecoveryWarmup {
            max_concurrency: self.recovery_warmup_concurrency,
            until_ms: now_ms.saturating_add(duration_ms),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecoveryWarmup {
    pub max_concurrency: u32,
    pub until_ms: i64,
}

pub fn parse_recovery_warmup(signals: Option<&Value>) -> Option<RecoveryWarmup> {
    let w = signals?.get("recovery_warmup")?.as_object()?;
    let max_concurrency = w.get("max_concurrency").and_then(Value::as_u64)?;
    if max_concurrency == 0 || max_concurrency > u64::from(MAX_RECOVERY_WARMUP_CONCURRENCY) {
        return None;
    }
    let until_ms = w.get("until_ms").and_then(Value::as_i64).or_else(|| {
        w.get("until")
            .and_then(Value::as_str)
            .and_then(crate::js::date_parse)
            .filter(|v| v.is_finite())
            .map(|v| v as i64)
    })?;
    if until_ms <= 0 {
        return None;
    }
    Some(RecoveryWarmup {
        max_concurrency: max_concurrency as u32,
        until_ms,
    })
}

pub fn active_recovery_warmup(rec: &PluginSlotStateRecord, now_ms: i64) -> Option<RecoveryWarmup> {
    if needs_recovery(rec) {
        return None;
    }
    parse_recovery_warmup(rec.last_signals.as_ref()).filter(|w| w.until_ms > now_ms)
}

fn write_recovery_warmup(
    signals: &mut serde_json::Map<String, Value>,
    warmup: Option<RecoveryWarmup>,
) {
    match warmup {
        Some(w) if w.max_concurrency > 0 && w.until_ms > 0 => {
            signals.insert(
                "recovery_warmup".into(),
                json!({
                    "max_concurrency": w.max_concurrency,
                    "until_ms": w.until_ms,
                    "until": vm2_slot::util::iso_from_ms(w.until_ms),
                }),
            );
        }
        _ => {
            signals.remove("recovery_warmup");
        }
    }
}

/// Snapshot of an OpenAI/Codex slot read by the plugin monitor.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct OpenAiSlotInfo {
    pub id: String,
    /// Internal account identity and credential generation, never included in run details.
    #[serde(skip)]
    pub binding: Option<(String, Option<u64>)>,
    pub name: String,
    pub email: Option<String>,
    pub status: String,
    pub schedulable: bool,
    pub proxy_id: Option<String>,
    pub proxy_host: Option<String>,
    pub proxy_port: Option<u16>,
    pub proxy_label: Option<String>,
    pub schedule_level: Option<u8>,
    pub plan_type: Option<String>,
}

/// Whether a slot belongs in a batch audio-probe round (scheduled or manual "run all"): running,
/// and either restricted, degraded, or never conclusively probed (`unknown` / no state row).
/// Healthy slots are probed only when picked one by one.
pub fn scheduled_eligible(vm_status: &str, st: Option<&PluginSlotStateRecord>) -> bool {
    vm_status == "running"
        && st.is_none_or(|r| !is_manual_pelican_hold(r) && (r.restricted || r.status != "normal"))
}

pub fn needs_recovery(st: &PluginSlotStateRecord) -> bool {
    st.restricted || st.status == "degraded"
}

/// A single observation is evidence for this turn. Only a full streak changes the slot verdict.
fn record_degraded_signal(st: &mut PluginSlotStateRecord, threshold: u32) -> bool {
    st.last_probe_result = Some("degraded".to_owned());
    st.consecutive_degraded = st.consecutive_degraded.saturating_add(1);
    if st.consecutive_degraded < threshold as i32 {
        return false;
    }
    st.status = "degraded".to_owned();
    true
}

/// When the next scheduled round is due: `last_run_at + interval_sec`, never earlier than `now`
/// (the leader tick picks it up within 30s). `None` while the scheduled probe is disabled.
pub fn next_scheduled_run_ms(
    enabled: bool,
    cfg: &OpenAiDegradedConfig,
    last_run_at: Option<&str>,
    now_ms: i64,
) -> Option<i64> {
    if !enabled || !cfg.scheduled_probe_enabled {
        return None;
    }
    let last_ms = last_run_at
        .and_then(crate::js::date_parse)
        .filter(|v| v.is_finite())
        .map(|v| v as i64);
    let due = last_ms.map_or(now_ms, |ms| {
        ms.saturating_add((cfg.interval_sec as i64).saturating_mul(1000))
    });
    Some(due.max(now_ms))
}

/// Scheduled-round context shared by the plugin detail view and the VM list/detail view, so the
/// panel's "next check" / "N targets" always match what [`OpenAiDegradedMonitor`] probes.
#[derive(Clone, Debug)]
pub struct ScheduleContext {
    pub enabled: bool,
    pub cfg: OpenAiDegradedConfig,
    pub next_run_ms: Option<i64>,
    pub now_ms: i64,
}

impl ScheduleContext {
    pub fn from_record(rec: Option<&PluginRecord>, now_ms: i64) -> Self {
        let enabled = rec.is_some_and(|r| r.enabled);
        let cfg = OpenAiDegradedConfig::from_stored(rec.map(|r| &r.config));
        let next_run_ms = next_scheduled_run_ms(
            enabled,
            &cfg,
            rec.and_then(|r| r.last_run_at.as_deref()),
            now_ms,
        );
        Self {
            enabled,
            cfg,
            next_run_ms,
            now_ms,
        }
    }

    pub fn next_run_at(&self) -> Option<String> {
        self.next_run_ms.map(vm2_slot::util::iso_from_ms)
    }

    /// Schedule fields appended to a slot view: whether the next scheduled round probes it, when,
    /// the signal threshold, and whether dedicated image keys still reach it while restricted.
    pub fn slot_fields(&self, vm_status: &str, st: Option<&PluginSlotStateRecord>) -> Value {
        let eligible = scheduled_eligible(vm_status, st);
        let warmup = st.and_then(|r| active_recovery_warmup(r, self.now_ms));
        json!({
            "scheduled_eligible": eligible,
            "next_scheduled_probe_at": if eligible { self.next_run_at() } else { None },
            "degraded_threshold": self.cfg.degraded_threshold,
            "image_key_available": st.is_some_and(|r| r.restricted) && !(self.enabled && self.cfg.restrict_images_on_degraded),
            "warmup_max_concurrency": warmup.map(|w| w.max_concurrency),
            "warmup_until": warmup.map(|w| vm2_slot::util::iso_from_ms(w.until_ms)),
            "warmup_until_ms": warmup.map(|w| w.until_ms),
        })
    }

    /// [`vm_degradation_view`] (or an `unknown` stub for a never-probed slot) plus
    /// [`Self::slot_fields`], for `openai_degradation` on Codex VM rows.
    pub fn vm_view(&self, vm_status: &str, st: Option<&PluginSlotStateRecord>) -> Value {
        let mut view = match st {
            Some(rec) => vm_degradation_view(rec),
            None => json!({ "status": "unknown", "consecutive_degraded": 0 }),
        };
        if let (Some(obj), Value::Object(extra)) =
            (view.as_object_mut(), self.slot_fields(vm_status, st))
        {
            obj.extend(extra);
        }
        view
    }
}

/// Healthy non-local proxy candidate eligible for automatic rotation.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProxyCandidate {
    pub id: String,
    pub host: String,
    pub port: u16,
    pub label: Option<String>,
    pub geo_country_code: Option<String>,
    pub running_vms: u32,
    pub bound_count: u32,
    pub bind_limit: u32,
}

/// Retry backoff delays (production: 10s busy / 5s transport; tests override to 0ms).
#[derive(Clone, Copy, Debug)]
pub struct RetryDelays {
    pub busy: Duration,
    pub transport: Duration,
}

impl Default for RetryDelays {
    fn default() -> Self {
        Self {
            busy: Duration::from_secs(10),
            transport: Duration::from_secs(5),
        }
    }
}

/// Classified result of a single probe attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeOutcome {
    Normal {
        detail: String,
    },
    Degraded {
        detail: String,
    },
    TransientError {
        error: String,
        retryable: bool,
        is_busy: bool,
    },
}

struct ProbeRound {
    before: Option<PluginSlotStateRecord>,
    outcome: ProbeOutcome,
    source: &'static str,
}

type CompletedProbe = (usize, Result<ProbeRound, String>);

impl ProbeRound {
    fn can_apply_to(&self, current: Option<&PluginSlotStateRecord>) -> bool {
        if current.is_some_and(is_manual_pelican_hold) {
            return false;
        }
        let before = self.before.as_ref();
        if before == current {
            return true;
        }
        let Some(latest) = current else { return false };
        latest.detection_source.as_deref() == Some("passive")
            && latest.last_probe_result.as_deref() == Some("normal")
            && latest.consecutive_degraded == 0
            && latest.restricted == before.is_some_and(|s| s.restricted)
            && latest.status
                == before
                    .filter(|s| needs_recovery(s))
                    .map_or("normal", |s| s.status.as_str())
            && before.and_then(PluginSlotStateRecord::decision_id) == latest.decision_id()
    }
}

/// Both administrator entry points must invalidate older probes, including after a passive OK.
pub fn apply_manual_recovery(st: &mut PluginSlotStateRecord, now: String) {
    apply_manual_recovery_with_warmup(st, now, None);
}

pub fn apply_manual_recovery_with_warmup(
    st: &mut PluginSlotStateRecord,
    now: String,
    warmup: Option<RecoveryWarmup>,
) {
    st.restricted = false;
    st.restricted_at = None;
    st.restricted_reason = None;
    st.consecutive_degraded = 0;
    st.status = "normal".to_owned();
    st.detection_source = Some("manual_recover".to_owned());
    st.last_action = Some("MANUAL_RECOVER".to_owned());
    let mut signals = st
        .last_signals
        .take()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    signals.insert(
        "decision_id".into(),
        json!(uuid::Uuid::new_v4().to_string()),
    );
    write_recovery_warmup(&mut signals, warmup);
    st.last_signals = Some(Value::Object(signals));
    st.updated_at = now;
}

fn char_prefix(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Whether the reply reads the spoken digits back. ASCII / full-width digits, English number words
/// and Chinese numerals are equivalent; spaces and punctuation may separate them, any other word
/// ends a group. Exactly one group of two or more digits must exist, so a lone numeral in prose
/// (`三个数字`) is ignored while `74`, `741` and `7421` fail.
fn heard_probe_digits(reply: &str) -> bool {
    const WORDS: [&str; 10] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
    ];
    let mut groups = vec![String::new()];
    let mut word = String::new();
    // The trailing separator flushes a final word.
    for c in reply.chars().chain(['.']) {
        if c.is_ascii_alphabetic() {
            word.push(c.to_ascii_lowercase());
            continue;
        }
        if !word.is_empty() {
            match WORDS.iter().position(|w| *w == word) {
                Some(d) => groups.last_mut().unwrap().push_str(&d.to_string()),
                None => groups.push(String::new()),
            }
            word.clear();
        }
        let digit = c.to_digit(10).or_else(|| {
            "零一二三四五六七八九"
                .chars()
                .position(|n| n == c)
                .or_else(|| "０１２３４５６７８９".chars().position(|n| n == c))
                .map(|d| d as u32)
        });
        match digit {
            Some(d) => groups.last_mut().unwrap().push_str(&d.to_string()),
            None if c.is_alphanumeric() => groups.push(String::new()),
            None => {}
        }
    }
    let mut runs = groups.iter().filter(|g| g.len() >= 2);
    runs.next().is_some_and(|g| g == PROBE_ANSWER) && runs.next().is_none()
}

/// The upstream (or the gateway's short-lived exclusion standing in for it) saying outright that
/// audio is unsupported. A bad or too short file is not this.
fn rejects_audio(message: &str) -> bool {
    let message = message.trim();
    let message = message.strip_suffix(['.', '!', '?']).unwrap_or(message);
    [
        "audio input is not supported by this model",
        "this model does not support audio input",
        "no available slot supports audio input for this model",
    ]
    .iter()
    .any(|known| message.eq_ignore_ascii_case(known))
}

/// Classify the `run_vm_test_chat` output (with `require_codex_terminal: true`) of an audio probe
/// into `Normal` / `Degraded` / `TransientError`.
fn classify_probe_outcome(res: &Value, audio: &ProbeAudio) -> ProbeOutcome {
    let ok = res.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let status = res.get("status").and_then(Value::as_u64).unwrap_or(0) as u16;
    let ms = res.get("duration_ms").and_then(Value::as_i64).unwrap_or(0);

    if ok && (200..300).contains(&status) {
        return audio.grade_reply(res, ms);
    }

    let err_obj = res.get("error");
    let err_type = err_obj
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let err_code = err_obj
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let err_msg = err_obj
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let upstream_msg = err_obj
        .and_then(|e| e.get("upstream_message"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let lower_blob = format!("{err_code} {err_msg} {upstream_msg}").to_ascii_lowercase();

    let is_busy_err = lower_blob.contains("node_busy")
        || lower_blob.contains("slot_busy")
        || lower_blob.contains("node_cooldown");
    let audio_rejected = [err_msg, upstream_msg].into_iter().any(rejects_audio);
    if status == 400 && audio_rejected {
        return ProbeOutcome::Degraded {
            detail: format!("400/AUDIO_REJECT · {} ({ms}ms)", audio.kind.label()),
        };
    }

    if (200..300).contains(&status) {
        // `require_codex_terminal: true` sets `type = "terminal_error"` when SSE ended without
        // `response.completed` (incomplete stream), which is a transient failure, not degradation.
        if err_type == "terminal_error"
            || matches!(
                err_code,
                "no_terminal_event" | "response_incomplete" | "response_not_completed"
            )
        {
            return ProbeOutcome::TransientError {
                error: format!("incomplete SSE ({ms}ms)"),
                retryable: false,
                is_busy: false,
            };
        }
        if audio_rejected {
            return ProbeOutcome::Degraded {
                detail: format!("200/AUDIO_REJECT · {} ({ms}ms)", audio.kind.label()),
            };
        }
        // A failed stream can also mean rate limiting or an upstream fault.
        return ProbeOutcome::TransientError {
            error: format!("200/SSE_FAIL ({ms}ms)"),
            retryable: false,
            is_busy: false,
        };
    }

    if matches!(status, 429 | 502 | 503 | 504) || is_busy_err {
        let label = if is_busy_err {
            format!("BUSY({status})")
        } else {
            format!("HTTP_{status}")
        };
        return ProbeOutcome::TransientError {
            error: label,
            retryable: true,
            is_busy: true,
        };
    }

    if status == 0 {
        // Transport / timeout errors are retryable; deterministic preflight rejections are not.
        let retryable = matches!(err_code, "aborted" | "fetch_error");
        let label = if !err_msg.is_empty() {
            if !err_code.is_empty() && !retryable {
                format!("{err_code}: {}", char_prefix(err_msg, 80))
            } else {
                char_prefix(err_msg, 80)
            }
        } else if !err_code.is_empty() {
            err_code.to_owned()
        } else {
            "unknown error".to_owned()
        };
        return ProbeOutcome::TransientError {
            error: label,
            retryable,
            is_busy: false,
        };
    }

    ProbeOutcome::TransientError {
        error: format!("HTTP_{status}: {}", char_prefix(err_msg, 80)),
        retryable: false,
        is_busy: false,
    }
}

/// Select the next healthy non-local proxy matching `run_hourly.py::pick_next_proxy`:
/// - Exclude the current proxy and proxies that are already at `bind_limit`.
/// - Prefer untried proxies (`tried_rank == 0`), then least-recently-tried (`tried_rank`),
///   then fewest `running_vms`, then `host` ascending.
pub fn pick_next_proxy<'a>(
    current_proxy_id: Option<&str>,
    proxies: &'a [ProxyCandidate],
    tried_proxies: &[String],
) -> Option<&'a ProxyCandidate> {
    let cur = current_proxy_id.unwrap_or("");
    proxies
        .iter()
        .filter(|p| {
            p.id != cur
                && !p.host.is_empty()
                && !p.host.eq_ignore_ascii_case("local")
                && ProxySeats::new(p.bound_count as usize, f64::from(p.bind_limit)).remaining() > 0
        })
        .min_by_key(|p| {
            let last_tried = tried_proxies.iter().rposition(|id| id == &p.id);
            (last_tried, p.running_vms, p.host.as_str())
        })
}

/// External world port for [`OpenAiDegradedMonitor`].
pub trait OpenAiDegradedWorld: Send + Sync {
    fn list_openai_slots(&self) -> BoxFut<'_, Vec<OpenAiSlotInfo>>;
    fn list_healthy_proxies(&self) -> BoxFut<'_, Vec<ProxyCandidate>>;
    fn binding_matches(&self, slot: &OpenAiSlotInfo) -> bool;
    fn probe_slot<'a>(
        &'a self,
        vm_id: &'a str,
        model: &'a str,
        session_id: &'a str,
        timeout_ms: u64,
        prompt: &'a str,
        audio: Option<&'a Value>,
    ) -> BoxFut<'a, Value>;
    /// The [`CUSTOM_AUDIO_ID`] row; `save_plugin` writes it.
    fn load_custom_audio(&self) -> BoxFut<'_, Result<Option<PluginRecord>, String>>;
    fn set_schedule_level<'a>(
        &'a self,
        vm_id: &'a str,
        level: Option<u8>,
    ) -> BoxFut<'a, Result<(), String>>;
    fn switch_proxy<'a>(
        &'a self,
        slot: &'a OpenAiSlotInfo,
        old_proxy_id: Option<&'a str>,
        new_proxy_id: &'a str,
    ) -> BoxFut<'a, Result<(), String>>;
    fn refresh_openai_quota<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, Result<(), String>>;
    fn load_plugin(&self) -> BoxFut<'_, Result<Option<PluginRecord>, String>>;
    fn save_plugin<'a>(&'a self, rec: &'a PluginRecord) -> BoxFut<'a, Result<(), String>>;
    fn update_last_run<'a>(
        &'a self,
        default_enabled: bool,
        default_config: &'a Value,
        last_run_at: &'a str,
        summary: &'a Value,
    ) -> BoxFut<'a, Result<(), String>>;
    fn load_slot_states(
        &self,
    ) -> BoxFut<'_, Result<HashMap<String, PluginSlotStateRecord>, String>>;
    fn get_slot_state<'a>(
        &'a self,
        vm_id: &'a str,
    ) -> BoxFut<'a, Result<Option<PluginSlotStateRecord>, String>> {
        Box::pin(async move {
            let mut map = self.load_slot_states().await?;
            Ok(map.remove(vm_id))
        })
    }
    fn save_slot_state<'a>(
        &'a self,
        rec: &'a PluginSlotStateRecord,
    ) -> BoxFut<'a, Result<(), String>>;
    fn save_probe_state<'a>(
        &'a self,
        slot: &'a OpenAiSlotInfo,
        rec: &'a PluginSlotStateRecord,
        expected: Option<&'a PluginSlotStateRecord>,
    ) -> BoxFut<'a, Result<(), String>>;
    fn publish_degradation(&self, rec: &PluginSlotStateRecord);
    fn publish_image_policy(&self, pause: bool);
    fn insert_run<'a>(
        &'a self,
        rec: &'a PluginRunRecord,
    ) -> BoxFut<'a, Result<PluginRunRecord, String>>;
    fn list_runs(&self, limit: i64) -> BoxFut<'_, Result<Vec<PluginRunRecord>, String>>;
    fn on_state_changed(&self) {}
}

#[derive(Clone, Debug)]
pub struct PluginRunError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl PluginRunError {
    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: 400,
            code,
            message: message.into(),
        }
    }

    pub fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: 404,
            code,
            message: message.into(),
        }
    }

    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: 409,
            code,
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status: 500,
            code: "plugin_error",
            message: message.into(),
        }
    }
}

/// Result of a completed batch or single-slot probe run.
#[derive(Clone, Debug, Serialize)]
pub struct OpenAiDegradedRunResult {
    pub run: PluginRunRecord,
    pub results: Vec<Value>,
}

/// Passive real-time observation fed from `gateway-upstream`'s Codex response observer.
#[derive(Clone, Debug)]
pub struct PassiveDegradationInput {
    pub vm_id: String,
    pub degraded: bool,
    pub model: String,
    pub detail: String,
    pub signals: Value,
}

/// Core runner for the `openai-degraded` built-in plugin.
pub struct OpenAiDegradedMonitor {
    world: Arc<dyn OpenAiDegradedWorld>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    delays: RetryDelays,
    running: AtomicBool,
    run_lock: tokio::sync::Mutex<()>,
    state_lock: tokio::sync::Mutex<()>,
}

impl OpenAiDegradedMonitor {
    pub fn new(
        world: Arc<dyn OpenAiDegradedWorld>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self::with_delays(world, now, RetryDelays::default())
    }

    pub fn with_delays(
        world: Arc<dyn OpenAiDegradedWorld>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
        delays: RetryDelays,
    ) -> Self {
        Self {
            world,
            now,
            delays,
            running: AtomicBool::new(false),
            run_lock: tokio::sync::Mutex::new(()),
            state_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    fn now_ms(&self) -> i64 {
        (self.now)()
    }

    fn now_iso(&self) -> String {
        vm2_slot::util::iso_from_ms(self.now_ms())
    }

    async fn load_effective_record(
        &self,
    ) -> Result<(bool, OpenAiDegradedConfig, Option<PluginRecord>), String> {
        let rec = self.world.load_plugin().await?;
        let enabled = rec.as_ref().is_some_and(|r| r.enabled);
        let cfg = OpenAiDegradedConfig::from_stored(rec.as_ref().map(|r| &r.config));
        Ok((enabled, cfg, rec))
    }

    /// Summary card for `GET /api/panel/plugins`.
    pub async fn summary(&self) -> Result<Value, PluginRunError> {
        let (enabled, cfg, rec) = self
            .load_effective_record()
            .await
            .map_err(PluginRunError::internal)?;
        let slots = self.world.list_openai_slots().await;
        let states = self
            .world
            .load_slot_states()
            .await
            .map_err(PluginRunError::internal)?;
        let mut normal = 0usize;
        let mut degraded = 0usize;
        let mut unknown = 0usize;
        let mut with_error = 0usize;
        let mut restricted = 0usize;
        let sched = ScheduleContext::from_record(rec.as_ref(), self.now_ms());
        let scheduled_target_count = slots
            .iter()
            .filter(|s| scheduled_eligible(&s.status, states.get(&s.id)))
            .count();
        for s in &slots {
            match states.get(&s.id) {
                Some(st) => {
                    match st.status.as_str() {
                        "normal" => normal += 1,
                        "degraded" => degraded += 1,
                        _ => unknown += 1,
                    }
                    if st.last_error.is_some() {
                        with_error += 1;
                    }
                    if st.restricted {
                        restricted += 1;
                    }
                }
                None => unknown += 1,
            }
        }
        Ok(json!({
            "id": PLUGIN_ID,
            "name": PLUGIN_NAME,
            "description": PLUGIN_DESCRIPTION,
            "version": PLUGIN_VERSION,
            "category": PLUGIN_CATEGORY,
            "builtin": true,
            "enabled": enabled,
            "running": self.is_running(),
            "config": cfg.to_json(),
            "default_config": OpenAiDegradedConfig::default().to_json(),
            "last_run_at": rec.as_ref().and_then(|r| r.last_run_at.clone()),
            "last_run_summary": rec.as_ref().and_then(|r| r.last_run_summary.clone()),
            "updated_at": rec.as_ref().map(|r| r.updated_at.clone()),
            "next_scheduled_run_at": sched.next_run_at(),
            "scheduled_target_count": scheduled_target_count,
            "stats": {
                "total_slots": slots.len(),
                "running_slots": slots.iter().filter(|s| s.status == "running").count(),
                "normal": normal,
                "degraded": degraded,
                "unknown": unknown,
                "with_error": with_error,
                "restricted": restricted,
            }
        }))
    }

    /// Full detail view for `GET /api/panel/plugins/openai-degraded`.
    pub async fn detail(&self, runs_limit: i64) -> Result<Value, PluginRunError> {
        let mut base = self.summary().await?;
        let rec = self
            .world
            .load_plugin()
            .await
            .map_err(PluginRunError::internal)?;
        let sched = ScheduleContext::from_record(rec.as_ref(), self.now_ms());
        let slots = self.world.list_openai_slots().await;
        let states = self
            .world
            .load_slot_states()
            .await
            .map_err(PluginRunError::internal)?;
        let runs = self
            .world
            .list_runs(runs_limit)
            .await
            .map_err(PluginRunError::internal)?;

        let slot_views: Vec<Value> = slots
            .into_iter()
            .map(|slot| {
                let st = states.get(&slot.id);
                let mut view = json!({
                    "vm_id": slot.id,
                    "vm_name": slot.name,
                    "email": slot.email,
                    "vm_status": slot.status,
                    "schedulable": slot.schedulable,
                    "proxy_id": slot.proxy_id,
                    "proxy_host": slot.proxy_host,
                    "proxy_port": slot.proxy_port,
                    "proxy_label": slot.proxy_label,
                    "schedule_level": if st.is_some_and(needs_recovery) { Some(1) } else { slot.schedule_level },
                    "plan_type": slot.plan_type,
                    "status": st.map_or("unknown", |r| r.status.as_str()),
                    "consecutive_degraded": st.map_or(0, |r| r.consecutive_degraded),
                    "last_probe_at": st.and_then(|r| r.last_probe_at.clone()),
                    "last_probe_result": st.and_then(|r| r.last_probe_result.clone()),
                    "last_probe_detail": st.and_then(|r| r.last_probe_detail.clone()),
                    "last_error": st.and_then(|r| r.last_error.clone()),
                    "last_error_at": st.and_then(|r| r.last_error_at.clone()),
                    "last_model": st.and_then(|r| r.last_model.clone()),
                    "last_action": st.and_then(|r| r.last_action.clone()),
                    "detection_source": st.and_then(|r| r.detection_source.clone()),
                    "last_signals": st.and_then(|r| r.last_signals.clone()),
                    "restricted": st.is_some_and(|r| r.restricted),
                    "restricted_at": st.and_then(|r| r.restricted_at.clone()),
                    "restricted_reason": st.and_then(|r| r.restricted_reason.clone()),
                    "tried_proxies": st.map(|r| r.tried_proxies.clone()).unwrap_or_default(),
                    "switches": st.map(|r| r.switches.clone()).unwrap_or_default(),
                    "updated_at": st.map(|r| r.updated_at.clone()),
                });
                if let (Some(obj), Value::Object(extra)) =
                    (view.as_object_mut(), sched.slot_fields(&slot.status, st))
                {
                    obj.extend(extra);
                }
                view
            })
            .collect();

        let custom_audio = self
            .custom_audio()
            .await
            .map_err(PluginRunError::internal)?
            .map(|clip| clip.meta());
        if let Some(obj) = base.as_object_mut() {
            obj.insert("custom_audio".into(), json!(custom_audio));
            obj.insert("slots".into(), json!(slot_views));
            obj.insert("runs".into(), json!(runs));
        }
        Ok(base)
    }

    /// Update enabled flag and/or config fields (`PUT /api/panel/plugins/openai-degraded`).
    pub async fn update(&self, body: &Value) -> Result<Value, PluginRunError> {
        let Some(obj) = body.as_object() else {
            return Err(PluginRunError::bad_request(
                "invalid_body",
                "request body must be a JSON object",
            ));
        };
        {
            // Serialize master-switch and config writes with passive observations and probe
            // writebacks so disabling the plugin takes effect immediately without trailing writes.
            let _state_guard = self.state_lock.lock().await;
            let (cur_enabled, cur_cfg, cur_rec) = self
                .load_effective_record()
                .await
                .map_err(PluginRunError::internal)?;

            let enabled = match obj.get("enabled") {
                None => cur_enabled,
                Some(Value::Bool(b)) => *b,
                Some(_) => {
                    return Err(PluginRunError::bad_request(
                        "invalid_config",
                        "enabled must be a boolean",
                    ));
                }
            };

            let was_paused = cur_enabled && cur_cfg.restrict_images_on_degraded;
            let next_cfg = match obj.get("config") {
                None | Some(Value::Null) => cur_cfg,
                Some(patch) => OpenAiDegradedConfig::apply_patch(&cur_cfg, patch)
                    .map_err(|msg| PluginRunError::bad_request("invalid_config", msg))?,
            };

            let picks_custom = obj
                .get("config")
                .and_then(|c| c.get("probe_audio"))
                .is_some()
                && next_cfg.probe_audio == AudioKind::Custom;
            if picks_custom
                && self
                    .custom_audio()
                    .await
                    .map_err(PluginRunError::internal)?
                    .is_none()
            {
                return Err(PluginRunError::bad_request(
                    "custom_audio_missing",
                    "请先上传自定义音频并填写正确答案",
                ));
            }

            let rec = PluginRecord {
                id: PLUGIN_ID.to_owned(),
                enabled,
                config: next_cfg.to_json(),
                last_run_at: cur_rec.as_ref().and_then(|r| r.last_run_at.clone()),
                last_run_summary: cur_rec.as_ref().and_then(|r| r.last_run_summary.clone()),
                updated_at: self.now_iso(),
            };
            self.world
                .save_plugin(&rec)
                .await
                .map_err(PluginRunError::internal)?;
            let pause = enabled && next_cfg.restrict_images_on_degraded;
            if pause != was_paused {
                self.world.publish_image_policy(pause);
            }
            if !enabled || next_cfg.recovery_warmup_concurrency == 0 {
                let states = self
                    .world
                    .load_slot_states()
                    .await
                    .map_err(PluginRunError::internal)?;
                let ts = self.now_iso();
                for mut st in states.into_values() {
                    if parse_recovery_warmup(st.last_signals.as_ref()).is_some() {
                        if let Some(signals) =
                            st.last_signals.as_mut().and_then(Value::as_object_mut)
                        {
                            signals.remove("recovery_warmup");
                        }
                        st.updated_at = ts.clone();
                        self.world
                            .save_slot_state(&st)
                            .await
                            .map_err(PluginRunError::internal)?;
                        self.world.publish_degradation(&st);
                    }
                }
            }
        }
        self.world.on_state_changed();
        self.detail(50).await
    }

    async fn custom_audio(&self) -> Result<Option<CustomAudio>, String> {
        let rec = self.world.load_custom_audio().await?;
        Ok(CustomAudio::from_stored(rec.as_ref().map(|r| &r.config)))
    }

    async fn save_custom_audio(&self, clip: Option<&CustomAudio>) -> Result<(), PluginRunError> {
        let rec = PluginRecord {
            id: CUSTOM_AUDIO_ID.to_owned(),
            config: clip.map_or_else(|| json!({}), |c| json!(c)),
            updated_at: self.now_iso(),
            ..Default::default()
        };
        self.world
            .save_plugin(&rec)
            .await
            .map_err(PluginRunError::internal)
    }

    /// The clip of one kind, for listening in the panel.
    pub async fn audio_clip(&self, kind: &str) -> Result<Value, PluginRunError> {
        let kind = AudioKind::deserialize(&json!(kind)).map_err(|_| {
            PluginRunError::bad_request("invalid_audio_kind", "kind 须为 minimal、digits 或 custom")
        })?;
        let data_url = match audio::builtin_url(kind) {
            Some(url) => url.to_owned(),
            None => self
                .custom_audio()
                .await
                .map_err(PluginRunError::internal)?
                .ok_or_else(|| {
                    PluginRunError::not_found("custom_audio_missing", "还没有上传自定义音频")
                })?
                .data_url(),
        };
        Ok(json!({ "kind": kind, "data_url": data_url }))
    }

    /// Upload or replace the custom clip, or edit its answer and prompt.
    pub async fn put_custom_audio(&self, body: &Value) -> Result<Value, PluginRunError> {
        let current = self
            .custom_audio()
            .await
            .map_err(PluginRunError::internal)?;
        let clip = CustomAudio::from_request(body, current, self.now_iso())
            .map_err(|msg| PluginRunError::bad_request("invalid_audio", msg))?;
        self.save_custom_audio(Some(&clip)).await?;
        self.world.on_state_changed();
        self.detail(50).await
    }

    /// Delete the custom clip. If it is the selected one, fall back to the digits clip first.
    pub async fn delete_custom_audio(&self) -> Result<Value, PluginRunError> {
        let (_, cfg, _) = self
            .load_effective_record()
            .await
            .map_err(PluginRunError::internal)?;
        if cfg.probe_audio == AudioKind::Custom {
            self.update(&json!({ "config": { "probe_audio": AudioKind::Digits } }))
                .await?;
        }
        self.save_custom_audio(None).await?;
        self.world.on_state_changed();
        self.detail(50).await
    }

    /// Scheduled leader tick: runs only if enabled, `scheduled_probe_enabled` is true, and
    /// `interval_sec` elapsed since `last_run_at`.
    pub async fn maybe_run_scheduled(&self) -> Option<OpenAiDegradedRunResult> {
        let Ok((enabled, cfg, rec)) = self.load_effective_record().await else {
            return None;
        };
        let now_ms = self.now_ms();
        let last_run_at = rec.as_ref().and_then(|r| r.last_run_at.as_deref());
        let due_ms = next_scheduled_run_ms(enabled, &cfg, last_run_at, now_ms)?;
        if due_ms > now_ms {
            return None;
        }
        match self.run_internal("scheduled", None).await {
            Ok(res) => Some(res),
            Err(e)
                if matches!(
                    e.code,
                    "plugin_busy" | "plugin_disabled" | "scheduled_probe_disabled"
                ) =>
            {
                None
            }
            Err(e) => {
                tracing::warn!(
                    code = e.code,
                    error = %e.message,
                    "[plugin:openai-degraded] scheduled run failed"
                );
                None
            }
        }
    }

    /// Manual trigger (`POST /api/panel/plugins/openai-degraded/run`).
    pub async fn run_now(
        &self,
        vm_id: Option<&str>,
    ) -> Result<OpenAiDegradedRunResult, PluginRunError> {
        let target = vm_id.map(str::trim).filter(|s| !s.is_empty());
        let trigger = if target.is_some() { "single" } else { "manual" };
        self.run_internal(trigger, target).await
    }

    /// Record a passive real-time Codex observation from live upstream traffic.
    ///
    /// Gated by both the plugin master switch (`enabled`) and `cfg.passive_detect_enabled`
    /// (default `true`). When `enabled = false`, passive observations are ignored regardless of
    /// stored config flags so disabling the plugin never marks slots degraded or restricted.
    /// When `consecutive_degraded` reaches `cfg.degraded_threshold` (default `3`) and
    /// `cfg.restrict_on_degraded` (default `true`), places the slot into `openai_degraded`
    /// scheduling restriction. A passive normal breaks the streak but cannot certify recovery of
    /// a degraded or restricted slot.
    pub async fn record_passive_observation(
        &self,
        input: PassiveDegradationInput,
    ) -> Result<Option<PluginSlotStateRecord>, String> {
        let vm_id = input.vm_id.trim().to_owned();
        if vm_id.is_empty() {
            return Ok(None);
        }

        let _state_guard = self.state_lock.lock().await;
        let (enabled, cfg, _) = self.load_effective_record().await?;
        if !enabled || !cfg.passive_detect_enabled {
            return Ok(None);
        }
        let now_ms = self.now_ms();
        let ts = vm2_slot::util::iso_from_ms(now_ms);
        let mut st_rec =
            self.world
                .get_slot_state(&vm_id)
                .await?
                .unwrap_or_else(|| PluginSlotStateRecord {
                    plugin_id: PLUGIN_ID.to_owned(),
                    vm_id: vm_id.clone(),
                    status: "unknown".to_owned(),
                    ..Default::default()
                });
        // Live traffic never rewrites an administrator's hold: replacing its reason would let
        // the next automatic probe lift it.
        if is_manual_pelican_hold(&st_rec) {
            return Ok(None);
        }
        st_rec.plugin_id = PLUGIN_ID.to_owned();
        st_rec.vm_id = vm_id.clone();

        let previous = (needs_recovery(&st_rec), st_rec.restricted);
        let prev_warmup = parse_recovery_warmup(st_rec.last_signals.as_ref());
        let existing_warmup = active_recovery_warmup(&st_rec, now_ms);
        st_rec.detection_source = Some("passive".to_owned());
        // A passive normal resets the streak and replaces the signal payload. Carry forward
        // the previous decision so a degradation followed by normal still invalidates a probe.
        let mut signals = input.signals.as_object().cloned().unwrap_or_default();
        if input.degraded {
            signals.insert(
                "decision_id".into(),
                json!(uuid::Uuid::new_v4().to_string()),
            );
        } else if let Some(id) = st_rec.decision_id() {
            signals.insert("decision_id".into(), json!(id));
        }
        st_rec.last_probe_at = Some(ts.clone());
        st_rec.last_model = Some(input.model);
        st_rec.last_error = None;
        st_rec.last_error_at = None;
        st_rec.updated_at = ts.clone();

        let next_warmup = if input.degraded {
            let reached_threshold = record_degraded_signal(&mut st_rec, cfg.degraded_threshold);
            st_rec.last_probe_detail = Some(input.detail);
            if reached_threshold && cfg.restrict_on_degraded {
                st_rec.restricted = true;
                if st_rec.restricted_at.is_none() {
                    st_rec.restricted_at = Some(ts.clone());
                }
                st_rec.restricted_reason = Some(RESTRICT_REASON_OPENAI_DEGRADED.to_owned());
                st_rec.last_action = Some("RESTRICTED (passive)".to_owned());
            } else {
                st_rec.last_action = Some(format!(
                    "PASSIVE_DEGRADED ({}/{})",
                    st_rec.consecutive_degraded, cfg.degraded_threshold
                ));
            }
            if reached_threshold {
                None
            } else {
                existing_warmup
            }
        } else {
            st_rec.consecutive_degraded = 0;
            st_rec.last_probe_result = Some("normal".to_owned());
            st_rec.last_probe_detail = Some(input.detail);
            if needs_recovery(&st_rec) {
                st_rec.last_action = Some("PASSIVE_OK (等待音频和答题双测)".to_owned());
                None
            } else {
                st_rec.status = "normal".to_owned();
                st_rec.last_action = Some("PASSIVE_OK".to_owned());
                existing_warmup
            }
        };
        write_recovery_warmup(&mut signals, next_warmup);
        st_rec.last_signals = Some(Value::Object(signals));

        self.world.save_slot_state(&st_rec).await?;
        if previous != (needs_recovery(&st_rec), st_rec.restricted)
            || prev_warmup != parse_recovery_warmup(st_rec.last_signals.as_ref())
        {
            self.world.publish_degradation(&st_rec);
        }
        self.world.on_state_changed();
        Ok(Some(st_rec))
    }

    /// Apply an administrator verdict from the pelican / Dubias panels and push it to the
    /// scheduler. `degraded = false` lifts only a hold created by such a verdict, never an
    /// automatic restriction.
    pub async fn apply_manual_review(&self, vm_id: &str, degraded: bool) -> Result<(), String> {
        let _state_guard = self.state_lock.lock().await;
        let now_ms = self.now_ms();
        let ts = vm2_slot::util::iso_from_ms(now_ms);
        let mut rec =
            self.world
                .get_slot_state(vm_id)
                .await?
                .unwrap_or_else(|| PluginSlotStateRecord {
                    plugin_id: PLUGIN_ID.to_owned(),
                    vm_id: vm_id.to_owned(),
                    status: "unknown".to_owned(),
                    ..Default::default()
                });
        if degraded {
            rec.status = "degraded".to_owned();
            rec.restricted = true;
            rec.restricted_at = Some(ts.clone());
            rec.restricted_reason = Some(MANUAL_RESTRICTION.to_owned());
            rec.detection_source = Some("manual_pelican".to_owned());
            rec.last_action = Some("MANUAL_RESTRICT".to_owned());
            rec.consecutive_degraded = 0;
            if let Some(signals) = rec.last_signals.as_mut().and_then(Value::as_object_mut) {
                signals.remove("quality");
                signals.remove("recovery_warmup");
            }
            rec.updated_at = ts;
        } else if is_manual_pelican_hold(&rec) {
            let (enabled, cfg, _) = self.load_effective_record().await?;
            let warmup = if enabled {
                cfg.recovery_warmup_window(now_ms)
            } else {
                None
            };
            apply_manual_recovery_with_warmup(&mut rec, ts, warmup);
        } else {
            return Ok(());
        }
        self.world.save_slot_state(&rec).await?;
        self.world.publish_degradation(&rec);
        self.world.on_state_changed();
        Ok(())
    }

    /// Annotate a manual-hold slot as `suspected_recovered` after a high-confidence Dubias match
    /// without lifting the administrator's restriction.
    pub async fn note_suspected_recovery(
        &self,
        vm_id: &str,
        model: &str,
        detail: &str,
        fingerprint: &Value,
        at: &str,
    ) -> Result<bool, String> {
        let _state_guard = self.state_lock.lock().await;
        let Some(mut rec) = self.world.get_slot_state(vm_id).await? else {
            return Ok(false);
        };
        if !is_manual_pelican_hold(&rec) {
            return Ok(false);
        }
        let mut signals = rec
            .last_signals
            .take()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        if !signals["quality"].is_object() {
            signals["quality"] = json!({});
        }
        let quality = &mut signals["quality"];
        quality["suspected_recovered"] = json!(true);
        quality["suspected_recovered_at"] = json!(at);
        quality["suspected_recovered_model"] = json!(model);
        quality["suspected_recovered_detail"] = json!(detail);
        quality["suspected_recovered_fingerprint"] = fingerprint.clone();
        rec.last_signals = Some(signals);
        rec.updated_at = at.to_owned();
        self.world.save_slot_state(&rec).await?;
        self.world.on_state_changed();
        Ok(true)
    }

    /// Manually recover a slot from `openai_degraded` scheduling restriction
    /// (`POST /api/panel/plugins/openai-degraded/recover`).
    pub async fn recover_slot(&self, vm_id: &str) -> Result<Value, PluginRunError> {
        let vm_id = vm_id.trim();
        if vm_id.is_empty() {
            return Err(PluginRunError::bad_request(
                "invalid_vm_id",
                "vm_id 不能为空",
            ));
        }

        let _state_guard = self.state_lock.lock().await;
        let existing = self
            .world
            .get_slot_state(vm_id)
            .await
            .map_err(PluginRunError::internal)?;
        let slot_exists = existing.is_some()
            || self
                .world
                .list_openai_slots()
                .await
                .iter()
                .any(|s| s.id == vm_id);
        if !slot_exists {
            return Err(PluginRunError::not_found(
                "vm_not_found",
                format!("未找到 OpenAI/Codex 槽位: {vm_id}"),
            ));
        }

        let (enabled, cfg, _) = self
            .load_effective_record()
            .await
            .map_err(PluginRunError::internal)?;
        let now_ms = self.now_ms();
        let ts = vm2_slot::util::iso_from_ms(now_ms);
        let mut st_rec = existing.unwrap_or_else(|| PluginSlotStateRecord {
            plugin_id: PLUGIN_ID.to_owned(),
            vm_id: vm_id.to_owned(),
            status: "unknown".to_owned(),
            ..Default::default()
        });
        st_rec.plugin_id = PLUGIN_ID.to_owned();
        st_rec.vm_id = vm_id.to_owned();
        let was_restricted = st_rec.restricted;
        let was_needs_recovery = needs_recovery(&st_rec);
        let warmup = if enabled && was_needs_recovery {
            cfg.recovery_warmup_window(now_ms)
        } else {
            None
        };
        apply_manual_recovery_with_warmup(&mut st_rec, ts, warmup);

        self.world
            .save_slot_state(&st_rec)
            .await
            .map_err(PluginRunError::internal)?;
        self.world.publish_degradation(&st_rec);
        self.world.on_state_changed();

        Ok(json!({
            "plugin_id": PLUGIN_ID,
            "vm_id": vm_id,
            "recovered": true,
            "was_restricted": was_restricted,
            "slot": vm_degradation_view_at(&st_rec, now_ms),
        }))
    }

    async fn probe_with_retries(
        &self,
        slot: &OpenAiSlotInfo,
        cfg: &OpenAiDegradedConfig,
        audio: Option<&ProbeAudio>,
    ) -> ProbeOutcome {
        let Some(audio) = audio else {
            return ProbeOutcome::TransientError {
                error: "自定义音频不存在或缺少正确答案，未发送请求".to_owned(),
                retryable: false,
                is_busy: false,
            };
        };
        let vm_id = &slot.id;
        let max_attempts = cfg.max_busy_retries.saturating_add(1);
        let mut last_outcome = ProbeOutcome::TransientError {
            error: "unknown".to_owned(),
            retryable: false,
            is_busy: false,
        };
        for attempt in 0..max_attempts {
            if !self.world.binding_matches(slot) {
                break;
            }
            let sid = format!("audio-probe-{vm_id}-{}", uuid::Uuid::new_v4());
            let raw = self
                .world
                .probe_slot(
                    vm_id,
                    &cfg.model,
                    &sid,
                    cfg.timeout_ms,
                    &audio.prompt,
                    Some(&audio.block),
                )
                .await;
            let outcome = classify_probe_outcome(&raw, audio);
            match &outcome {
                ProbeOutcome::Normal { .. } | ProbeOutcome::Degraded { .. } => return outcome,
                ProbeOutcome::TransientError {
                    retryable, is_busy, ..
                } => {
                    last_outcome = outcome.clone();
                    if *retryable && attempt + 1 < max_attempts {
                        let delay = if *is_busy {
                            self.delays.busy
                        } else {
                            self.delays.transport
                        };
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        continue;
                    }
                    return last_outcome;
                }
            }
        }
        last_outcome
    }

    async fn probe_round(
        &self,
        slot: &OpenAiSlotInfo,
        cfg: &OpenAiDegradedConfig,
        clip: Option<&ProbeAudio>,
    ) -> Result<ProbeRound, String> {
        let before = self.world.get_slot_state(&slot.id).await?;
        let audio = self.probe_with_retries(slot, cfg, clip).await;
        if !self.world.binding_matches(slot) {
            return Err("探测期间槽位账号已变更".into());
        }
        let ask = cfg.test_question_on_normal || before.as_ref().is_some_and(needs_recovery);
        let passed = match &audio {
            ProbeOutcome::Normal { detail } if ask => detail.clone(),
            _ => {
                return Ok(ProbeRound {
                    before,
                    outcome: audio,
                    source: "audio_probe",
                });
            }
        };

        // Both isolated sessions use the gateway's passive-observation exclusion prefix.
        let sid = format!(
            "{QUESTION_SESSION_PREFIX}{}-{}",
            slot.id,
            uuid::Uuid::new_v4()
        );
        let question = cfg.custom_question.as_ref();
        let prompt = question::prompt(question);
        let reply = self
            .world
            .probe_slot(&slot.id, &cfg.model, &sid, cfg.timeout_ms, &prompt, None)
            .await;
        Ok(ProbeRound {
            before,
            outcome: question::grade(question, &reply, &passed),
            source: "audio_question",
        })
    }

    async fn run_internal(
        &self,
        trigger_kind: &str,
        single_vm_id: Option<&str>,
    ) -> Result<OpenAiDegradedRunResult, PluginRunError> {
        let Ok(_guard) = self.run_lock.try_lock() else {
            return Err(PluginRunError::conflict(
                "plugin_busy",
                "openai-degraded 正在执行探测，请稍后重试",
            ));
        };
        struct RunFlag<'a>(&'a AtomicBool);
        impl Drop for RunFlag<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        self.running.store(true, Ordering::Release);
        let _flag = RunFlag(&self.running);

        let (enabled, cfg, _) = self
            .load_effective_record()
            .await
            .map_err(PluginRunError::internal)?;
        if !enabled {
            return Err(PluginRunError::conflict(
                "plugin_disabled",
                "OpenAI 降级检测插件已停用，请先启用后再执行探测",
            ));
        }
        if trigger_kind == "scheduled" && !cfg.scheduled_probe_enabled {
            return Err(PluginRunError::conflict(
                "scheduled_probe_disabled",
                "定时探测已关闭",
            ));
        }

        let all_slots = self.world.list_openai_slots().await;
        let targets: Vec<OpenAiSlotInfo> = match single_vm_id {
            Some(vid) => {
                let found = all_slots.into_iter().find(|s| s.id == vid).ok_or_else(|| {
                    PluginRunError::not_found(
                        "vm_not_found",
                        format!("未找到 OpenAI/Codex 槽位: {vid}"),
                    )
                })?;
                vec![found]
            }
            // Scheduled and manual "run all" rounds skip healthy slots; only a single-slot
            // probe reaches them.
            None => {
                let states = self
                    .world
                    .load_slot_states()
                    .await
                    .map_err(PluginRunError::internal)?;
                all_slots
                    .into_iter()
                    .filter(|s| scheduled_eligible(&s.status, states.get(&s.id)))
                    .collect()
            }
        };

        // Frozen for the whole round: switching or replacing the clip applies to the next one.
        let clip = match ProbeAudio::builtin(cfg.probe_audio) {
            Some(builtin) => Some(builtin),
            None => self
                .custom_audio()
                .await
                .map_err(PluginRunError::internal)?
                .as_ref()
                .map(ProbeAudio::custom),
        };

        let concurrency = cfg.concurrency.max(1);
        let (tx, rx) = mpsc::channel(concurrency);
        // Writeback borrows from the same pool as probe reads. Keep polling every in-flight
        // read even when a completed probe is waiting for space in the result channel.
        let probes = async {
            stream::iter(0..targets.len())
                .for_each_concurrent(concurrency, |index| {
                    let probe = self.probe_round(&targets[index], &cfg, clip.as_ref());
                    let sender = &tx;
                    async move {
                        // The receiver lives until all probes finish or the entire run is dropped.
                        let _ = sender.send((index, probe.await)).await;
                    }
                })
                .await;
            drop(tx); // Let the writer finish draining, including when there were no targets.
        };
        let writer = self.finish_run(trigger_kind, single_vm_id, enabled, &cfg, &targets, rx);
        let (result, ()) = tokio::join!(writer, probes);
        result
    }

    async fn finish_run(
        &self,
        trigger_kind: &str,
        single_vm_id: Option<&str>,
        enabled: bool,
        cfg: &OpenAiDegradedConfig,
        targets: &[OpenAiSlotInfo],
        mut rounds: mpsc::Receiver<CompletedProbe>,
    ) -> Result<OpenAiDegradedRunResult, PluginRunError> {
        let started_at = self.now_iso();
        let mut normal_count: i32 = 0;
        let mut degraded_count: i32 = 0;
        let mut error_count: i32 = 0;
        let mut switched: Vec<Value> = Vec::new();
        // Commit in completion order, but preserve the target order of the API response.
        let mut slot_results = vec![Value::Null; targets.len()];
        while let Some((index, round)) = rounds.recv().await {
            let slot = &targets[index];
            let state_guard = self.state_lock.lock().await;
            let config_current = self
                .load_effective_record()
                .await
                // A clip switched mid-round does not discard it: the round holds its own clip.
                // Disabling the plugin mid-round discards in-flight results so no slot is marked
                // degraded, restricted, or rotated after disable.
                .is_ok_and(|(latest_enabled, latest, _)| {
                    latest_enabled
                        && OpenAiDegradedConfig {
                            probe_audio: cfg.probe_audio,
                            ..latest
                        } == *cfg
                });
            let current = self.world.get_slot_state(&slot.id).await;
            let (round, current) = match (round, current) {
                (Ok(round), Ok(current))
                    if config_current
                        && self.world.binding_matches(slot)
                        && round.can_apply_to(current.as_ref()) =>
                {
                    (round, current)
                }
                _ => {
                    error_count += 1;
                    slot_results[index] = json!({
                        "vm_id": slot.id,
                        "vm_name": slot.name,
                        "email": slot.email,
                        "result": "error",
                        "detail": "账号、探测配置或槽位状态已变化或无法确认，已丢弃本轮结果",
                    });
                    continue;
                }
            };
            let ProbeRound {
                outcome, source, ..
            } = round;
            let now_ms = self.now_ms();
            let ts = vm2_slot::util::iso_from_ms(now_ms);
            let mut st_rec = current.clone().unwrap_or_else(|| PluginSlotStateRecord {
                status: "unknown".to_owned(),
                ..Default::default()
            });
            st_rec.plugin_id = PLUGIN_ID.to_owned();
            st_rec.vm_id = slot.id.clone();

            let cur_px = slot.proxy_id.as_deref().unwrap_or("").trim().to_owned();
            if !cur_px.is_empty()
                && st_rec.tried_proxies.last().map(String::as_str) != Some(cur_px.as_str())
            {
                st_rec.tried_proxies.push(cur_px.clone());
                if st_rec.tried_proxies.len() > MAX_TRIED_PROXIES {
                    let drop_n = st_rec.tried_proxies.len() - MAX_TRIED_PROXIES;
                    st_rec.tried_proxies.drain(..drop_n);
                }
            }

            let was_restricted = st_rec.restricted;
            let was_needs_recovery = needs_recovery(&st_rec);
            let existing_warmup = active_recovery_warmup(&st_rec, now_ms);
            let mut refresh_quota = false;
            let (result_label, detail_str, action_str, next_warmup) = match outcome {
                ProbeOutcome::Normal { detail } => {
                    st_rec.status = "normal".to_owned();
                    st_rec.consecutive_degraded = 0;
                    st_rec.last_probe_result = Some("normal".to_owned());
                    st_rec.last_error = None;
                    st_rec.last_error_at = None;
                    // A probe-confirmed recovery lifts the restriction (same path as manual
                    // recovery); the slot's schedule_level is left exactly as configured.
                    let action = if was_restricted {
                        st_rec.restricted = false;
                        st_rec.restricted_at = None;
                        st_rec.restricted_reason = None;
                        "AUTO_RECOVER".to_owned()
                    } else {
                        "-".to_owned()
                    };
                    let warmup = if was_needs_recovery {
                        cfg.recovery_warmup_window(now_ms)
                    } else {
                        existing_warmup
                    };
                    ("normal", detail, action, warmup)
                }
                ProbeOutcome::Degraded { detail } => {
                    let reached_threshold =
                        record_degraded_signal(&mut st_rec, cfg.degraded_threshold);
                    st_rec.last_error = None;
                    st_rec.last_error_at = None;
                    let mut action = "-".to_owned();
                    if reached_threshold && cfg.auto_switch_proxy {
                        // Read per switch: the list may change during a round, and the counts
                        // must include the switches this round already made.
                        let proxies = self.world.list_healthy_proxies().await;
                        if let Some(nxt_snap) = pick_next_proxy(
                            slot.proxy_id.as_deref(),
                            &proxies,
                            &st_rec.tried_proxies,
                        ) {
                            // Tried even when the switch fails, so the next round picks another.
                            st_rec.tried_proxies.push(nxt_snap.id.clone());
                            if st_rec.tried_proxies.len() > MAX_TRIED_PROXIES {
                                let drop_n = st_rec.tried_proxies.len() - MAX_TRIED_PROXIES;
                                st_rec.tried_proxies.drain(..drop_n);
                            }
                            match self
                                .world
                                .switch_proxy(
                                    slot,
                                    (!cur_px.is_empty()).then_some(cur_px.as_str()),
                                    &nxt_snap.id,
                                )
                                .await
                            {
                                Ok(()) => {
                                    st_rec.consecutive_degraded = 0;
                                    let to_host = vm2_slot::socks::socks_endpoint(
                                        &nxt_snap.host,
                                        &f64::from(nxt_snap.port).into(),
                                    );
                                    st_rec.switches.push(json!({
                                        "at": ts,
                                        "from": cur_px,
                                        "to": nxt_snap.id,
                                        "to_host": to_host,
                                        "to_label": nxt_snap.label,
                                    }));
                                    if st_rec.switches.len() > MAX_SWITCH_HISTORY {
                                        let drop_n = st_rec.switches.len() - MAX_SWITCH_HISTORY;
                                        st_rec.switches.drain(..drop_n);
                                    }
                                    refresh_quota = true;
                                    let tag = nxt_snap
                                        .label
                                        .as_deref()
                                        .filter(|s| !s.is_empty())
                                        .map(|l| format!("/{l}"))
                                        .unwrap_or_default();
                                    let swap_msg =
                                        format!("{cur_px} -> {} ({to_host}{tag})", nxt_snap.id);
                                    action = format!("SWAPPED ({swap_msg})");
                                    switched.push(json!({
                                        "vm_id": slot.id,
                                        "from": cur_px,
                                        "to": nxt_snap.id,
                                        "to_host": to_host,
                                        "detail": swap_msg,
                                    }));
                                }
                                Err(e) => {
                                    action = format!("SWAP_ERR: {}", char_prefix(&e, 120));
                                }
                            }
                        } else {
                            action = "NO_ALT_PROXY".to_owned();
                        }
                    }
                    if reached_threshold && cfg.restrict_on_degraded {
                        st_rec.restricted = true;
                        if st_rec.restricted_at.is_none() {
                            st_rec.restricted_at = Some(ts.clone());
                        }
                        st_rec.restricted_reason = Some(RESTRICT_REASON_OPENAI_DEGRADED.to_owned());
                        if action == "-" {
                            action = "RESTRICTED".to_owned();
                        } else {
                            action.push_str("; RESTRICTED");
                        }
                    }
                    let warmup = if reached_threshold {
                        None
                    } else {
                        existing_warmup
                    };
                    ("degraded", detail, action, warmup)
                }
                ProbeOutcome::TransientError { error, .. } => {
                    // Do NOT overwrite `st_rec.status` and do NOT increment `consecutive_degraded`.
                    st_rec.last_probe_result = Some("error".to_owned());
                    st_rec.last_error = Some(error.clone());
                    st_rec.last_error_at = Some(ts.clone());
                    // Results name the clip even when nothing was decided.
                    let label = cfg.probe_audio.label();
                    let detail = if error.contains(label) {
                        error
                    } else {
                        format!("{error} · {label}")
                    };
                    (
                        "error",
                        detail,
                        "TRANSIENT_ERR (streak unchanged)".to_owned(),
                        existing_warmup,
                    )
                }
            };

            st_rec.detection_source = Some(source.to_owned());
            st_rec.last_probe_detail = Some(detail_str.clone());
            let mut probe_signals = serde_json::Map::new();
            probe_signals.insert(
                "decision_id".into(),
                json!(uuid::Uuid::new_v4().to_string()),
            );
            probe_signals.insert("source".into(), json!(source));
            probe_signals.insert("audio".into(), json!(cfg.probe_audio));
            probe_signals.insert(
                "degraded".into(),
                json!((result_label != "error").then_some(result_label == "degraded")),
            );
            probe_signals.insert("detail".into(), json!(detail_str));
            write_recovery_warmup(&mut probe_signals, next_warmup);
            st_rec.last_signals = Some(Value::Object(probe_signals));
            st_rec.last_probe_at = Some(ts.clone());
            st_rec.last_model = Some(cfg.model.clone());
            st_rec.last_action = Some(action_str.clone());
            st_rec.updated_at = ts.clone();

            if let Err(e) = self
                .world
                .save_probe_state(slot, &st_rec, current.as_ref())
                .await
            {
                tracing::warn!(
                    vm_id = %slot.id,
                    error = %e,
                    "[plugin:openai-degraded] failed to persist slot state"
                );
                error_count += 1;
                slot_results[index] = json!({"vm_id": slot.id, "vm_name": slot.name, "email": slot.email,
                    "result": "error", "detail": "槽位已变更或探测结果保存失败"});
                continue;
            }
            drop(state_guard);
            if refresh_quota {
                let _ = self.world.refresh_openai_quota(&slot.id).await;
            }
            // Run totals describe individual probe outcomes. Slot totals use the confirmed status.
            match result_label {
                "normal" => normal_count += 1,
                "degraded" => degraded_count += 1,
                _ => error_count += 1,
            }

            slot_results[index] = json!({
                "vm_id": slot.id,
                "vm_name": slot.name,
                "email": slot.email,
                "result": result_label,
                "source": source,
                "status": st_rec.status,
                "detail": detail_str,
                "consecutive_degraded": st_rec.consecutive_degraded,
                "threshold": cfg.degraded_threshold,
                "action": action_str,
                "last_error": st_rec.last_error,
            });
        }

        let finished_at = self.now_iso();
        let probes: Vec<_> = slot_results
            .iter()
            .map(|r| {
                json!({
                    "vm_id": r["vm_id"], "source": r["source"], "detail": r["detail"],
                    "audio": cfg.probe_audio,
                })
            })
            .collect();
        let summary = json!({
            "method": "audio_probe",
            "probes": probes,
            "model": cfg.model,
            "total": targets.len(),
            "normal": normal_count,
            "degraded": degraded_count,
            "error": error_count,
            "switched_count": switched.len(),
            "switched": switched,
        });
        let run_rec = PluginRunRecord {
            id: format!("prun_{}", uuid::Uuid::new_v4().simple()),
            plugin_id: PLUGIN_ID.to_owned(),
            trigger_kind: trigger_kind.to_owned(),
            vm_id: single_vm_id.map(str::to_owned),
            started_at,
            finished_at: finished_at.clone(),
            total: targets.len() as i32,
            normal_count,
            degraded_count,
            error_count,
            switched_count: switched.len() as i32,
            summary: summary.clone(),
        };

        // An empty round (every running slot is healthy) only advances `last_run_at`; storing it
        // would push real runs out of the 168-row history and read as if everything was probed.
        let saved_run = if targets.is_empty() {
            run_rec
        } else {
            self.world.insert_run(&run_rec).await.unwrap_or(run_rec)
        };

        // Update plugin's last_run_at for batch runs (scheduled or manual all); single-slot probes
        // leave the hourly schedule timer untouched unless no batch run has occurred yet.
        if single_vm_id.is_none() {
            let _ = self
                .world
                .update_last_run(enabled, &cfg.to_json(), &finished_at, &summary)
                .await;
        }
        self.world.on_state_changed();

        Ok(OpenAiDegradedRunResult {
            run: saved_run,
            results: slot_results,
        })
    }
}

/// Compact projection of a [`PluginSlotStateRecord`] for VM list / detail API responses.
pub fn vm_degradation_view(rec: &PluginSlotStateRecord) -> Value {
    json!({
        "status": rec.status,
        "consecutive_degraded": rec.consecutive_degraded,
        "last_probe_at": rec.last_probe_at,
        "last_probe_result": rec.last_probe_result,
        "last_probe_detail": rec.last_probe_detail,
        "last_error": rec.last_error,
        "last_error_at": rec.last_error_at,
        "last_model": rec.last_model,
        "last_action": rec.last_action,
        "detection_source": rec.detection_source,
        "last_signals": rec.last_signals,
        "restricted": rec.restricted,
        "restricted_at": rec.restricted_at,
        "restricted_reason": rec.restricted_reason,
    })
}

pub fn vm_degradation_view_at(rec: &PluginSlotStateRecord, now_ms: i64) -> Value {
    let mut view = vm_degradation_view(rec);
    let warmup = active_recovery_warmup(rec, now_ms);
    if let Some(obj) = view.as_object_mut() {
        obj.insert(
            "warmup_max_concurrency".into(),
            json!(warmup.map(|w| w.max_concurrency)),
        );
        obj.insert(
            "warmup_until".into(),
            json!(warmup.map(|w| vm2_slot::util::iso_from_ms(w.until_ms))),
        );
        obj.insert("warmup_until_ms".into(), json!(warmup.map(|w| w.until_ms)));
    }
    view
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::collections::VecDeque;

    #[test]
    fn heard_digits_tolerate_spelling_but_not_wrong_answers() {
        for reply in [
            "742",
            "7, 4, 2.",
            " **742** \n",
            "Seven four two",
            "seven-four-two.",
            "七四二",
            "７４２",
            "听到的三个数字是：7、4、2。",
        ] {
            assert!(heard_probe_digits(reply), "{reply}");
        }
        for reply in [
            "",
            "none",
            "None.",
            "OK",
            "741",
            "247",
            "74",
            "7421",
            "7 4 2 1",
            "742 或 724",
            "someone often waits",
        ] {
            assert!(!heard_probe_digits(reply), "{reply}");
        }
    }

    #[test]
    fn config_defaults_and_validation_match_script() {
        let def = OpenAiDegradedConfig::default();
        assert_eq!(def.interval_sec, 3600);
        assert_eq!(def.model, "gpt-6.3-astra");
        assert_eq!(def.degraded_threshold, 3);
        assert_eq!(def.max_busy_retries, 2);
        assert!(def.auto_switch_proxy);
        assert!(def.passive_detect_enabled);
        assert!(def.scheduled_probe_enabled);
        // Auto-promotion is retired: the keys are no longer emitted.
        assert!(def.to_json().get("auto_promote_enabled").is_none());
        assert!(def.to_json().get("auto_promote_level").is_none());

        let patched = OpenAiDegradedConfig::apply_patch(
            &def,
            &json!({
                "interval_sec": 1800,
                "degraded_threshold": 4,
                "auto_switch_proxy": false,
                "scheduled_probe_enabled": false,
            }),
        )
        .unwrap();
        assert_eq!(patched.interval_sec, 1800);
        assert_eq!(patched.degraded_threshold, 4);
        assert!(!patched.auto_switch_proxy);
        assert!(!patched.scheduled_probe_enabled);

        assert!(OpenAiDegradedConfig::apply_patch(&def, &json!({ "interval_sec": 10 })).is_err());
        assert!(
            OpenAiDegradedConfig::apply_patch(&def, &json!({ "scheduled_probe_enabled": "no" }))
                .is_err()
        );
        assert!(
            OpenAiDegradedConfig::apply_patch(&def, &json!({ "model": "claude-opus" })).is_err()
        );
        for threshold in 0..3 {
            let config = json!({ "degraded_threshold": threshold });
            assert!(OpenAiDegradedConfig::apply_patch(&def, &config).is_err());
            assert_eq!(
                OpenAiDegradedConfig::from_stored(Some(&config)).degraded_threshold,
                3
            );
        }
        // Stored configs and older panels may still carry the retired keys: read and patch both
        // tolerate them without effect.
        let legacy =
            json!({ "interval_sec": 900, "auto_promote_enabled": true, "auto_promote_level": 10 });
        let parsed = OpenAiDegradedConfig::from_stored(Some(&legacy));
        assert_eq!(parsed.interval_sec, 900);
        assert!(parsed.to_json().get("auto_promote_level").is_none());
        assert_eq!(
            OpenAiDegradedConfig::apply_patch(&def, &legacy).unwrap(),
            OpenAiDegradedConfig {
                interval_sec: 900,
                ..def.clone()
            }
        );
    }

    #[test]
    fn probe_outcome_classification_covers_normal_degraded_and_transient() {
        let digits = ProbeAudio::builtin(AudioKind::Digits).unwrap();
        let classify = |res: &Value| classify_probe_outcome(res, &digits);
        let reply = |text: &str| {
            classify(&json!({
                "ok": true,
                "status": 200,
                "duration_ms": 321,
                "text": text,
                "usage": { "input_tokens": 88 },
                "debug": { "upstream_model": "gpt-6.3-astra" },
            }))
        };
        assert_eq!(
            reply("742"),
            ProbeOutcome::Normal {
                detail:
                    "200/听写正确 · 数字音频 · 听到「742」 · 输入 88 token · gpt-6.3-astra (321ms)"
                        .into()
            }
        );
        // A degraded account answers 200 and never heard the clip.
        assert_eq!(
            reply("none"),
            ProbeOutcome::Degraded {
                detail:
                    "200/听写错误 · 数字音频 · 听到「none」 · 输入 88 token · gpt-6.3-astra (321ms)"
                        .into()
            }
        );
        assert!(matches!(reply("123"), ProbeOutcome::Degraded { .. }));
        let rejected = |message: &str| {
            classify(&json!({
                "ok": false,
                "status": 400,
                "duration_ms": 110,
                "error": { "type": "invalid_request_error", "message": message }
            }))
        };
        assert_eq!(
            rejected("Audio input is not supported by this model."),
            ProbeOutcome::Degraded {
                detail: "400/AUDIO_REJECT · 数字音频 (110ms)".into()
            }
        );
        // Our own clip being refused says nothing about the account.
        for message in ["Audio is too short.", "Unsupported audio format", ""] {
            assert!(
                matches!(rejected(message), ProbeOutcome::TransientError { .. }),
                "{message}"
            );
        }
        assert_eq!(
            classify(&json!({
                "ok": false,
                "status": 200,
                "duration_ms": 210,
                "error": { "type": "upstream_error", "code": "upstream_error", "message": "response.failed" }
            })),
            ProbeOutcome::TransientError {
                error: "200/SSE_FAIL (210ms)".into(),
                retryable: false,
                is_busy: false,
            }
        );
        assert_eq!(
            classify(&json!({
                "ok": false,
                "status": 200,
                "duration_ms": 220,
                "error": { "type": "terminal_error", "code": "no_terminal_event", "message": "ended" }
            })),
            ProbeOutcome::TransientError {
                error: "incomplete SSE (220ms)".into(),
                retryable: false,
                is_busy: false,
            }
        );
        assert_eq!(
            classify(&json!({
                "ok": false,
                "status": 503,
                "duration_ms": 40,
                "error": { "code": "node_busy", "message": "pinned node vm-03 is busy" }
            })),
            ProbeOutcome::TransientError {
                error: "BUSY(503)".into(),
                retryable: true,
                is_busy: true,
            }
        );
        assert_eq!(
            classify(&json!({
                "ok": false,
                "status": 0,
                "duration_ms": 45_000,
                "error": { "code": "aborted", "message": "loopback /v1/responses timed out" }
            })),
            ProbeOutcome::TransientError {
                error: "loopback /v1/responses timed out".into(),
                retryable: true,
                is_busy: false,
            }
        );
    }

    #[test]
    fn pick_next_proxy_observes_the_shared_vm_limit_bounds() {
        for (limit, capacity) in [(0, 1), (1, 1), (5, 5), (33, 32)] {
            let mut proxy = ProxyCandidate {
                id: "px-1".into(),
                host: "proxy.example".into(),
                port: 1080,
                bind_limit: limit,
                bound_count: capacity - 1,
                ..Default::default()
            };
            assert!(pick_next_proxy(None, std::slice::from_ref(&proxy), &[]).is_some());
            proxy.bound_count = capacity;
            assert!(
                pick_next_proxy(None, &[proxy], &[]).is_none(),
                "limit {limit}"
            );
        }
    }

    #[test]
    fn pick_next_proxy_prefers_untried_then_least_recently_tried_and_least_loaded() {
        let proxies = vec![
            ProxyCandidate {
                id: "px-1".into(),
                host: "1.1.1.1".into(),
                port: 1080,
                running_vms: 0,
                bound_count: 1,
                bind_limit: 5,
                ..Default::default()
            },
            ProxyCandidate {
                id: "px-2".into(),
                host: "2.2.2.2".into(),
                port: 1080,
                running_vms: 2,
                bound_count: 2,
                bind_limit: 5,
                ..Default::default()
            },
            ProxyCandidate {
                id: "px-3".into(),
                host: "3.3.3.3".into(),
                port: 1080,
                running_vms: 1,
                bound_count: 1,
                bind_limit: 5,
                ..Default::default()
            },
            ProxyCandidate {
                id: "px-full".into(),
                host: "0.0.0.1".into(),
                port: 1080,
                running_vms: 0,
                bound_count: 5,
                bind_limit: 5,
                ..Default::default()
            },
        ];
        // px-1 is current, px-full is at bind_limit, px-3 has fewer running_vms than px-2.
        let picked = pick_next_proxy(Some("px-1"), &proxies, &["px-1".into()]).unwrap();
        assert_eq!(picked.id, "px-3");

        // Once px-3 is tried, untried px-2 wins even though px-2 has more running_vms.
        let picked2 =
            pick_next_proxy(Some("px-1"), &proxies, &["px-1".into(), "px-3".into()]).unwrap();
        assert_eq!(picked2.id, "px-2");

        // When all are tried, oldest-tried (px-3 at index 1 vs px-2 at index 2) wins.
        let picked3 = pick_next_proxy(
            Some("px-1"),
            &proxies,
            &["px-1".into(), "px-3".into(), "px-2".into()],
        )
        .unwrap();
        assert_eq!(picked3.id, "px-3");

        let tried = ["px-3".into(), "px-2".into(), "px-3".into()];
        assert_eq!(
            pick_next_proxy(Some("px-1"), &proxies, &tried).unwrap().id,
            "px-2"
        );
    }

    #[derive(Default)]
    struct FakeWorldState {
        slots: Vec<OpenAiSlotInfo>,
        proxies: Vec<ProxyCandidate>,
        plugin: Option<PluginRecord>,
        slot_states: HashMap<String, PluginSlotStateRecord>,
        runs: Vec<PluginRunRecord>,
        probe_replies: HashMap<String, VecDeque<Value>>,
        seen_sessions: Vec<(String, String)>,
        questions: Vec<(String, String, String, u64)>,
        custom_audio: Option<PluginRecord>,
        /// `(prompt, audio_url)` of every audio probe.
        clips: Vec<(String, String)>,
        pause_audio: Option<Arc<tokio::sync::Notify>>,
        pause_question: Option<Arc<tokio::sync::Notify>>,
        pending_read: Option<(
            tokio::sync::OwnedSemaphorePermit,
            tokio::sync::oneshot::Receiver<()>,
        )>,
        level_calls: Vec<(String, Option<u8>)>,
        switch_calls: Vec<(String, Option<String>, String)>,
        /// Proxies that refuse every switch.
        refusing_proxies: Vec<String>,
        quota_refresh_calls: Vec<String>,
        restrict_calls: Vec<(String, bool, Option<String>)>,
        image_policy_changes: Vec<bool>,
        changes: usize,
    }

    struct FakeWorld {
        st: Mutex<FakeWorldState>,
    }

    impl FakeWorld {
        fn new(st: FakeWorldState) -> Arc<Self> {
            Arc::new(Self { st: Mutex::new(st) })
        }
    }

    impl OpenAiDegradedWorld for FakeWorld {
        fn list_openai_slots(&self) -> BoxFut<'_, Vec<OpenAiSlotInfo>> {
            let v = self.st.lock().slots.clone();
            Box::pin(async move { v })
        }

        fn list_healthy_proxies(&self) -> BoxFut<'_, Vec<ProxyCandidate>> {
            let v = self.st.lock().proxies.clone();
            Box::pin(async move { v })
        }

        fn binding_matches(&self, slot: &OpenAiSlotInfo) -> bool {
            self.st
                .lock()
                .slots
                .iter()
                .any(|s| s.id == slot.id && s.binding == slot.binding)
        }

        fn probe_slot<'a>(
            &'a self,
            vm_id: &'a str,
            model: &'a str,
            session_id: &'a str,
            timeout_ms: u64,
            prompt: &'a str,
            audio: Option<&'a Value>,
        ) -> BoxFut<'a, Value> {
            let mut st = self.st.lock();
            st.seen_sessions
                .push((vm_id.to_owned(), session_id.to_owned()));
            let pause = match audio {
                Some(block) => {
                    let url = block["audio_url"].as_str().unwrap_or_default();
                    st.clips.push((prompt.into(), url.into()));
                    st.pause_audio.take()
                }
                None => {
                    st.questions
                        .push((vm_id.into(), model.into(), prompt.into(), timeout_ms));
                    st.pause_question.take()
                }
            };
            let reply = st
                .probe_replies
                .get_mut(vm_id)
                .and_then(VecDeque::pop_front)
                .unwrap_or_else(
                    || json!({ "ok": true, "status": 200, "duration_ms": 50, "text": "742" }),
                );
            Box::pin(async move {
                if let Some(pause) = pause {
                    pause.notified().await;
                }
                reply
            })
        }

        fn set_schedule_level<'a>(
            &'a self,
            vm_id: &'a str,
            level: Option<u8>,
        ) -> BoxFut<'a, Result<(), String>> {
            let mut st = self.st.lock();
            st.level_calls.push((vm_id.to_owned(), level));
            if let Some(s) = st.slots.iter_mut().find(|s| s.id == vm_id) {
                s.schedule_level = level;
            }
            Box::pin(async { Ok(()) })
        }

        fn switch_proxy<'a>(
            &'a self,
            slot: &'a OpenAiSlotInfo,
            old_proxy_id: Option<&'a str>,
            new_proxy_id: &'a str,
        ) -> BoxFut<'a, Result<(), String>> {
            let vm_id = slot.id.as_str();
            let mut st = self.st.lock();
            st.switch_calls.push((
                vm_id.to_owned(),
                old_proxy_id.map(str::to_owned),
                new_proxy_id.to_owned(),
            ));
            if st.refusing_proxies.iter().any(|id| id == new_proxy_id) {
                return Box::pin(async { Err("bind_limit".to_owned()) });
            }
            if let Some(s) = st.slots.iter_mut().find(|s| s.id == vm_id) {
                s.proxy_id = Some(new_proxy_id.to_owned());
            }
            if let Some(p) = st.proxies.iter_mut().find(|p| p.id == new_proxy_id) {
                p.running_vms += 1;
                p.bound_count += 1;
            }
            Box::pin(async { Ok(()) })
        }

        fn refresh_openai_quota<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, Result<(), String>> {
            self.st.lock().quota_refresh_calls.push(vm_id.to_owned());
            Box::pin(async { Ok(()) })
        }

        fn publish_image_policy(&self, pause: bool) {
            self.st.lock().image_policy_changes.push(pause);
        }

        fn publish_degradation(&self, rec: &PluginSlotStateRecord) {
            self.st.lock().restrict_calls.push((
                rec.vm_id.clone(),
                rec.restricted,
                rec.restricted_reason.clone(),
            ));
        }

        fn load_plugin(&self) -> BoxFut<'_, Result<Option<PluginRecord>, String>> {
            let r = self.st.lock().plugin.clone();
            Box::pin(async move { Ok(r) })
        }

        fn save_plugin<'a>(&'a self, rec: &'a PluginRecord) -> BoxFut<'a, Result<(), String>> {
            let mut st = self.st.lock();
            if rec.id == CUSTOM_AUDIO_ID {
                st.custom_audio = Some(rec.clone());
            } else {
                st.plugin = Some(rec.clone());
            }
            Box::pin(async { Ok(()) })
        }

        fn load_custom_audio(&self) -> BoxFut<'_, Result<Option<PluginRecord>, String>> {
            let r = self.st.lock().custom_audio.clone();
            Box::pin(async move { Ok(r) })
        }

        fn update_last_run<'a>(
            &'a self,
            default_enabled: bool,
            default_config: &'a Value,
            last_run_at: &'a str,
            summary: &'a Value,
        ) -> BoxFut<'a, Result<(), String>> {
            let mut st = self.st.lock();
            let entry = st.plugin.get_or_insert_with(|| PluginRecord {
                id: PLUGIN_ID.to_owned(),
                enabled: default_enabled,
                config: default_config.clone(),
                ..Default::default()
            });
            entry.last_run_at = Some(last_run_at.to_owned());
            entry.last_run_summary = Some(summary.clone());
            Box::pin(async { Ok(()) })
        }

        fn load_slot_states(
            &self,
        ) -> BoxFut<'_, Result<HashMap<String, PluginSlotStateRecord>, String>> {
            Box::pin(async move { Ok(self.st.lock().slot_states.clone()) })
        }

        // A per-slot probe read, not the whole-table read that picks the targets.
        fn get_slot_state<'a>(
            &'a self,
            vm_id: &'a str,
        ) -> BoxFut<'a, Result<Option<PluginSlotStateRecord>, String>> {
            let pending = self.st.lock().pending_read.take();
            Box::pin(async move {
                if let Some((connection, ready)) = pending {
                    ready.await.unwrap();
                    drop(connection);
                }
                Ok(self.st.lock().slot_states.get(vm_id).cloned())
            })
        }

        fn save_slot_state<'a>(
            &'a self,
            rec: &'a PluginSlotStateRecord,
        ) -> BoxFut<'a, Result<(), String>> {
            self.st
                .lock()
                .slot_states
                .insert(rec.vm_id.clone(), rec.clone());
            Box::pin(async { Ok(()) })
        }

        fn save_probe_state<'a>(
            &'a self,
            slot: &'a OpenAiSlotInfo,
            rec: &'a PluginSlotStateRecord,
            expected: Option<&'a PluginSlotStateRecord>,
        ) -> BoxFut<'a, Result<(), String>> {
            assert!(self.binding_matches(slot));
            assert_eq!(self.st.lock().slot_states.get(&slot.id), expected);
            Box::pin(async move {
                self.save_slot_state(rec).await?;
                if rec.restricted != expected.is_some_and(|r| r.restricted)
                    || needs_recovery(rec) != expected.is_some_and(needs_recovery)
                {
                    self.publish_degradation(rec);
                }
                Ok(())
            })
        }

        fn insert_run<'a>(
            &'a self,
            rec: &'a PluginRunRecord,
        ) -> BoxFut<'a, Result<PluginRunRecord, String>> {
            let r = rec.clone();
            self.st.lock().runs.insert(0, r.clone());
            Box::pin(async move { Ok(r) })
        }

        fn list_runs(&self, limit: i64) -> BoxFut<'_, Result<Vec<PluginRunRecord>, String>> {
            let v: Vec<_> = self
                .st
                .lock()
                .runs
                .iter()
                .take(limit.max(1) as usize)
                .cloned()
                .collect();
            Box::pin(async move { Ok(v) })
        }

        fn on_state_changed(&self) {
            self.st.lock().changes += 1;
        }
    }

    #[tokio::test]
    async fn normal_keeps_level_transient_preserves_status_and_three_degraded_rotates_proxy() {
        let mut replies = HashMap::new();
        replies.insert(
            "vm-03".to_owned(),
            VecDeque::from(vec![
                // Run 1: normal -> schedule_level untouched
                json!({ "ok": true, "status": 200, "duration_ms": 100, "text": "742" }),
                // Run 2: 3 consecutive 503 node_busy (exhausts 2 retries) -> transient error, status stays normal!
                json!({ "ok": false, "status": 503, "duration_ms": 10, "error": { "code": "node_busy", "message": "busy" } }),
                json!({ "ok": false, "status": 503, "duration_ms": 10, "error": { "code": "node_busy", "message": "busy" } }),
                json!({ "ok": false, "status": 503, "duration_ms": 10, "error": { "code": "node_busy", "message": "busy" } }),
                // Run 3: degraded #1 (400)
                json!({ "ok": false, "status": 400, "duration_ms": 90, "error": { "message": "Audio input is not supported by this model." } }),
                // Run 4: degraded #2 (audio accepted, wrong answer)
                json!({ "ok": true, "status": 200, "text": "742" }),
                json!({ "ok": true, "status": 200, "text": "210" }),
                // Run 5: degraded #3 -> rotates proxy, resets streak to 0, refreshes quota (level kept)
                json!({ "ok": false, "status": 400, "duration_ms": 95, "error": { "message": "Audio input is not supported by this model." } }),
            ]),
        );

        let world = FakeWorld::new(FakeWorldState {
            plugin: Some(enabled_plugin()),
            slots: vec![OpenAiSlotInfo {
                id: "vm-03".into(),
                name: "codex-03".into(),
                email: Some("c3@example.com".into()),
                status: "running".into(),
                schedulable: true,
                proxy_id: Some("px-old".into()),
                proxy_host: Some("10.0.0.1".into()),
                proxy_port: Some(1080),
                schedule_level: Some(5),
                ..Default::default()
            }],
            proxies: vec![
                ProxyCandidate {
                    id: "px-old".into(),
                    host: "10.0.0.1".into(),
                    port: 1080,
                    running_vms: 1,
                    bound_count: 1,
                    bind_limit: 5,
                    ..Default::default()
                },
                ProxyCandidate {
                    id: "px-new".into(),
                    host: "10.0.0.2".into(),
                    port: 1080,
                    label: Some("us-east".into()),
                    running_vms: 0,
                    bound_count: 0,
                    bind_limit: 5,
                    ..Default::default()
                },
            ],
            probe_replies: replies,
            ..Default::default()
        });

        let clock_ms = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let c = Arc::clone(&clock_ms);
        let mon = OpenAiDegradedMonitor::with_delays(
            world.clone(),
            Arc::new(move || c.load(Ordering::SeqCst)),
            RetryDelays {
                busy: Duration::ZERO,
                transport: Duration::ZERO,
            },
        );

        // Run 1: Normal -> status=normal, streak=0, manual schedule_level 5 untouched
        let r1 = mon.run_now(Some("vm-03")).await.unwrap();
        assert_eq!(r1.run.normal_count, 1);
        {
            let st = world.st.lock();
            let s = st.slot_states.get("vm-03").unwrap();
            assert_eq!(s.status, "normal");
            assert_eq!(s.consecutive_degraded, 0);
            assert_eq!(s.last_action.as_deref(), Some("-"));
            assert!(
                st.level_calls.is_empty(),
                "normal probe must not write schedule_level"
            );
            assert_eq!(st.slots[0].schedule_level, Some(5));
            assert!(st.seen_sessions[0].1.starts_with("audio-probe-vm-03-"));
        }

        // Run 2: Transient 503 busy (retries 2x -> 3 total attempts) -> status STAYS normal, error stored separately
        let r2 = mon.run_now(Some("vm-03")).await.unwrap();
        assert_eq!(r2.run.error_count, 1);
        {
            let st = world.st.lock();
            let s = st.slot_states.get("vm-03").unwrap();
            assert_eq!(
                s.status, "normal",
                "transient error must not overwrite normal status"
            );
            assert_eq!(s.consecutive_degraded, 0);
            assert_eq!(s.last_probe_result.as_deref(), Some("error"));
            assert_eq!(s.last_error.as_deref(), Some("BUSY(503)"));
            assert_eq!(st.seen_sessions.len(), 4); // 1 from run1 + 3 attempts in run2
            // Every retry used a fresh unique session id
            let unique_sids: std::collections::HashSet<_> = st
                .seen_sessions
                .iter()
                .map(|(_, sid)| sid.as_str())
                .collect();
            assert_eq!(unique_sids.len(), 4);
        }

        // Run 3 & 4: Degraded streak 1 and 2 (below threshold 3 -> no proxy switch yet)
        let _ = mon.run_now(Some("vm-03")).await.unwrap();
        assert_eq!(world.st.lock().slot_states["vm-03"].consecutive_degraded, 1);
        assert_eq!(world.st.lock().slot_states["vm-03"].status, "normal");
        assert!(world.st.lock().switch_calls.is_empty());

        // Below threshold, a regular probe only asks the question when explicitly configured.
        mon.update(&json!({"config":{"test_question_on_normal":true}}))
            .await
            .unwrap();
        let _ = mon.run_now(Some("vm-03")).await.unwrap();
        assert_eq!(world.st.lock().slot_states["vm-03"].consecutive_degraded, 2);
        assert_eq!(world.st.lock().slot_states["vm-03"].status, "normal");
        assert!(world.st.lock().switch_calls.is_empty());

        // Run 5: Degraded #3 -> auto switch proxy px-old -> px-new, reset streak=0, refresh quota,
        // manual schedule_level 5 kept
        let r5 = mon.run_now(Some("vm-03")).await.unwrap();
        assert_eq!(r5.run.degraded_count, 1);
        assert_eq!(r5.run.switched_count, 1);
        {
            let st = world.st.lock();
            let s = st.slot_states.get("vm-03").unwrap();
            assert_eq!(s.status, "degraded");
            assert_eq!(s.consecutive_degraded, 0);
            assert!(
                s.last_action
                    .as_deref()
                    .unwrap()
                    .starts_with("SWAPPED (px-old -> px-new")
            );
            assert_eq!(
                st.switch_calls,
                vec![("vm-03".into(), Some("px-old".into()), "px-new".into())]
            );
            assert!(
                st.level_calls.is_empty(),
                "proxy rotation must not reset schedule_level"
            );
            assert_eq!(st.slots[0].schedule_level, Some(5));
            assert!(!s.last_action.as_deref().unwrap().contains("LEVEL"));
            assert_eq!(st.quota_refresh_calls, vec!["vm-03".to_owned()]);
            assert_eq!(s.switches.len(), 1);
        }
    }

    #[tokio::test]
    async fn scheduled_run_respects_enabled_and_interval_sec() {
        let world = FakeWorld::new(FakeWorldState {
            slots: vec![OpenAiSlotInfo {
                id: "vm-04".into(),
                name: "codex-04".into(),
                status: "running".into(),
                schedulable: true,
                ..Default::default()
            }],
            ..Default::default()
        });
        let clock_ms = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let c = Arc::clone(&clock_ms);
        let mon = OpenAiDegradedMonitor::with_delays(
            world.clone(),
            Arc::new(move || c.load(Ordering::SeqCst)),
            RetryDelays {
                busy: Duration::ZERO,
                transport: Duration::ZERO,
            },
        );

        // Disabled by default -> skipped.
        assert!(mon.maybe_run_scheduled().await.is_none());

        // Enable with 3600s interval -> first scheduled tick runs immediately.
        let _ = mon
            .update(&json!({ "enabled": true, "config": { "interval_sec": 3600 } }))
            .await
            .unwrap();
        assert!(mon.maybe_run_scheduled().await.is_some());

        // 1800s later -> not due yet.
        clock_ms.fetch_add(1_800_000, Ordering::SeqCst);
        assert!(mon.maybe_run_scheduled().await.is_none());

        // 3600s later -> runs again.
        clock_ms.fetch_add(1_800_000, Ordering::SeqCst);
        assert!(mon.maybe_run_scheduled().await.is_some());
    }

    #[tokio::test]
    async fn passive_three_consecutive_degraded_restricts_until_manual_recovery() {
        let world = FakeWorld::new(FakeWorldState {
            slots: vec![OpenAiSlotInfo {
                id: "vm-pass".into(),
                name: "codex-pass".into(),
                status: "running".into(),
                schedulable: true,
                ..Default::default()
            }],
            ..Default::default()
        });
        let clock_ms = Arc::new(std::sync::atomic::AtomicI64::new(1_770_000_000_000));
        let c = Arc::clone(&clock_ms);
        let mon = OpenAiDegradedMonitor::with_delays(
            world.clone(),
            Arc::new(move || c.load(Ordering::SeqCst)),
            RetryDelays {
                busy: Duration::ZERO,
                transport: Duration::ZERO,
            },
        );

        let mk_obs = |degraded: bool| PassiveDegradationInput {
            vm_id: "vm-pass".into(),
            degraded,
            model: "gpt-6.3-astra".into(),
            detail: if degraded {
                "top_p=0.98 + safety-buffering absent".into()
            } else {
                "safety-buffering=true + top_p=1.0".into()
            },
            signals: json!({
                "degraded": degraded,
                "safety_buffering_enabled": if degraded { Value::Null } else { Value::Bool(true) },
                "observed_top_p": if degraded { 0.98 } else { 1.0 },
            }),
        };

        // Passive detection requires the plugin master switch `enabled = true`.
        assert!(
            mon.record_passive_observation(mk_obs(true))
                .await
                .unwrap()
                .is_none()
        );
        mon.update(&json!({ "enabled": true })).await.unwrap();

        for initial_status in ["unknown", "normal"] {
            for count in 1..=2 {
                let hit = mon
                    .record_passive_observation(mk_obs(true))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(hit.consecutive_degraded, count);
                assert_eq!(hit.status, initial_status);
                assert_eq!(hit.detection_source.as_deref(), Some("passive"));
                assert_eq!(hit.last_probe_result.as_deref(), Some("degraded"));
                assert_eq!(
                    scheduled_eligible("running", Some(&hit)),
                    initial_status == "unknown"
                );
                assert!(!needs_recovery(&hit));
            }
            assert!(world.st.lock().restrict_calls.is_empty());
            let ok = mon
                .record_passive_observation(mk_obs(false))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ok.status, "normal");
            assert_eq!(ok.last_action.as_deref(), Some("PASSIVE_OK"));
            assert_eq!(ok.consecutive_degraded, 0);
            assert!(!ok.restricted);
        }

        // 3 consecutive degraded observations -> transitions to restricted and notifies scheduler.
        for _ in 0..3 {
            mon.record_passive_observation(mk_obs(true)).await.unwrap();
        }
        {
            let st = world.st.lock();
            let rec = st.slot_states.get("vm-pass").unwrap();
            assert_eq!(rec.status, "degraded");
            assert_eq!(rec.consecutive_degraded, 3);
            assert!(rec.restricted);
            assert_eq!(rec.restricted_reason.as_deref(), Some("openai_degraded"));
            assert_eq!(
                st.restrict_calls,
                vec![("vm-pass".into(), true, Some("openai_degraded".into()))]
            );
        }

        // Subsequent normal observation (e.g. from test traffic) resets streak but preserves manual-recovery restriction!
        let s_after = mon
            .record_passive_observation(mk_obs(false))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s_after.status, "degraded");
        assert_eq!(s_after.consecutive_degraded, 0);
        assert!(
            s_after.restricted,
            "active openai_degraded restriction must wait for manual recovery"
        );

        // Manual recovery clears restriction and restores scheduling.
        let recov = mon.recover_slot("vm-pass").await.unwrap();
        assert_eq!(recov["recovered"], true);
        assert_eq!(recov["was_restricted"], true);
        {
            let st = world.st.lock();
            let rec = st.slot_states.get("vm-pass").unwrap();
            assert_eq!(rec.status, "normal");
            assert!(!rec.restricted);
            assert_eq!(rec.restricted_reason, None);
            assert_eq!(rec.consecutive_degraded, 0);
            assert_eq!(rec.detection_source.as_deref(), Some("manual_recover"));
            assert_eq!(
                st.restrict_calls.last(),
                Some(&("vm-pass".into(), false, None))
            );
        }

        // A verdict without a gate still needs immediate publication, including recovery.
        mon.update(&json!({"config":{"restrict_on_degraded":false}}))
            .await
            .unwrap();
        for _ in 0..3 {
            mon.record_passive_observation(mk_obs(true)).await.unwrap();
        }
        {
            let st = world.st.lock();
            assert_eq!(st.slot_states["vm-pass"].status, "degraded");
            assert!(!st.slot_states["vm-pass"].restricted);
            assert_eq!(st.restrict_calls.len(), 3);
        }
        mon.record_passive_observation(mk_obs(false)).await.unwrap();
        assert_eq!(world.st.lock().slot_states["vm-pass"].status, "degraded");
        mon.recover_slot("vm-pass").await.unwrap();
        assert_eq!(world.st.lock().restrict_calls.len(), 4);

        // Disabling `passive_detect_enabled` turns off passive recording.
        let _ = mon
            .update(&json!({ "config": { "passive_detect_enabled": false } }))
            .await
            .unwrap();
        assert!(
            mon.record_passive_observation(mk_obs(true))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn manual_hold_reaches_the_scheduler_and_only_an_administrator_lifts_it() {
        let world = FakeWorld::new(FakeWorldState {
            slots: vec![slot("vm-h", "running")],
            plugin: Some(enabled_plugin()),
            ..Default::default()
        });
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_770_000_000_000));
        let mon = zero_delay_monitor(world.clone(), &clock);
        let hold = Some(MANUAL_RESTRICTION.to_owned());

        mon.apply_manual_review("vm-h", true).await.unwrap();
        assert_eq!(
            world.st.lock().restrict_calls,
            vec![("vm-h".into(), true, hold.clone())]
        );

        for degraded in [true, true, true, false] {
            mon.record_passive_observation(PassiveDegradationInput {
                vm_id: "vm-h".into(),
                degraded,
                model: "gpt-6.3-astra".into(),
                detail: "passive".into(),
                signals: json!({}),
            })
            .await
            .unwrap();
        }
        assert_eq!(world.st.lock().slot_states["vm-h"].restricted_reason, hold);

        let noted = mon
            .note_suspected_recovery("vm-h", "gpt-6.3-astra", "match", &json!({}), "t")
            .await
            .unwrap();
        assert!(noted);
        {
            let st = world.st.lock();
            let rec = &st.slot_states["vm-h"];
            assert!(rec.restricted);
            assert_eq!(
                crate::dubias_fingerprint::is_manual_suspected(Some(rec)),
                (true, Some("t".to_owned()))
            );
        }

        mon.apply_manual_review("vm-h", false).await.unwrap();
        let st = world.st.lock();
        assert!(!st.slot_states["vm-h"].restricted);
        assert_eq!(
            st.restrict_calls.last(),
            Some(&("vm-h".into(), false, None))
        );
    }

    fn enabled_plugin() -> PluginRecord {
        PluginRecord {
            id: PLUGIN_ID.into(),
            enabled: true,
            config: json!({}),
            ..Default::default()
        }
    }

    fn state(vm_id: &str, status: &str, restricted: bool, streak: i32) -> PluginSlotStateRecord {
        PluginSlotStateRecord {
            plugin_id: PLUGIN_ID.into(),
            vm_id: vm_id.into(),
            status: status.into(),
            consecutive_degraded: streak,
            restricted,
            restricted_reason: restricted.then(|| RESTRICT_REASON_OPENAI_DEGRADED.to_owned()),
            ..Default::default()
        }
    }

    fn slot(id: &str, status: &str) -> OpenAiSlotInfo {
        OpenAiSlotInfo {
            id: id.into(),
            name: id.into(),
            status: status.into(),
            schedulable: true,
            ..Default::default()
        }
    }

    fn zero_delay_monitor(
        world: Arc<FakeWorld>,
        clock_ms: &Arc<std::sync::atomic::AtomicI64>,
    ) -> OpenAiDegradedMonitor {
        let c = Arc::clone(clock_ms);
        OpenAiDegradedMonitor::with_delays(
            world,
            Arc::new(move || c.load(Ordering::SeqCst)),
            RetryDelays {
                busy: Duration::ZERO,
                transport: Duration::ZERO,
            },
        )
    }

    fn probed_ids(world: &FakeWorld) -> Vec<String> {
        let mut ids: Vec<String> = world
            .st
            .lock()
            .seen_sessions
            .iter()
            .map(|(vid, _)| vid.clone())
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    /// Scheduled rounds probe only degraded / restricted / never-probed running slots; manual
    /// "run all" and single-slot runs keep probing normal slots.
    #[tokio::test]
    async fn scheduled_round_targets_only_degraded_restricted_and_unprobed_slots() {
        let mut states = HashMap::new();
        for rec in [
            state("vm-normal", "normal", false, 0),
            state("vm-degraded", "degraded", false, 1),
            // Legacy passive normal with an active restriction is still due for a re-check.
            state("vm-restricted-normal", "normal", true, 0),
            state("vm-restricted-degraded", "degraded", true, 3),
            state("vm-unknown", "unknown", false, 0),
            state("vm-stopped-degraded", "degraded", false, 2),
        ] {
            states.insert(rec.vm_id.clone(), rec);
        }
        let world = FakeWorld::new(FakeWorldState {
            slots: vec![
                slot("vm-normal", "running"),
                slot("vm-degraded", "running"),
                slot("vm-restricted-normal", "running"),
                slot("vm-restricted-degraded", "running"),
                slot("vm-unknown", "running"),
                slot("vm-no-row", "running"),
                slot("vm-stopped-degraded", "stopped"),
            ],
            slot_states: states,
            // Every probe fails transiently so slot states (and eligibility) stay put between runs.
            probe_replies: HashMap::new(),
            ..Default::default()
        });
        {
            let mut st = world.st.lock();
            let ids: Vec<String> = st.slots.iter().map(|s| s.id.clone()).collect();
            for id in ids {
                st.probe_replies.insert(
                    id,
                    VecDeque::from(vec![
                        json!({ "ok": false, "status": 0, "error": { "code": "preflight", "message": "x" } });
                        8
                    ]),
                );
            }
        }
        let clock_ms = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let mon = zero_delay_monitor(world.clone(), &clock_ms);
        let _ = mon
            .update(&json!({ "enabled": true, "config": { "interval_sec": 300 } }))
            .await
            .unwrap();

        // Detail exposes the same target set the scheduled round will probe.
        let detail = mon.detail(10).await.unwrap();
        assert_eq!(detail["scheduled_target_count"], 5);
        let eligible: HashMap<String, bool> = detail["slots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                (
                    v["vm_id"].as_str().unwrap().to_owned(),
                    v["scheduled_eligible"].as_bool().unwrap(),
                )
            })
            .collect();
        assert!(!eligible["vm-normal"]);
        assert!(!eligible["vm-stopped-degraded"]);
        assert!(eligible["vm-restricted-normal"]);
        assert!(eligible["vm-no-row"]);

        let expected_scheduled = vec![
            "vm-degraded".to_owned(),
            "vm-no-row".to_owned(),
            "vm-restricted-degraded".to_owned(),
            "vm-restricted-normal".to_owned(),
            "vm-unknown".to_owned(),
        ];
        let res = mon
            .maybe_run_scheduled()
            .await
            .expect("due scheduled round");
        assert_eq!(res.run.trigger_kind, "scheduled");
        assert_eq!(res.run.total, 5);
        assert_eq!(probed_ids(&world), expected_scheduled);

        // Manual "run all" skips the healthy slot too and keeps degraded / restricted / unprobed.
        world.st.lock().seen_sessions.clear();
        let manual = mon.run_now(None).await.unwrap();
        assert_eq!(manual.run.total, 5);
        assert_eq!(probed_ids(&world), expected_scheduled);

        // Single-slot manual test probes a normal slot.
        world.st.lock().seen_sessions.clear();
        let single = mon.run_now(Some("vm-normal")).await.unwrap();
        assert_eq!(single.run.total, 1);
        assert_eq!(probed_ids(&world), vec!["vm-normal".to_owned()]);
    }

    /// Scheduled probe normal on a restricted slot releases the restriction (scheduler notified)
    /// and keeps the manual schedule level; the slot then leaves the scheduled rounds.
    #[tokio::test]
    async fn scheduled_probe_normal_releases_restriction_and_keeps_level() {
        let mut states = HashMap::new();
        let mut restricted = state("vm-r", "degraded", true, 3);
        restricted.restricted_at = Some("2026-12-20T00:00:00.000Z".into());
        states.insert("vm-r".to_owned(), restricted);
        states.insert("vm-d".to_owned(), state("vm-d", "degraded", false, 1));
        let mut s_r = slot("vm-r", "running");
        s_r.schedule_level = Some(5);
        let mut s_d = slot("vm-d", "running");
        s_d.schedule_level = Some(7);
        let world = FakeWorld::new(FakeWorldState {
            slots: vec![s_r, s_d],
            slot_states: states,
            probe_replies: ["vm-r", "vm-d"]
                .into_iter()
                .map(|id| {
                    (
                        id.to_owned(),
                        VecDeque::from([
                            json!({"ok":true,"status":200,"text":"742"}),
                            json!({"ok":true,"status":200,"text":"答案是 21 个。"}),
                        ]),
                    )
                })
                .collect(),
            ..Default::default()
        });
        let clock_ms = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let mon = zero_delay_monitor(world.clone(), &clock_ms);
        let initial = mon.detail(1).await.unwrap();
        assert_eq!(initial["slots"][0]["image_key_available"], true);
        let paused = mon
            .update(&json!({ "enabled": true, "config": {
                "interval_sec": 300, "restrict_images_on_degraded": true,
                "recovery_warmup_concurrency": 1,
            } }))
            .await
            .unwrap();
        assert_eq!(paused["slots"][0]["image_key_available"], false);
        assert_eq!(paused["slots"][0]["schedulable"], true);
        assert_eq!(paused["slots"][1]["restricted"], false);
        assert_eq!(paused["config"]["restrict_images_on_degraded"], true);
        assert_eq!(initial["config"]["restrict_images_on_degraded"], false);
        assert_eq!(world.st.lock().image_policy_changes, [true]);
        assert!(
            mon.update(&json!({"config":{"restrict_images_on_degraded":1}}))
                .await
                .is_err()
        );
        let disabled = mon.update(&json!({"enabled":false})).await.unwrap();
        assert_eq!(disabled["slots"][0]["image_key_available"], true);
        mon.update(&json!({"enabled":true})).await.unwrap();
        assert_eq!(world.st.lock().image_policy_changes, [true, false, true]);
        let res = mon
            .maybe_run_scheduled()
            .await
            .expect("due scheduled round");
        assert_eq!(res.run.normal_count, 2);
        {
            let st = world.st.lock();
            assert_eq!(st.questions.len(), 2);
            assert_eq!(st.seen_sessions.len(), 4);
            assert!(
                st.questions
                    .iter()
                    .all(|(_, _, text, _)| text.contains("五角星形") && !text.contains("21"))
            );
            let r = &st.slot_states["vm-r"];
            assert_eq!(r.status, "normal");
            assert!(!r.restricted, "probe normal must release the restriction");
            assert_eq!(r.restricted_at, None);
            assert_eq!(r.restricted_reason, None);
            assert_eq!(r.last_action.as_deref(), Some("AUTO_RECOVER"));
            assert!(st.slots[0].schedulable);
            assert_eq!(
                active_recovery_warmup(r, clock_ms.load(Ordering::SeqCst))
                    .unwrap()
                    .max_concurrency,
                1
            );
            assert_eq!(st.restrict_calls.len(), 2);
            for id in ["vm-r", "vm-d"] {
                assert!(st.restrict_calls.contains(&(id.into(), false, None)));
            }
            assert!(
                st.level_calls.is_empty(),
                "probe normal must not write schedule_level"
            );
            assert_eq!(st.slots[0].schedule_level, Some(5));
            assert_eq!(st.slots[1].schedule_level, Some(7));
            // Both recoveries update the weight, only the first lifts a gate.
            assert!(!st.slot_states["vm-d"].restricted);
        }

        // Both are normal now: the next due round has no targets and records no run row.
        let runs_before = world.st.lock().runs.len();
        world.st.lock().seen_sessions.clear();
        clock_ms.fetch_add(300_000, Ordering::SeqCst);
        let empty = mon
            .maybe_run_scheduled()
            .await
            .expect("due scheduled round");
        assert_eq!(empty.run.total, 0);
        assert!(world.st.lock().seen_sessions.is_empty());
        assert_eq!(world.st.lock().runs.len(), runs_before);
        // ...but still advances the timer so the 30s leader tick does not re-run it.
        assert!(mon.maybe_run_scheduled().await.is_none());
    }

    #[tokio::test]
    async fn optional_question_config_roundtrips_and_applies_to_both_paths() {
        let world = FakeWorld::new(FakeWorldState {
            plugin: Some(enabled_plugin()),
            slots: vec![slot("vm", "running")],
            ..Default::default()
        });
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let mon = zero_delay_monitor(world.clone(), &clock);
        assert_eq!(mon.run_now(None).await.unwrap().run.normal_count, 1);
        assert_eq!(world.st.lock().seen_sessions.len(), 1);
        for config in [
            json!({"test_question_on_normal":1}),
            json!({"custom_question":{"name":"叮咚鸡"}}),
            json!({"custom_question":{"name":"题","prompt":"  ","answer":"好"}}),
            json!({"custom_question":{"name":"题","prompt":"问","answer":"好".repeat(257)}}),
        ] {
            assert!(mon.update(&json!({"config":config})).await.is_err());
        }
        let question = json!({"name":"叮咚鸡","prompt":"中国的首都是哪里？","answer":"北京"});
        let saved = mon
            .update(&json!({"config":{
                "custom_question":question,"test_question_on_normal":true,
                "model":"gpt-6.1-sol","timeout_ms":31000,"degraded_threshold":3,
                "auto_switch_proxy":false,
            }}))
            .await
            .unwrap();
        assert_eq!(saved["config"]["custom_question"], question);
        world.st.lock().probe_replies.insert(
            "vm".into(),
            VecDeque::from([
                json!({"ok":true,"status":200,"text":"wrong"}),
                json!({"ok":true,"status":200,"text":"wrong"}),
                json!({"ok":true,"status":200,"text":"742"}),
                json!({"ok":true,"status":200,"text":"北京市"}),
                json!({"ok":true,"status":200,"text":"742"}),
                json!({"ok":true,"status":200,"text":" 北京\n"}),
            ]),
        );
        for count in 1..=2 {
            let hit = mon.run_now(Some("vm")).await.unwrap();
            assert_eq!(hit.results[0]["consecutive_degraded"], count);
            assert_eq!(hit.results[0]["status"], "normal");
            assert!(!world.st.lock().slot_states["vm"].restricted);
        }
        let wrong = mon.run_now(Some("vm")).await.unwrap();
        assert_eq!(wrong.run.degraded_count, 1);
        assert_eq!(wrong.results[0]["consecutive_degraded"], 3);
        assert_eq!(wrong.results[0]["status"], "degraded");
        let detail = wrong.run.summary["probes"][0]["detail"].as_str().unwrap();
        assert!(
            detail.starts_with("音频通过 · 叮咚鸡答错 · 200/听写正确 · 数字音频 · 听到「742」"),
            "{detail}"
        );
        assert!(world.st.lock().slot_states["vm"].restricted);
        mon.update(&json!({"config":{"test_question_on_normal":false}}))
            .await
            .unwrap();
        let recovered = mon.run_now(Some("vm")).await.unwrap();
        assert_eq!(recovered.results[0]["action"], "AUTO_RECOVER");
        {
            let st = world.st.lock();
            assert_eq!(st.seen_sessions.len(), 7);
            assert!(
                st.seen_sessions
                    .iter()
                    .all(|(_, sid)| sid.starts_with("audio-probe-"))
            );
            assert_eq!(st.questions.len(), 2);
            for (vm, model, prompt, timeout) in &st.questions {
                assert_eq!(vm, "vm");
                assert_eq!(model, "gpt-6.1-sol");
                assert_eq!(*timeout, 31000);
                assert!(prompt.contains("中国的首都"));
                assert!(!prompt.contains("北京") && !prompt.contains("叮咚鸡"));
            }
        }
        let reset = mon
            .update(&json!({"config":{"custom_question":null}}))
            .await
            .unwrap();
        assert!(reset["config"]["custom_question"].is_null());
    }

    #[tokio::test]
    async fn inconclusive_question_preserves_pending_recovery_without_retries() {
        let world = FakeWorld::new(FakeWorldState {
            plugin: Some(enabled_plugin()),
            slots: vec![slot("vm", "running")],
            slot_states: HashMap::from([("vm".into(), state("vm", "degraded", true, 3))]),
            ..Default::default()
        });
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let mon = zero_delay_monitor(world.clone(), &clock);
        for reply in [
            json!({"status":0,"error":{"code":"aborted"}}),
            json!({"status":429}),
            json!({"status":400}),
            json!({"status":503}),
            json!({"ok":false,"status":200,"text":"21","error":{"code":"no_terminal_event"}}),
            json!({"ok":true,"status":200,"text":" "}),
        ] {
            world.st.lock().probe_replies.insert(
                "vm".into(),
                VecDeque::from([json!({"ok":true,"status":200,"text":"742"}), reply]),
            );
            assert_eq!(mon.run_now(None).await.unwrap().run.error_count, 1);
            let mut st = world.st.lock();
            let rec = &st.slot_states["vm"];
            assert_eq!(rec.status, "degraded");
            assert!(rec.restricted);
            assert_eq!(rec.consecutive_degraded, 3);
            assert!(st.restrict_calls.is_empty() && st.switch_calls.is_empty());
            assert_eq!(st.seen_sessions.len(), 2);
            st.seen_sessions.clear();
        }
    }

    #[tokio::test]
    async fn pending_writeback_keeps_polling_reads_that_hold_pool_connections() {
        let pool = Arc::new(tokio::sync::Semaphore::new(1));
        let (finish_read, ready) = tokio::sync::oneshot::channel();
        let world = FakeWorld::new(FakeWorldState {
            plugin: Some(PluginRecord {
                id: PLUGIN_ID.into(),
                enabled: true,
                config: json!({"concurrency":2}),
                ..Default::default()
            }),
            slots: (0..6)
                .map(|n| slot(&format!("vm-{n}"), "running"))
                .collect(),
            pending_read: Some((pool.clone().acquire_owned().await.unwrap(), ready)),
            ..Default::default()
        });
        let mon = OpenAiDegradedMonitor::new(world.clone(), Arc::new(|| 1_700_000_000_000));
        let block_writer = mon.state_lock.lock().await;
        let run = mon.run_now(None);
        tokio::pin!(run);
        tokio::select! {
            biased;
            _ = &mut run => panic!("writeback must still be waiting"),
            _ = tokio::task::yield_now() => {}
        }
        // The first probe holds a connection. Others can fill the two-entry result channel.
        assert!(probed_ids(&world).contains(&"vm-1".to_owned()));
        finish_read.send(()).unwrap();
        tokio::select! {
            _ = &mut run => panic!("writeback must still be waiting"),
            permit = tokio::time::timeout(Duration::from_secs(1), pool.acquire()) => {
                drop(permit.expect("pending probe must release its connection").unwrap());
            }
        }
        drop(block_writer);
        let result = run.await.unwrap();
        assert_eq!(result.run.normal_count, 6);
        for (index, result) in result.results.iter().enumerate() {
            assert_eq!(result["vm_id"], format!("vm-{index}"));
        }
    }

    #[tokio::test]
    async fn passive_normal_during_question_allows_same_round_recovery() {
        let resume = Arc::new(tokio::sync::Notify::new());
        let world = FakeWorld::new(FakeWorldState {
            plugin: Some(enabled_plugin()),
            slots: vec![slot("vm", "running")],
            slot_states: HashMap::from([("vm".into(), state("vm", "degraded", false, 1))]),
            pause_question: Some(resume.clone()),
            probe_replies: HashMap::from([(
                "vm".into(),
                VecDeque::from([
                    json!({"ok":true,"status":200,"text":"742"}),
                    json!({"ok":true,"status":200,"text":"21"}),
                ]),
            )]),
            ..Default::default()
        });
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let mon = zero_delay_monitor(world.clone(), &clock);
        let run = mon.run_now(None);
        tokio::pin!(run);
        tokio::select! {
            biased;
            _ = &mut run => panic!("probe finished before the answer"),
            _ = tokio::task::yield_now() => {}
        }
        assert_eq!(world.st.lock().questions.len(), 1);
        clock.fetch_add(1000, Ordering::SeqCst);
        let observed = mon
            .record_passive_observation(PassiveDegradationInput {
                vm_id: "vm".into(),
                degraded: false,
                model: DEFAULT_MODEL.into(),
                detail: "normal".into(),
                signals: json!({"degraded":false}),
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.status, "degraded");
        assert_eq!(observed.consecutive_degraded, 0);
        resume.notify_one();
        let result = run.await.unwrap();
        assert_eq!(result.run.normal_count, 1);
        assert_eq!(result.run.error_count, 0);
        let st = world.st.lock();
        assert_eq!(st.slot_states["vm"].status, "normal");
        assert_eq!(st.seen_sessions.len(), 2);
    }

    #[tokio::test]
    async fn pending_question_does_not_lock_state_or_overwrite_a_newer_decision() {
        for change in ["passive", "manual", "account", "config", "disable"] {
            let resume = Arc::new(tokio::sync::Notify::new());
            let world = FakeWorld::new(FakeWorldState {
                plugin: Some(enabled_plugin()),
                slots: vec![slot("vm", "running")],
                slot_states: HashMap::from([("vm".into(), state("vm", "degraded", true, 3))]),
                pause_question: Some(resume.clone()),
                probe_replies: HashMap::from([(
                    "vm".into(),
                    VecDeque::from([
                        json!({"ok":true,"status":200,"text":"742"}),
                        json!({"ok":true,"status":200,"text":"21"}),
                    ]),
                )]),
                ..Default::default()
            });
            let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
            let mon = zero_delay_monitor(world.clone(), &clock);
            let run = mon.run_now(Some("vm"));
            tokio::pin!(run);
            tokio::select! {
                biased;
                _ = &mut run => panic!("probe finished before the answer"),
                _ = tokio::task::yield_now() => {}
            }
            assert_eq!(world.st.lock().questions.len(), 1);
            assert_eq!(world.st.lock().slot_states["vm"].consecutive_degraded, 3);
            assert!(mon.state_lock.try_lock().is_ok());
            match change {
                "passive" => {
                    mon.record_passive_observation(PassiveDegradationInput {
                        vm_id: "vm".into(),
                        degraded: true,
                        model: DEFAULT_MODEL.into(),
                        detail: "degraded".into(),
                        signals: json!({}),
                    })
                    .await
                    .unwrap();
                }
                "manual" => {
                    mon.recover_slot("vm").await.unwrap();
                }
                "config" => {
                    mon.update(&json!({"config":{"custom_question":{"name":"题","prompt":"问","answer":"答"}}})).await.unwrap();
                }
                "disable" => {
                    mon.update(&json!({"enabled": false})).await.unwrap();
                }
                _ => world.st.lock().slots[0].binding = Some(("other".into(), Some(2))),
            }
            let expected = world.st.lock().slot_states["vm"].clone();
            resume.notify_one();
            assert_eq!(run.await.unwrap().run.error_count, 1);
            assert_eq!(world.st.lock().slot_states["vm"], expected);
        }
    }

    #[tokio::test]
    async fn restricted_normal_needs_a_correct_answer_even_with_legacy_config() {
        let world = FakeWorld::new(FakeWorldState {
            plugin: Some(enabled_plugin()),
            slots: vec![slot("vm-r", "running")],
            slot_states: HashMap::from([("vm-r".into(), state("vm-r", "normal", true, 0))]),
            probe_replies: HashMap::from([(
                "vm-r".into(),
                VecDeque::from([
                    json!({"ok":true,"status":200,"text":"742"}),
                    json!({"ok":true,"status":200,"text":"121"}),
                ]),
            )]),
            ..Default::default()
        });
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let mon = zero_delay_monitor(world.clone(), &clock);
        let res = mon.run_now(Some("vm-r")).await.unwrap();
        assert_eq!(res.run.degraded_count, 1);
        let st = world.st.lock();
        assert_eq!(st.seen_sessions.len(), 2);
        assert_ne!(st.seen_sessions[0], st.seen_sessions[1]);
        assert!(st.slot_states["vm-r"].restricted);
        assert_eq!(st.slot_states["vm-r"].consecutive_degraded, 1);
        assert!(st.restrict_calls.is_empty());
    }

    #[tokio::test]
    async fn probe_degraded_reaching_threshold_restricts_like_passive() {
        let mut states = HashMap::new();
        states.insert("vm-x".to_owned(), state("vm-x", "normal", false, 2));
        let world = FakeWorld::new(FakeWorldState {
            plugin: Some(enabled_plugin()),
            slots: vec![slot("vm-x", "running")],
            slot_states: states,
            probe_replies: HashMap::from([(
                "vm-x".to_owned(),
                VecDeque::from(vec![
                    json!({ "ok": false, "status": 400, "duration_ms": 9, "error": { "message": "Audio input is not supported by this model." } }),
                ]),
            )]),
            ..Default::default()
        });
        let clock_ms = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let mon = zero_delay_monitor(world.clone(), &clock_ms);
        let _ = mon
            .update(&json!({ "config": { "auto_switch_proxy": false } }))
            .await
            .unwrap();
        let _ = mon.run_now(Some("vm-x")).await.unwrap();
        let st = world.st.lock();
        assert!(st.slot_states["vm-x"].restricted);
        assert_eq!(st.slot_states["vm-x"].status, "degraded");
        assert_eq!(
            st.restrict_calls,
            vec![("vm-x".into(), true, Some("openai_degraded".into()))]
        );
    }

    #[tokio::test]
    async fn threshold_without_a_candidate_keeps_the_exit_and_ipv6_switches_are_recorded_bracketed()
    {
        let candidate = ProxyCandidate {
            id: "px-v6".into(),
            host: "2001:db8::1".into(),
            port: 1080,
            bind_limit: 5,
            ..Default::default()
        };
        for proxies in [vec![], vec![candidate]] {
            let switches = !proxies.is_empty();
            let mut on_old_exit = slot("vm-x", "running");
            on_old_exit.proxy_id = Some("px-old".into());
            let world = FakeWorld::new(FakeWorldState {
                plugin: Some(enabled_plugin()),
                slots: vec![on_old_exit],
                proxies,
                slot_states: HashMap::from([(
                    "vm-x".to_owned(),
                    state("vm-x", "normal", false, 2),
                )]),
                probe_replies: HashMap::from([(
                    "vm-x".to_owned(),
                    VecDeque::from(vec![
                        json!({ "ok": false, "status": 400, "duration_ms": 9, "error": { "message": "Audio input is not supported by this model." } }),
                    ]),
                )]),
                ..Default::default()
            });
            let clock_ms = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
            let mon = zero_delay_monitor(world.clone(), &clock_ms);
            let _ = mon.run_now(Some("vm-x")).await.unwrap();
            let st = world.st.lock();
            let rec = &st.slot_states["vm-x"];
            let action = rec.last_action.as_deref().unwrap();
            if switches {
                assert_eq!(st.slots[0].proxy_id.as_deref(), Some("px-v6"));
                assert_eq!(rec.switches[0]["to_host"], "[2001:db8::1]:1080");
            } else {
                assert!(action.starts_with("NO_ALT_PROXY"), "{action}");
                assert!(st.switch_calls.is_empty());
                assert_eq!(st.slots[0].proxy_id.as_deref(), Some("px-old"));
            }
        }
    }

    #[tokio::test]
    async fn a_failed_switch_moves_on_to_the_next_proxy() {
        let node = |id: &str, host: &str| ProxyCandidate {
            id: id.into(),
            host: host.into(),
            port: 1080,
            bind_limit: 5,
            ..Default::default()
        };
        let mut on_old_exit = slot("vm-x", "running");
        on_old_exit.proxy_id = Some("px-old".into());
        let refused = json!({ "ok": false, "status": 400, "duration_ms": 9, "error": { "message": "Audio input is not supported by this model." } });
        let world = FakeWorld::new(FakeWorldState {
            plugin: Some(enabled_plugin()),
            slots: vec![on_old_exit],
            proxies: vec![node("px-full", "192.0.2.1"), node("px-free", "192.0.2.2")],
            refusing_proxies: vec!["px-full".into()],
            slot_states: HashMap::from([("vm-x".to_owned(), state("vm-x", "normal", false, 2))]),
            probe_replies: HashMap::from([(
                "vm-x".to_owned(),
                VecDeque::from([refused.clone(), refused]),
            )]),
            ..Default::default()
        });
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let mon = zero_delay_monitor(world.clone(), &clock);
        for (exit, action) in [("px-old", "SWAP_ERR"), ("px-free", "SWAPPED")] {
            let _ = mon.run_now(Some("vm-x")).await.unwrap();
            let st = world.st.lock();
            assert_eq!(st.slots[0].proxy_id.as_deref(), Some(exit));
            let last = st.slot_states["vm-x"].last_action.as_deref().unwrap();
            assert!(last.starts_with(action), "{last}");
        }
    }

    #[tokio::test]
    async fn a_list_changed_during_a_round_decides_where_the_round_switches() {
        let node = |id: &str, host: &str| ProxyCandidate {
            id: id.into(),
            host: host.into(),
            port: 1080,
            bind_limit: 1,
            ..Default::default()
        };
        // Two single-seat nodes for three slots, then a list without a usable node.
        for listed in [
            vec![node("px-a", "192.0.2.1"), node("px-b", "192.0.2.2")],
            vec![],
        ] {
            let ids = ["vm-1", "vm-2", "vm-3"];
            let resume = Arc::new(tokio::sync::Notify::new());
            let world = FakeWorld::new(FakeWorldState {
                plugin: Some(PluginRecord {
                    config: json!({ "concurrency": 1 }),
                    ..enabled_plugin()
                }),
                slots: ids.iter().map(|id| slot(id, "running")).collect(),
                proxies: vec![node("px-unlisted", "192.0.2.9")],
                slot_states: ids
                    .iter()
                    .map(|id| ((*id).to_owned(), state(id, "degraded", false, 2)))
                    .collect(),
                probe_replies: ids
                    .iter()
                    .map(|id| {
                        let refused = json!({ "ok": false, "status": 400, "duration_ms": 9, "error": { "message": "Audio input is not supported by this model." } });
                        ((*id).to_owned(), VecDeque::from([refused]))
                    })
                    .collect(),
                pause_audio: Some(resume.clone()),
                ..Default::default()
            });
            let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
            let mon = zero_delay_monitor(world.clone(), &clock);

            let run = mon.run_now(None);
            tokio::pin!(run);
            tokio::select! {
                biased;
                _ = &mut run => panic!("finished while the first probe was paused"),
                _ = tokio::task::yield_now() => {}
            }
            assert_eq!(world.st.lock().clips.len(), 1, "the round has started");
            let seats = listed.len();
            world.st.lock().proxies = listed;
            resume.notify_one();
            let out = run.await.unwrap();

            assert_eq!(out.run.degraded_count, 3, "{:?}", out.results);
            let st = world.st.lock();
            let mut used: Vec<&str> = st.switch_calls.iter().map(|c| c.2.as_str()).collect();
            used.sort_unstable();
            assert_eq!(used, ["px-a", "px-b"][..seats]);
            let refused = ids.iter().filter(|id| {
                let action = st.slot_states[**id].last_action.as_deref();
                action.is_some_and(|a| a.starts_with("NO_ALT_PROXY"))
            });
            assert_eq!(refused.count(), 3 - seats);
        }
    }

    #[test]
    fn schedule_context_reports_next_run_and_image_key_availability() {
        let now = 1_700_000_000_000_i64;
        let rec = PluginRecord {
            id: PLUGIN_ID.into(),
            enabled: true,
            config: json!({ "interval_sec": 900 }),
            last_run_at: Some(vm2_slot::util::iso_from_ms(now - 300_000)),
            ..Default::default()
        };
        let ctx = ScheduleContext::from_record(Some(&rec), now);
        assert_eq!(ctx.next_run_ms, Some(now + 600_000));

        let restricted = state("vm-r", "normal", true, 0);
        let view = ctx.vm_view("running", Some(&restricted));
        assert_eq!(view["scheduled_eligible"], true);
        assert_eq!(view["image_key_available"], true);
        assert_eq!(view["degraded_threshold"], 3);
        assert_eq!(
            view["next_scheduled_probe_at"],
            json!(vm2_slot::util::iso_from_ms(now + 600_000))
        );

        let normal = state("vm-n", "normal", false, 0);
        let view = ctx.vm_view("running", Some(&normal));
        assert_eq!(view["scheduled_eligible"], false);
        assert_eq!(view["image_key_available"], false);
        assert_eq!(view["next_scheduled_probe_at"], Value::Null);

        let unprobed = ctx.vm_view("running", None);
        assert_eq!(unprobed["status"], "unknown");
        assert_eq!(unprobed["scheduled_eligible"], true);

        // Overdue or never-run rounds report "now"; disabled plugins report no next run.
        assert_eq!(ScheduleContext::from_record(None, now).next_run_ms, None);
        let never = PluginRecord {
            last_run_at: None,
            ..rec.clone()
        };
        assert_eq!(
            ScheduleContext::from_record(Some(&never), now).next_run_ms,
            Some(now)
        );
    }

    fn upload(answer: &str, millis: usize) -> Value {
        // 16 kHz mono 16-bit PCM.
        let samples = millis * 32;
        let mut wav = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        for part in [16u32.to_le_bytes().to_vec(), vec![1, 0, 1, 0]] {
            wav.extend(part);
        }
        wav.extend(16_000u32.to_le_bytes());
        wav.extend(32_000u32.to_le_bytes());
        wav.extend([2, 0, 16, 0]);
        wav.extend(b"data");
        wav.extend((samples as u32).to_le_bytes());
        wav.resize(wav.len() + samples, 7);
        let data = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, wav);
        json!({ "data": data, "filename": "clip.wav", "answer": answer })
    }

    #[tokio::test]
    async fn audio_choice_defaults_to_digits_survives_switching_and_falls_back_on_delete() {
        // A row saved before this setting existed, and a broken value, both mean digits.
        for stored in [json!({"interval_sec": 900}), json!({"probe_audio": "mp3"})] {
            assert_eq!(
                OpenAiDegradedConfig::from_stored(Some(&stored)).probe_audio,
                AudioKind::Digits
            );
        }
        assert!(
            OpenAiDegradedConfig::apply_patch(&Default::default(), &json!({"probe_audio": "x"}))
                .is_err()
        );

        let world = FakeWorld::new(FakeWorldState::default());
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let mon = zero_delay_monitor(world.clone(), &clock);
        let pick = |kind: &str| json!({ "config": { "probe_audio": kind } });
        assert_eq!(
            mon.update(&pick("custom")).await.unwrap_err().code,
            "custom_audio_missing"
        );
        assert!(mon.put_custom_audio(&upload("", 1_000)).await.is_err());

        let saved = mon.put_custom_audio(&upload("苹果", 1_000)).await.unwrap();
        // Uploading does not select it, and no plugin view carries the audio bytes.
        assert_eq!(saved["config"]["probe_audio"], "digits");
        assert_eq!(saved["custom_audio"]["answer"], "苹果");
        assert_eq!(saved["custom_audio"]["duration_ms"], 1_000);
        assert!(!saved.to_string().contains("UklGR"));
        let clip = mon.audio_clip("custom").await.unwrap();
        assert!(
            clip["data_url"]
                .as_str()
                .unwrap()
                .starts_with("data:audio/wav;base64,UklGR")
        );

        mon.update(&pick("custom")).await.unwrap();
        let other = mon.update(&pick("minimal")).await.unwrap();
        assert_eq!(other["custom_audio"]["answer"], "苹果");

        // Deleting an unselected clip leaves the choice alone; a selected one falls back.
        let kept = mon.delete_custom_audio().await.unwrap();
        assert_eq!(kept["config"]["probe_audio"], "minimal");
        assert_eq!(kept["custom_audio"], Value::Null);
        mon.put_custom_audio(&upload("香蕉", 600)).await.unwrap();
        mon.update(&pick("custom")).await.unwrap();
        let fallen = mon.delete_custom_audio().await.unwrap();
        assert_eq!(fallen["config"]["probe_audio"], "digits");
        assert_eq!(
            mon.audio_clip("custom").await.unwrap_err().code,
            "custom_audio_missing"
        );
    }

    #[tokio::test]
    async fn a_round_keeps_the_clip_it_started_with() {
        let resume = Arc::new(tokio::sync::Notify::new());
        let world = FakeWorld::new(FakeWorldState {
            slots: vec![slot("vm-a", "running"), slot("vm-b", "running")],
            pause_audio: Some(resume.clone()),
            probe_replies: ["vm-a", "vm-b"]
                .into_iter()
                .map(|id| {
                    let heard = json!({"ok":true,"status":200,"text":"苹果。"});
                    (id.to_owned(), VecDeque::from([heard]))
                })
                .collect(),
            ..Default::default()
        });
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let mon = zero_delay_monitor(world.clone(), &clock);
        mon.put_custom_audio(&upload("苹果", 1_000)).await.unwrap();
        mon.update(&json!({"enabled":true,"config":{"probe_audio":"custom","concurrency":1}}))
            .await
            .unwrap();

        let run = mon.run_now(None);
        tokio::pin!(run);
        tokio::select! {
            biased;
            _ = &mut run => panic!("finished while the first probe was paused"),
            _ = tokio::task::yield_now() => {}
        }
        // Replace the clip and switch away while the first slot is still in flight.
        mon.put_custom_audio(&upload("香蕉", 2_000)).await.unwrap();
        mon.update(&json!({"config":{"probe_audio":"digits"}}))
            .await
            .unwrap();
        resume.notify_one();
        let out = run.await.unwrap();

        assert_eq!(out.run.normal_count, 2, "{:?}", out.results);
        assert!(
            out.results[0]["detail"]
                .as_str()
                .unwrap()
                .contains("自定义音频 · 听到「苹果。」")
        );
        let st = world.st.lock();
        assert_eq!(st.clips.len(), 2);
        assert_eq!(st.clips[0], st.clips[1], "the second slot got another clip");
        assert_eq!(
            st.slot_states["vm-b"].last_signals.as_ref().unwrap()["audio"],
            "custom"
        );
    }

    #[tokio::test]
    async fn every_kind_of_round_sends_the_selected_clip() {
        let world = FakeWorld::new(FakeWorldState {
            slots: vec![slot("vm", "running")],
            slot_states: HashMap::from([("vm".into(), state("vm", "degraded", true, 0))]),
            probe_replies: HashMap::from([(
                "vm".into(),
                VecDeque::from([
                    json!({"ok":true,"status":200,"text":"OK","usage":{"input_tokens":8},
                        "debug":{"upstream_model":"gpt-6.3-astra"}}),
                    json!({"ok":true,"status":200,"text":"OK","usage":{"input_tokens":23},
                        "debug":{"upstream_model":"gpt-6.3-astra"}}),
                    json!({"ok":true,"status":200,"text":"21"}),
                ]),
            )]),
            ..Default::default()
        });
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let mon = zero_delay_monitor(world.clone(), &clock);
        mon.update(&json!({"enabled":true,"config":{"probe_audio":"minimal"}}))
            .await
            .unwrap();

        let single = mon.run_now(Some("vm")).await.unwrap();
        assert_eq!(single.run.degraded_count, 1);
        // The scheduled recovery round needs both the audio and the question.
        let scheduled = mon.maybe_run_scheduled().await.unwrap();
        assert_eq!(scheduled.run.normal_count, 1, "{:?}", scheduled.results);
        let st = world.st.lock();
        assert!(st.clips.iter().all(|(prompt, _)| prompt == "Reply OK"));
        assert_eq!(st.clips.len(), 2);
        assert_eq!(st.questions.len(), 1);
        assert!(!st.slot_states["vm"].restricted);
        let detail = st.slot_states["vm"].last_probe_detail.clone().unwrap();
        assert!(detail.contains("最简音频 · 回复「OK」"), "{detail}");
    }

    #[tokio::test]
    async fn disabled_plugin_blocks_detection_and_recovers_to_normal() {
        let mut existing = state("vm-existing", "degraded", true, 4);
        existing.restricted_at = Some("2026-12-25T00:00:00.000Z".into());
        existing.last_probe_detail = Some("top_p=0.98".into());
        let mut s_existing = slot("vm-existing", "running");
        s_existing.proxy_id = Some("px-old".into());
        let mut s_normal = slot("vm-normal", "running");
        s_normal.proxy_id = Some("px-old".into());

        let world = FakeWorld::new(FakeWorldState {
            plugin: Some(PluginRecord {
                id: PLUGIN_ID.into(),
                enabled: false,
                // Stored flags remain true while the plugin master switch is off (PH24 scenario).
                config: json!({
                    "passive_detect_enabled": true,
                    "restrict_on_degraded": true,
                    "auto_switch_proxy": true,
                }),
                ..Default::default()
            }),
            slots: vec![s_existing, s_normal],
            proxies: vec![
                ProxyCandidate {
                    id: "px-old".into(),
                    host: "10.0.0.1".into(),
                    port: 1080,
                    running_vms: 2,
                    bound_count: 2,
                    bind_limit: 5,
                    ..Default::default()
                },
                ProxyCandidate {
                    id: "px-new".into(),
                    host: "10.0.0.2".into(),
                    port: 1080,
                    running_vms: 0,
                    bound_count: 0,
                    bind_limit: 5,
                    ..Default::default()
                },
            ],
            slot_states: HashMap::from([
                ("vm-existing".into(), existing.clone()),
                ("vm-normal".into(), state("vm-normal", "normal", false, 0)),
            ]),
            probe_replies: HashMap::from([(
                "vm-normal".into(),
                VecDeque::from([
                    json!({ "ok": false, "status": 400, "duration_ms": 9, "error": { "message": "Audio input is not supported by this model." } }),
                    json!({ "ok": false, "status": 400, "duration_ms": 9, "error": { "message": "Audio input is not supported by this model." } }),
                    json!({ "ok": false, "status": 400, "duration_ms": 9, "error": { "message": "Audio input is not supported by this model." } }),
                ]),
            )]),
            ..Default::default()
        });

        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_770_000_000_000));
        let mon = zero_delay_monitor(world.clone(), &clock);

        // 1. Existing restricted slot remains visible for display while plugin is disabled.
        let detail = mon.detail(10).await.unwrap();
        assert_eq!(detail["enabled"], false);
        assert_eq!(detail["stats"]["restricted"], 1);
        let existing_view = detail["slots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["vm_id"] == "vm-existing")
            .unwrap();
        assert_eq!(existing_view["restricted"], true);
        assert_eq!(existing_view["status"], "degraded");

        // 2. Passive signals must not mark normal slots degraded/restricted or mutate existing ones.
        let mk_obs = |vm_id: &str| PassiveDegradationInput {
            vm_id: vm_id.into(),
            degraded: true,
            model: DEFAULT_MODEL.into(),
            detail: "top_p=0.98 + safety-buffering absent".into(),
            signals: json!({ "degraded": true, "observed_top_p": 0.98 }),
        };
        for _ in 0..5 {
            assert!(
                mon.record_passive_observation(mk_obs("vm-normal"))
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                mon.record_passive_observation(mk_obs("vm-existing"))
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        {
            let st = world.st.lock();
            assert_eq!(st.slot_states["vm-normal"].status, "normal");
            assert!(!st.slot_states["vm-normal"].restricted);
            assert_eq!(st.slot_states["vm-normal"].consecutive_degraded, 0);
            assert_eq!(st.slot_states["vm-existing"].consecutive_degraded, 4);
            assert!(st.restrict_calls.is_empty());
            assert!(st.switch_calls.is_empty());
        }

        // 3. Active probes (scheduled and manual) are refused while disabled: no probes, no
        // restrictions, no proxy switches.
        assert!(mon.maybe_run_scheduled().await.is_none());
        assert_eq!(mon.run_now(None).await.unwrap_err().code, "plugin_disabled");
        assert_eq!(
            mon.run_now(Some("vm-normal")).await.unwrap_err().code,
            "plugin_disabled"
        );
        {
            let st = world.st.lock();
            assert!(st.seen_sessions.is_empty());
            assert!(st.restrict_calls.is_empty());
            assert!(st.switch_calls.is_empty());
        }

        // 4. Manual recovery while disabled transitions to normal / unrestricted / streak=0
        // and pushes scheduler unrestrict; subsequent passive signals do not re-restrict it.
        let recovered = mon.recover_slot("vm-existing").await.unwrap();
        assert_eq!(recovered["recovered"], true);
        assert_eq!(recovered["slot"]["status"], "normal");
        assert_eq!(recovered["slot"]["restricted"], false);
        assert_eq!(recovered["slot"]["consecutive_degraded"], 0);
        assert_eq!(
            world.st.lock().restrict_calls,
            vec![("vm-existing".into(), false, None)]
        );

        // Shared helper used by `POST /api/panel/vms/:id/cooldown/clear` produces the same normal state.
        let mut via_cooldown_clear = existing;
        apply_manual_recovery(&mut via_cooldown_clear, "2026-12-26T00:00:00.000Z".into());
        assert_eq!(via_cooldown_clear.status, "normal");
        assert!(!via_cooldown_clear.restricted);
        assert_eq!(via_cooldown_clear.restricted_at, None);
        assert_eq!(via_cooldown_clear.restricted_reason, None);
        assert_eq!(via_cooldown_clear.consecutive_degraded, 0);
        assert_eq!(
            via_cooldown_clear.detection_source.as_deref(),
            Some("manual_recover")
        );

        for _ in 0..5 {
            assert!(
                mon.record_passive_observation(mk_obs("vm-existing"))
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        {
            let st = world.st.lock();
            let rec = &st.slot_states["vm-existing"];
            assert_eq!(rec.status, "normal");
            assert!(!rec.restricted);
            assert_eq!(rec.consecutive_degraded, 0);
            assert_eq!(st.restrict_calls.len(), 1);
        }

        // 5. Disabling mid-flight during an active probe discards degraded/restrict/proxy-switch.
        mon.update(&json!({ "enabled": true })).await.unwrap();
        let pause = Arc::new(tokio::sync::Notify::new());
        {
            let mut st = world.st.lock();
            st.slot_states
                .get_mut("vm-normal")
                .unwrap()
                .consecutive_degraded = 2;
            st.pause_audio = Some(pause.clone());
        }
        let inflight = mon.run_now(Some("vm-normal"));
        tokio::pin!(inflight);
        tokio::select! {
            biased;
            _ = &mut inflight => panic!("probe finished while paused"),
            _ = tokio::task::yield_now() => {}
        }
        mon.update(&json!({ "enabled": false })).await.unwrap();
        pause.notify_one();
        let aborted = inflight.await.unwrap();
        assert_eq!(aborted.run.error_count, 1);
        {
            let st = world.st.lock();
            assert_eq!(st.slot_states["vm-normal"].status, "normal");
            assert!(!st.slot_states["vm-normal"].restricted);
            assert!(st.switch_calls.is_empty());
            assert_eq!(st.restrict_calls.len(), 1);
        }

        // 6. Re-enabling restores normal passive detection and active probe rotation/restriction.
        mon.update(&json!({ "enabled": true })).await.unwrap();
        for _ in 0..3 {
            mon.record_passive_observation(mk_obs("vm-existing"))
                .await
                .unwrap();
        }
        {
            let st = world.st.lock();
            let rec = &st.slot_states["vm-existing"];
            assert_eq!(rec.status, "degraded");
            assert!(rec.restricted);
            assert_eq!(rec.consecutive_degraded, 3);
            assert_eq!(
                st.restrict_calls.last(),
                Some(&("vm-existing".into(), true, Some("openai_degraded".into())))
            );
        }
        let active = mon.run_now(Some("vm-normal")).await.unwrap();
        assert_eq!(active.run.degraded_count, 1);
        assert_eq!(active.run.switched_count, 1);
        {
            let st = world.st.lock();
            assert_eq!(st.slot_states["vm-normal"].status, "degraded");
            assert!(st.slot_states["vm-normal"].restricted);
            assert_eq!(
                st.switch_calls,
                vec![("vm-normal".into(), Some("px-old".into()), "px-new".into())]
            );
        }
    }

    #[tokio::test]
    async fn scheduled_probe_toggle_stops_timer_while_keeping_passive_and_manual_active() {
        let world = FakeWorld::new(FakeWorldState {
            plugin: Some(PluginRecord {
                id: PLUGIN_ID.into(),
                enabled: true,
                config: json!({
                    "interval_sec": 300,
                    "scheduled_probe_enabled": false,
                    "passive_detect_enabled": true,
                    "restrict_on_degraded": true,
                    "auto_switch_proxy": false,
                }),
                ..Default::default()
            }),
            slots: vec![slot("vm-normal", "running"), slot("vm-deg", "running")],
            slot_states: HashMap::from([
                ("vm-normal".into(), state("vm-normal", "normal", false, 0)),
                ("vm-deg".into(), state("vm-deg", "degraded", true, 3)),
            ]),
            probe_replies: HashMap::from([
                (
                    "vm-normal".into(),
                    VecDeque::from([
                        json!({
                            "ok": true,
                            "status": 200,
                            "duration_ms": 50,
                            "text": "742",
                            "usage": { "input_tokens": 42 },
                        }),
                        json!({
                            "ok": true,
                            "status": 200,
                            "duration_ms": 40,
                            "text": "21",
                            "usage": { "input_tokens": 20 },
                        }),
                    ]),
                ),
                (
                    "vm-deg".into(),
                    VecDeque::from([
                        json!({
                            "ok": false,
                            "status": 400,
                            "duration_ms": 12,
                            "error": { "message": "Audio input is not supported by this model." }
                        }),
                        json!({
                            "ok": false,
                            "status": 400,
                            "duration_ms": 12,
                            "error": { "message": "Audio input is not supported by this model." }
                        }),
                    ]),
                ),
            ]),
            ..Default::default()
        });

        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_770_000_000_000));
        let mon = zero_delay_monitor(world.clone(), &clock);

        // 1. Scheduled probe is off: next_scheduled_run_at and per-slot next_scheduled_probe_at
        // are null, while eligible target count remains visible for manual batch runs.
        let detail = mon.detail(10).await.unwrap();
        assert_eq!(detail["enabled"], true);
        assert_eq!(detail["config"]["scheduled_probe_enabled"], false);
        assert_eq!(detail["next_scheduled_run_at"], Value::Null);
        assert_eq!(detail["scheduled_target_count"], 1);
        let deg_view = detail["slots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["vm_id"] == "vm-deg")
            .unwrap();
        assert_eq!(deg_view["scheduled_eligible"], true);
        assert_eq!(deg_view["next_scheduled_probe_at"], Value::Null);

        let sched_ctx = ScheduleContext::from_record(
            world.st.lock().plugin.as_ref(),
            clock.load(std::sync::atomic::Ordering::Relaxed),
        );
        let vm_view = sched_ctx.vm_view("running", world.st.lock().slot_states.get("vm-deg"));
        assert_eq!(vm_view["scheduled_eligible"], true);
        assert_eq!(vm_view["next_scheduled_probe_at"], Value::Null);

        // 2. Leader tick does not send any scheduled probe.
        assert!(mon.maybe_run_scheduled().await.is_none());
        assert!(world.st.lock().seen_sessions.is_empty());

        // 3. Real-time passive detection still works and restricts at threshold.
        let obs = PassiveDegradationInput {
            vm_id: "vm-normal".into(),
            degraded: true,
            model: DEFAULT_MODEL.into(),
            detail: "top_p=0.98 + safety-buffering absent".into(),
            signals: json!({ "degraded": true, "observed_top_p": 0.98 }),
        };
        for _ in 0..3 {
            assert!(
                mon.record_passive_observation(obs.clone())
                    .await
                    .unwrap()
                    .is_some()
            );
        }
        {
            let st = world.st.lock();
            assert_eq!(st.slot_states["vm-normal"].status, "degraded");
            assert!(st.slot_states["vm-normal"].restricted);
            assert_eq!(
                st.restrict_calls,
                vec![("vm-normal".into(), true, Some("openai_degraded".into()))]
            );
        }

        // 4. Manual single-slot and manual batch runs still work while scheduled probing is off.
        let single = mon.run_now(Some("vm-normal")).await.unwrap();
        assert_eq!(single.run.trigger_kind, "single");
        assert_eq!(single.run.total, 1);
        assert_eq!(single.run.normal_count, 1);

        let batch = mon.run_now(None).await.unwrap();
        assert_eq!(batch.run.trigger_kind, "manual");
        assert_eq!(batch.run.total, 1);
        assert_eq!(batch.run.degraded_count, 1);

        // 5. Re-enabling scheduled_probe_enabled restores next_scheduled_run_at and leader ticks.
        clock.fetch_add(400_000, std::sync::atomic::Ordering::Relaxed);
        let updated = mon
            .update(&json!({ "config": { "scheduled_probe_enabled": true } }))
            .await
            .unwrap();
        assert_eq!(updated["config"]["scheduled_probe_enabled"], true);
        assert!(updated["next_scheduled_run_at"].is_string());
        let scheduled = mon.maybe_run_scheduled().await;
        assert!(scheduled.is_some());
        assert_eq!(scheduled.unwrap().run.trigger_kind, "scheduled");
    }

    #[tokio::test]
    async fn recovery_warmup_defaults_off_activates_on_recovery_and_clears_on_redegrade() {
        let def = OpenAiDegradedConfig::default();
        assert_eq!(def.to_json()["recovery_warmup_concurrency"], 0);
        assert_eq!(def.to_json()["recovery_warmup_hours"], 24);
        assert!(
            OpenAiDegradedConfig::apply_patch(&def, &json!({ "recovery_warmup_concurrency": 65 }))
                .is_err()
        );
        assert!(
            OpenAiDegradedConfig::apply_patch(&def, &json!({ "recovery_warmup_hours": 0 }))
                .is_err()
        );
        assert!(
            OpenAiDegradedConfig::apply_patch(&def, &json!({ "recovery_warmup_hours": 721 }))
                .is_err()
        );

        let now_start = 1_770_000_000_000i64;
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(now_start));
        let world = FakeWorld::new(FakeWorldState {
            plugin: Some(PluginRecord {
                id: PLUGIN_ID.into(),
                enabled: true,
                config: json!({
                    "interval_sec": 300,
                    "restrict_on_degraded": true,
                    "auto_switch_proxy": false,
                    "recovery_warmup_concurrency": 0,
                    "recovery_warmup_hours": 24,
                }),
                ..Default::default()
            }),
            slots: vec![slot("vm-off", "running"), slot("vm-warm", "running")],
            slot_states: HashMap::from([
                ("vm-off".into(), state("vm-off", "degraded", true, 3)),
                ("vm-warm".into(), state("vm-warm", "degraded", true, 3)),
            ]),
            probe_replies: HashMap::from([
                (
                    "vm-off".into(),
                    VecDeque::from([
                        json!({"ok":true,"status":200,"duration_ms":20,"text":"742","usage":{"input_tokens":40}}),
                        json!({"ok":true,"status":200,"duration_ms":20,"text":"21","usage":{"input_tokens":20}}),
                    ]),
                ),
                (
                    "vm-warm".into(),
                    VecDeque::from([
                        json!({"ok":true,"status":200,"duration_ms":20,"text":"742","usage":{"input_tokens":40}}),
                        json!({"ok":true,"status":200,"duration_ms":20,"text":"21","usage":{"input_tokens":20}}),
                        json!({"ok":true,"status":200,"duration_ms":20,"text":"742","usage":{"input_tokens":40}}),
                    ]),
                ),
            ]),
            ..Default::default()
        });
        let mon = zero_delay_monitor(world.clone(), &clock);

        mon.run_now(Some("vm-off")).await.unwrap();
        let off_detail = mon.detail(10).await.unwrap();
        let off_slot = off_detail["slots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["vm_id"] == "vm-off")
            .unwrap();
        assert_eq!(off_slot["status"], "normal");
        assert_eq!(off_slot["restricted"], false);
        assert_eq!(off_slot["warmup_max_concurrency"], Value::Null);
        assert_eq!(off_slot["warmup_until"], Value::Null);

        mon.update(&json!({
            "config": {
                "recovery_warmup_concurrency": 1,
                "recovery_warmup_hours": 12,
            }
        }))
        .await
        .unwrap();

        mon.run_now(Some("vm-warm")).await.unwrap();
        let expected_until_ms = now_start + 12 * 3_600_000;
        let warm_detail = mon.detail(10).await.unwrap();
        let warm_slot = warm_detail["slots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["vm_id"] == "vm-warm")
            .unwrap();
        assert_eq!(warm_slot["status"], "normal");
        assert_eq!(warm_slot["restricted"], false);
        assert_eq!(warm_slot["warmup_max_concurrency"], 1);
        assert_eq!(warm_slot["warmup_until_ms"], expected_until_ms);

        let sched_ctx = ScheduleContext::from_record(
            world.st.lock().plugin.as_ref(),
            clock.load(std::sync::atomic::Ordering::Relaxed),
        );
        let vm_view = sched_ctx.vm_view("running", world.st.lock().slot_states.get("vm-warm"));
        assert_eq!(vm_view["warmup_max_concurrency"], 1);
        assert_eq!(vm_view["warmup_until_ms"], expected_until_ms);

        mon.record_passive_observation(PassiveDegradationInput {
            vm_id: "vm-warm".into(),
            degraded: false,
            model: DEFAULT_MODEL.into(),
            detail: "ok".into(),
            signals: json!({ "degraded": false }),
        })
        .await
        .unwrap();
        let after_ok = mon.detail(10).await.unwrap();
        let warm_slot_after_ok = after_ok["slots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["vm_id"] == "vm-warm")
            .unwrap();
        assert_eq!(warm_slot_after_ok["warmup_max_concurrency"], 1);
        assert_eq!(warm_slot_after_ok["warmup_until_ms"], expected_until_ms);

        mon.run_now(Some("vm-warm")).await.unwrap();
        let after_probe = mon.detail(10).await.unwrap();
        let warm_slot_after_probe = after_probe["slots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["vm_id"] == "vm-warm")
            .unwrap();
        assert_eq!(warm_slot_after_probe["warmup_max_concurrency"], 1);
        assert_eq!(warm_slot_after_probe["warmup_until_ms"], expected_until_ms);

        for hit in 0..2 {
            mon.record_passive_observation(PassiveDegradationInput {
                vm_id: "vm-warm".into(),
                degraded: true,
                model: DEFAULT_MODEL.into(),
                detail: format!("hit-{hit}"),
                signals: json!({ "degraded": true }),
            })
            .await
            .unwrap();
        }
        let before_threshold = mon.detail(10).await.unwrap();
        let warm_before_threshold = before_threshold["slots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["vm_id"] == "vm-warm")
            .unwrap();
        assert_eq!(warm_before_threshold["warmup_max_concurrency"], 1);

        mon.record_passive_observation(PassiveDegradationInput {
            vm_id: "vm-warm".into(),
            degraded: true,
            model: DEFAULT_MODEL.into(),
            detail: "hit-3".into(),
            signals: json!({ "degraded": true }),
        })
        .await
        .unwrap();
        let after_redegrade = mon.detail(10).await.unwrap();
        let warm_after_redegrade = after_redegrade["slots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["vm_id"] == "vm-warm")
            .unwrap();
        assert_eq!(warm_after_redegrade["restricted"], true);
        assert_eq!(warm_after_redegrade["warmup_max_concurrency"], Value::Null);
        assert_eq!(warm_after_redegrade["warmup_until"], Value::Null);
        assert_eq!(
            parse_recovery_warmup(world.st.lock().slot_states["vm-warm"].last_signals.as_ref()),
            None
        );

        clock.fetch_add(60_000, std::sync::atomic::Ordering::Relaxed);
        let manual_recovered = mon.recover_slot("vm-warm").await.unwrap();
        let expected_manual_until = now_start + 60_000 + 12 * 3_600_000;
        assert_eq!(manual_recovered["slot"]["warmup_max_concurrency"], 1);
        assert_eq!(
            manual_recovered["slot"]["warmup_until_ms"],
            expected_manual_until
        );

        clock.store(expected_manual_until, std::sync::atomic::Ordering::Relaxed);
        let after_expiry = mon.detail(10).await.unwrap();
        let warm_after_expiry = after_expiry["slots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["vm_id"] == "vm-warm")
            .unwrap();
        assert_eq!(warm_after_expiry["warmup_max_concurrency"], Value::Null);
        assert_eq!(warm_after_expiry["warmup_until"], Value::Null);

        world
            .st
            .lock()
            .slot_states
            .insert("vm-warm".into(), state("vm-warm", "degraded", true, 3));
        let rec_again = mon.recover_slot("vm-warm").await.unwrap();
        assert_eq!(rec_again["slot"]["warmup_max_concurrency"], 1);
        let publish_before_zero = world.st.lock().restrict_calls.len();
        let detail_after_zero = mon
            .update(&json!({ "config": { "recovery_warmup_concurrency": 0 } }))
            .await
            .unwrap();
        assert_eq!(
            parse_recovery_warmup(world.st.lock().slot_states["vm-warm"].last_signals.as_ref()),
            None
        );
        let slot_after_zero = detail_after_zero["slots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["vm_id"] == "vm-warm")
            .unwrap();
        assert_eq!(slot_after_zero["warmup_max_concurrency"], Value::Null);
        assert_eq!(slot_after_zero["warmup_until"], Value::Null);
        let vm_view_after_zero = {
            let st = world.st.lock();
            ScheduleContext::from_record(
                st.plugin.as_ref(),
                clock.load(std::sync::atomic::Ordering::Relaxed),
            )
            .vm_view("running", st.slot_states.get("vm-warm"))
        };
        assert_eq!(vm_view_after_zero["warmup_max_concurrency"], Value::Null);
        assert!(world.st.lock().restrict_calls.len() > publish_before_zero);

        mon.update(&json!({ "config": { "recovery_warmup_concurrency": 1 } }))
            .await
            .unwrap();
        world
            .st
            .lock()
            .slot_states
            .insert("vm-warm".into(), state("vm-warm", "degraded", true, 3));
        let rec_before_disable = mon.recover_slot("vm-warm").await.unwrap();
        assert_eq!(rec_before_disable["slot"]["warmup_max_concurrency"], 1);
        let publish_before_disable = world.st.lock().restrict_calls.len();
        let detail_after_disable = mon.update(&json!({ "enabled": false })).await.unwrap();
        assert_eq!(
            parse_recovery_warmup(world.st.lock().slot_states["vm-warm"].last_signals.as_ref()),
            None
        );
        let slot_after_disable = detail_after_disable["slots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["vm_id"] == "vm-warm")
            .unwrap();
        assert_eq!(slot_after_disable["warmup_max_concurrency"], Value::Null);
        assert_eq!(slot_after_disable["warmup_until"], Value::Null);
        assert!(world.st.lock().restrict_calls.len() > publish_before_disable);
    }
}
