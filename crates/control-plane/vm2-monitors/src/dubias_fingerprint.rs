//! Built-in `dubias-fingerprint` plugin monitor based on the offline Dubias 89-model bank.
//!
//! Runs 3 independent number-sequence samples per slot through the pinned official Codex
//! Responses transport, scores them offline via `tools/dubias/worker.py`, and always
//! persists and exposes the highest-probability candidate model and calibrated probability
//! (even when below the high-confidence threshold or belonging to another model family).
//!
//! Scheduling changes happen only on explicit manual verdicts. When `sync_manual_suspect` is
//! enabled, a high-confidence match on a `manual_pelican_degraded` slot annotates it as
//! `suspected_recovered` inside `openai-degraded` without lifting the restriction.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use vm2_slot::util::iso_from_ms;
use vm2_slotjobs::world::BoxFut;
use vm2_store::repos::plugins::{PluginRecord, PluginRunRecord, PluginSlotStateRecord};

use crate::dubias_scorer as dubias;
pub use crate::dubias_scorer::sample_reply;
use crate::openai_degraded::{MANUAL_RESTRICTION, OpenAiSlotInfo, PluginRunError};

pub const PLUGIN_ID: &str = "dubias-fingerprint";
pub const PLUGIN_NAME: &str = "Dubias 模型指纹";
pub const PLUGIN_DESCRIPTION: &str = "基于 Dubias 89 模型参考分布：对 Codex 槽位进行 3 组独立数字采样并离线计算后验概率，直接展示最高概率模型及置信度。";
pub const PLUGIN_VERSION: &str = "1.0.0";
pub const PLUGIN_CATEGORY: &str = "monitor";

pub const DEFAULT_ENABLED: bool = false;
pub const DEFAULT_INTERVAL_SEC: u64 = 21_600;
pub const DEFAULT_MODEL: &str = "gpt-6.3-astra";
pub const DEFAULT_MIN_CONFIDENCE: f64 = 0.95;
pub const DEFAULT_CONCURRENCY: usize = 2;
pub const DEFAULT_SYNC_MANUAL_SUSPECT: bool = true;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DubiasFingerprintConfig {
    pub interval_sec: u64,
    pub model: String,
    pub min_confidence: f64,
    pub concurrency: usize,
    pub sync_manual_suspect: bool,
}

impl Default for DubiasFingerprintConfig {
    fn default() -> Self {
        Self {
            interval_sec: DEFAULT_INTERVAL_SEC,
            model: DEFAULT_MODEL.to_owned(),
            min_confidence: DEFAULT_MIN_CONFIDENCE,
            concurrency: DEFAULT_CONCURRENCY,
            sync_manual_suspect: DEFAULT_SYNC_MANUAL_SUSPECT,
        }
    }
}

impl DubiasFingerprintConfig {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }

    pub fn from_stored(raw: Option<&Value>) -> Self {
        let mut cfg = Self::default();
        let Some(obj) = raw.and_then(Value::as_object) else {
            return cfg;
        };
        if let Some(v) = obj.get("interval_sec").and_then(Value::as_u64) {
            cfg.interval_sec = v.clamp(1_800, 7 * 86_400);
        }
        if let Some(v) = obj
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            cfg.model = v.chars().take(96).collect();
        }
        if let Some(v) = obj.get("min_confidence").and_then(Value::as_f64) {
            if v.is_finite() {
                cfg.min_confidence = v.clamp(0.50, 0.99);
            }
        }
        if let Some(v) = obj.get("concurrency").and_then(Value::as_u64) {
            cfg.concurrency = (v as usize).clamp(1, 4);
        }
        if let Some(v) = obj.get("sync_manual_suspect").and_then(Value::as_bool) {
            cfg.sync_manual_suspect = v;
        }
        cfg
    }
}

pub struct DubiasRunResult {
    pub run: PluginRunRecord,
    pub results: Vec<Value>,
}

pub trait DubiasFingerprintWorld: Send + Sync {
    fn list_openai_slots(&self) -> BoxFut<'_, Vec<OpenAiSlotInfo>>;
    fn fingerprint_sample<'a>(&'a self, vm_id: &'a str, args: &'a Value) -> BoxFut<'a, Value>;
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
    ) -> BoxFut<'a, Result<Option<PluginSlotStateRecord>, String>>;
    fn save_slot_state<'a>(
        &'a self,
        rec: &'a PluginSlotStateRecord,
    ) -> BoxFut<'a, Result<(), String>>;
    fn insert_run<'a>(
        &'a self,
        rec: &'a PluginRunRecord,
    ) -> BoxFut<'a, Result<PluginRunRecord, String>>;
    fn list_runs(&self, limit: i64) -> BoxFut<'_, Result<Vec<PluginRunRecord>, String>>;
    fn load_openai_degraded_states(
        &self,
    ) -> BoxFut<'_, Result<HashMap<String, PluginSlotStateRecord>, String>>;
    fn apply_manual_degraded_sync<'a>(
        &'a self,
        vm_id: &'a str,
        degraded: bool,
    ) -> BoxFut<'a, Result<(), String>>;
    fn note_manual_suspected_recovery<'a>(
        &'a self,
        vm_id: &'a str,
        model: &'a str,
        detail: &'a str,
        fingerprint: &'a Value,
        at: &'a str,
    ) -> BoxFut<'a, Result<bool, String>>;
    fn on_state_changed(&self);
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScoredFingerprint {
    pub code: String,
    pub status: &'static str,
    pub probe_result: &'static str,
    pub valid: u64,
    pub top_model: Option<String>,
    pub top_display_name: Option<String>,
    pub top_family: Option<String>,
    pub top_probability: Option<f64>,
    pub target_model: String,
    pub target_rank: Option<u64>,
    pub target_probability: Option<f64>,
    pub detail: String,
    pub evidence: Value,
}

pub fn format_pct(p: f64) -> String {
    if p > 0.999 {
        ">99.9%".to_owned()
    } else {
        format!("{:.1}%", p * 100.0)
    }
}

/// Extract full ranking details from the offline Dubias worker output, always preserving
/// the highest-probability model and probability even when confidence < threshold.
pub fn interpret_score(
    target_model: &str,
    score: &Value,
    min_confidence: f64,
    reported_model: Option<&str>,
) -> ScoredFingerprint {
    let bank_ok = score["bank"] == dubias::BANK && score["candidates"] == dubias::BANK_SIZE;
    let valid = score["valid"].as_u64().filter(|v| *v <= 3).unwrap_or(0);
    let raw_code = score["code"].as_str().unwrap_or("scorer_unavailable");

    if !bank_ok || raw_code != "ranked" || valid != 3 {
        let code = match raw_code {
            "duplicate" | "too_short" | "no_ranking" | "uncalibrated" | "incomplete"
            | "model_changed" | "quota_exhausted" | "cooldown" | "busy" | "timeout"
            | "output_overflow" | "sample_failed" | "stale" => raw_code,
            _ => "scorer_unavailable",
        };
        let detail = match code {
            "duplicate" => "回答重复，未能区分独立样本".to_owned(),
            "too_short" => "有效数字不足，无法评分".to_owned(),
            "no_ranking" => "参考库无法给出排名".to_owned(),
            "uncalibrated" => "当前样本未完成概率校准".to_owned(),
            "incomplete" => "采样回答不完整".to_owned(),
            "model_changed" => "采样期间返回型号发生变化".to_owned(),
            "quota_exhausted" => "5h/7d 额度已用尽（100%），暂不可采样".to_owned(),
            "cooldown" => "槽位处于冷却期，暂不可采样".to_owned(),
            "busy" => "槽位忙碌或暂不可用（可能有进行中的请求或未就绪）".to_owned(),
            "timeout" => "单次采样超时（流空闲超过 75 秒或总耗时超 360 秒）".to_owned(),
            "output_overflow" => "模型输出失控超长（已自动中止）".to_owned(),
            "sample_failed" => "采样请求失败".to_owned(),
            "stale" => "采样期间槽位状态变化，本轮作废".to_owned(),
            _ => "离线评分器暂不可用".to_owned(),
        };
        let evidence = json!({
            "method": dubias::METHOD,
            "bank": dubias::BANK,
            "candidates": dubias::BANK_SIZE,
            "valid": valid,
            "code": code,
            "target_model": target_model,
            "reported_model": reported_model,
        });
        return ScoredFingerprint {
            code: code.to_owned(),
            status: "unknown",
            probe_result: "inconclusive",
            valid,
            top_model: None,
            top_display_name: None,
            top_family: None,
            top_probability: None,
            target_model: target_model.to_owned(),
            target_rank: None,
            target_probability: None,
            detail,
            evidence,
        };
    }

    let (Some(top), Some(p), Some(rank @ 1..=89), Some(target_p)) = (
        score["prediction"].as_str(),
        score["confidence"].as_f64(),
        score["target_rank"].as_u64(),
        score["target_probability"].as_f64(),
    ) else {
        return interpret_score(
            target_model,
            &json!({"code": "scorer_unavailable", "valid": valid}),
            min_confidence,
            reported_model,
        );
    };

    if !dubias::known_model(top)
        || !(0.0..=1.0).contains(&p)
        || !(0.0..=1.0).contains(&target_p)
        || p + 1e-6 < target_p
    {
        return interpret_score(
            target_model,
            &json!({"code": "scorer_unavailable", "valid": valid}),
            min_confidence,
            reported_model,
        );
    }

    let (display_name, family_name) =
        dubias::model_meta(top).unwrap_or_else(|| (top.to_owned(), String::new()));

    let (code, status, probe_result) = if p < min_confidence {
        ("low_confidence", "unknown", "inconclusive")
    } else if top == target_model {
        ("match", "normal", "normal")
    } else if top.starts_with("gpt-") {
        ("mismatch", "degraded", "degraded")
    } else {
        ("other_family", "unknown", "inconclusive")
    };

    let detail = format!(
        "最高概率 {display_name} ({}) · 请求 {target_model} 第 {rank}/{} ({})",
        format_pct(p),
        dubias::BANK_SIZE,
        format_pct(target_p),
    );
    let evidence = json!({
        "method": dubias::METHOD,
        "bank": dubias::BANK,
        "candidates": dubias::BANK_SIZE,
        "valid": 3,
        "code": code,
        "prediction": top,
        "display_name": display_name,
        "confidence": p,
        "top_model": top,
        "top_display_name": display_name,
        "top_family": family_name,
        "top_probability": p,
        "target_model": target_model,
        "target_rank": rank,
        "target_probability": target_p,
        "reported_model": reported_model,
    });

    ScoredFingerprint {
        code: code.to_owned(),
        status,
        probe_result,
        valid: 3,
        top_model: Some(top.to_owned()),
        top_display_name: Some(display_name),
        top_family: (!family_name.is_empty()).then_some(family_name),
        top_probability: Some(p),
        target_model: target_model.to_owned(),
        target_rank: Some(rank),
        target_probability: Some(target_p),
        detail,
        evidence,
    }
}

pub(crate) fn is_manual_suspected(deg: Option<&PluginSlotStateRecord>) -> (bool, Option<String>) {
    let Some(d) = deg else {
        return (false, None);
    };
    let ok = d.restricted
        && d.restricted_reason.as_deref() == Some(MANUAL_RESTRICTION)
        && d.last_signals
            .as_ref()
            .and_then(|s| s.pointer("/quality/suspected_recovered"))
            == Some(&Value::Bool(true));
    if !ok {
        return (false, None);
    }
    let at = d
        .last_signals
        .as_ref()
        .and_then(|s| s.pointer("/quality/suspected_recovered_at"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    (true, at)
}

/// Status, probe time, probe result, detail and signals of an inherited round.
type InheritedDubias = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Value,
);

/// Fallback view: when a slot hasn't been probed directly inside `dubias-fingerprint` yet,
/// project any scored Dubias round already saved on `openai-degraded`.
fn inherited_dubias_from_degraded(deg: &PluginSlotStateRecord) -> Option<InheritedDubias> {
    let q = deg.last_signals.as_ref()?.get("quality")?;
    let last = q.get("last")?;
    if !matches!(
        last.get("method").and_then(Value::as_str),
        Some(dubias::METHOD) | Some("audio-and-dubias-v1")
    ) {
        return None;
    }
    let fp = last.get("fingerprint")?;
    let top = fp.get("prediction").and_then(Value::as_str)?;
    let p = fp.get("confidence").and_then(Value::as_f64)?;
    let rank = fp.get("target_rank").and_then(Value::as_u64)?;
    let target_p = fp.get("target_probability").and_then(Value::as_f64)?;
    let valid = fp.get("valid").and_then(Value::as_u64).unwrap_or(0);
    let code = fp
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("low_confidence");
    let model = q
        .get("model")
        .and_then(Value::as_str)
        .or(deg.last_model.as_deref())
        .unwrap_or(DEFAULT_MODEL);
    let (display_name, family_name) = fp
        .get("display_name")
        .and_then(Value::as_str)
        .map(|d| (d.to_owned(), String::new()))
        .or_else(|| dubias::model_meta(top))
        .unwrap_or_else(|| (top.to_owned(), String::new()));
    let status = match code {
        "match" => "normal",
        "mismatch" => "degraded",
        _ => "unknown",
    }
    .to_owned();
    let probe_result = match code {
        "match" => Some("normal".to_owned()),
        "mismatch" => Some("degraded".to_owned()),
        _ => Some("inconclusive".to_owned()),
    };
    let at = last
        .get("at")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| deg.last_probe_at.clone());
    let detail = format!(
        "最高概率 {display_name} ({}) · 请求 {model} 第 {rank}/{} ({})",
        format_pct(p),
        dubias::BANK_SIZE,
        format_pct(target_p),
    );
    let signals = json!({
        "method": dubias::METHOD,
        "bank": fp.get("bank").cloned().unwrap_or_else(|| json!(dubias::BANK)),
        "candidates": fp.get("candidates").cloned().unwrap_or_else(|| json!(dubias::BANK_SIZE)),
        "valid": valid,
        "code": code,
        "prediction": top,
        "display_name": display_name,
        "confidence": p,
        "top_model": top,
        "top_display_name": display_name,
        "top_family": family_name,
        "top_probability": p,
        "target_model": model,
        "target_rank": rank,
        "target_probability": target_p,
        "inherited_from": "openai-degraded",
    });
    Some((status, at, probe_result, Some(detail), signals))
}

fn next_scheduled_ms(rec: Option<&PluginRecord>, now_ms: i64) -> Option<i64> {
    let r = rec?;
    if !r.enabled {
        return None;
    }
    let cfg = DubiasFingerprintConfig::from_stored(Some(&r.config));
    let last_ms = r
        .last_run_at
        .as_deref()
        .and_then(crate::js::date_parse)
        .filter(|v| v.is_finite())
        .map(|v| v as i64)
        .unwrap_or(0);
    let next = if last_ms > 0 {
        last_ms.saturating_add((cfg.interval_sec as i64).saturating_mul(1_000))
    } else {
        now_ms
    };
    Some(next.max(now_ms))
}

pub struct DubiasFingerprintMonitor {
    world: Arc<dyn DubiasFingerprintWorld>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    running: Arc<AtomicBool>,
    run_lock: Arc<tokio::sync::Mutex<()>>,
}

struct RunningGuard(Arc<AtomicBool>);
impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn has_valid_ranking(signals: Option<&Value>) -> bool {
    let Some(s) = signals else {
        return false;
    };
    if s.get("top_model")
        .and_then(Value::as_str)
        .is_some_and(|v| !v.is_empty())
    {
        return true;
    }
    s.get("prediction")
        .and_then(Value::as_str)
        .is_some_and(|v| !v.is_empty())
        && s.get("valid").and_then(Value::as_u64) == Some(3)
}

async fn probe_one_slot_with_world(
    world: &Arc<dyn DubiasFingerprintWorld>,
    vm_id: &str,
    cfg: &DubiasFingerprintConfig,
) -> Result<ScoredFingerprint, String> {
    let mut round = dubias::Round::prepare(&cfg.model).await?;
    let mut retries_left = 2usize;
    while !round.complete() {
        let args = round.request(&cfg.model);
        let outcome = match tokio::time::timeout(
            Duration::from_secs(370),
            world.fingerprint_sample(vm_id, &args),
        )
        .await
        {
            Err(_) => Err("timeout"),
            Ok(out) if out["ok"] != true => Err(match out["error"]["code"].as_str() {
                Some("aborted" | "fingerprint_timeout" | "fingerprint_stream_idle_timeout") => {
                    "timeout"
                }
                Some("fingerprint_output_overflow") => "output_overflow",
                Some("fingerprint_quota_exhausted") => "quota_exhausted",
                Some("fingerprint_cooldown") => "cooldown",
                Some("fingerprint_unavailable") => "busy",
                Some("fingerprint_stale") => "stale",
                Some("fingerprint_incomplete") => "incomplete",
                _ => "sample_failed",
            }),
            Ok(out) => round.accept_checked(vm_id, &cfg.model, out),
        };
        if let Err(code) = outcome {
            if dubias::is_retryable_sample_error(code) && retries_left > 0 {
                retries_left -= 1;
                continue;
            }
            return Ok(interpret_score(
                &cfg.model,
                &json!({
                    "bank": dubias::BANK,
                    "candidates": dubias::BANK_SIZE,
                    "valid": round.accepted_count(),
                    "code": code,
                }),
                cfg.min_confidence,
                None,
            ));
        }
    }
    let reported = round.reported_model().map(str::to_owned);
    let raw_score = round.score_raw(&cfg.model).await;
    Ok(interpret_score(
        &cfg.model,
        &raw_score,
        cfg.min_confidence,
        reported.as_deref(),
    ))
}

/// What one round probes, resolved before it starts.
struct PreparedRun {
    enabled: bool,
    cfg: DubiasFingerprintConfig,
    targets: Vec<OpenAiSlotInfo>,
    existing_states: HashMap<String, PluginSlotStateRecord>,
}

async fn execute_targets(
    world: Arc<dyn DubiasFingerprintWorld>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    trigger_kind: String,
    target_vm_id: Option<String>,
    prepared: PreparedRun,
) -> Result<DubiasRunResult, PluginRunError> {
    let PreparedRun {
        enabled,
        cfg,
        targets,
        existing_states,
    } = prepared;
    let started_at = iso_from_ms(now());
    let concurrency = cfg.concurrency.clamp(1, 4);
    let total = targets.len();
    let probe_stream = stream::iter(targets.into_iter().map(|slot| {
        let world = Arc::clone(&world);
        let now = Arc::clone(&now);
        let cfg = cfg.clone();
        let prev = existing_states.get(&slot.id).cloned();
        async move {
            let outcome = probe_one_slot_with_world(&world, &slot.id, &cfg).await;
            let now_iso = iso_from_ms(now());
            let mut st = prev.unwrap_or_else(|| PluginSlotStateRecord {
                plugin_id: PLUGIN_ID.to_owned(),
                vm_id: slot.id.clone(),
                status: "unknown".to_owned(),
                ..Default::default()
            });
            st.plugin_id = PLUGIN_ID.to_owned();
            st.vm_id = slot.id.clone();

            match outcome {
                Ok(scored) => {
                    let prev_manual = st
                        .last_signals
                        .as_ref()
                        .and_then(|s| s.get("manual_verdict"))
                        .cloned();
                    let prev_manual_at = st
                        .last_signals
                        .as_ref()
                        .and_then(|s| s.get("manual_verdict_at"))
                        .cloned();
                    if scored.top_model.is_some() {
                        let mut sig = scored.evidence.clone();
                        if let Some(mv) = prev_manual {
                            sig["manual_verdict"] = mv;
                            if let Some(at) = prev_manual_at {
                                sig["manual_verdict_at"] = at;
                            }
                        }
                        st.status = scored.status.to_owned();
                        st.last_probe_at = Some(now_iso.clone());
                        st.last_probe_result = Some(scored.probe_result.to_owned());
                        st.last_probe_detail = Some(scored.detail.clone());
                        st.last_model = Some(cfg.model.clone());
                        st.last_error = None;
                        st.last_error_at = None;
                        st.detection_source = Some("dubias_fingerprint".to_owned());
                        st.last_action =
                            Some(format!("DUBIAS_{}", scored.code.to_ascii_uppercase()));
                        st.last_signals = Some(sig);
                        st.updated_at = now_iso.clone();

                        let mut suspected_synced = false;
                        if cfg.sync_manual_suspect && scored.code == "match" {
                            if let Ok(true) = world
                                .note_manual_suspected_recovery(
                                    &slot.id,
                                    &cfg.model,
                                    &scored.detail,
                                    &scored.evidence,
                                    &now_iso,
                                )
                                .await
                            {
                                suspected_synced = true;
                            }
                        }

                        let _ = world.save_slot_state(&st).await;
                        world.on_state_changed();
                        let row = json!({
                            "vm_id": slot.id,
                            "vm_name": slot.name,
                            "email": slot.email,
                            "result": scored.probe_result,
                            "status": scored.status,
                            "code": scored.code,
                            "detail": scored.detail,
                            "top_model": scored.top_model,
                            "top_display_name": scored.top_display_name,
                            "top_probability": scored.top_probability,
                            "target_model": scored.target_model,
                            "target_rank": scored.target_rank,
                            "target_probability": scored.target_probability,
                            "suspected_recovered_synced": suspected_synced,
                            "action": st.last_action,
                            "last_error": Value::Null,
                        });
                        (scored.status, false, row)
                    } else if has_valid_ranking(st.last_signals.as_ref()) {
                        // Transient skip/timeout/quota exhaustion: keep prior valid ranking intact.
                        if let Some(obj) = st.last_signals.as_mut().and_then(Value::as_object_mut) {
                            obj.insert("last_attempt_code".into(), json!(scored.code));
                            obj.insert("last_attempt_detail".into(), json!(scored.detail));
                            obj.insert("last_attempt_at".into(), json!(now_iso));
                        }
                        st.last_error = Some(scored.detail.clone());
                        st.last_error_at = Some(now_iso.clone());
                        st.last_action =
                            Some(format!("DUBIAS_{}", scored.code.to_ascii_uppercase()));
                        st.updated_at = now_iso;
                        let _ = world.save_slot_state(&st).await;
                        world.on_state_changed();
                        let row = json!({
                            "vm_id": slot.id,
                            "vm_name": slot.name,
                            "email": slot.email,
                            "result": "inconclusive",
                            "status": st.status,
                            "code": scored.code,
                            "detail": scored.detail,
                            "preserved_previous": true,
                            "action": st.last_action,
                            "last_error": scored.detail,
                        });
                        ("unknown", false, row)
                    } else {
                        let mut sig = scored.evidence.clone();
                        if let Some(mv) = prev_manual {
                            sig["manual_verdict"] = mv;
                            if let Some(at) = prev_manual_at {
                                sig["manual_verdict_at"] = at;
                            }
                        }
                        sig["last_attempt_code"] = json!(scored.code);
                        sig["last_attempt_detail"] = json!(scored.detail);
                        sig["last_attempt_at"] = json!(now_iso);
                        st.status = scored.status.to_owned();
                        st.last_probe_at = Some(now_iso.clone());
                        st.last_probe_result = Some(scored.probe_result.to_owned());
                        st.last_probe_detail = Some(scored.detail.clone());
                        st.last_model = Some(cfg.model.clone());
                        st.last_error = Some(scored.detail.clone());
                        st.last_error_at = Some(now_iso.clone());
                        st.detection_source = Some("dubias_fingerprint".to_owned());
                        st.last_action =
                            Some(format!("DUBIAS_{}", scored.code.to_ascii_uppercase()));
                        st.last_signals = Some(sig);
                        st.updated_at = now_iso;
                        let _ = world.save_slot_state(&st).await;
                        world.on_state_changed();
                        let row = json!({
                            "vm_id": slot.id,
                            "vm_name": slot.name,
                            "email": slot.email,
                            "result": scored.probe_result,
                            "status": scored.status,
                            "code": scored.code,
                            "detail": scored.detail,
                            "action": st.last_action,
                            "last_error": scored.detail,
                        });
                        ("unknown", false, row)
                    }
                }
                Err(err_msg) => {
                    st.last_error = Some(err_msg.clone());
                    st.last_error_at = Some(now_iso.clone());
                    st.last_action = Some("DUBIAS_ERROR".to_owned());
                    if !has_valid_ranking(st.last_signals.as_ref()) {
                        st.last_probe_detail = Some(err_msg.clone());
                    }
                    st.updated_at = now_iso;
                    let _ = world.save_slot_state(&st).await;
                    world.on_state_changed();
                    let row = json!({
                        "vm_id": slot.id,
                        "vm_name": slot.name,
                        "email": slot.email,
                        "result": "error",
                        "status": st.status,
                        "code": "sample_failed",
                        "detail": err_msg,
                        "preserved_previous": has_valid_ranking(st.last_signals.as_ref()),
                        "action": "DUBIAS_ERROR",
                        "last_error": err_msg,
                    });
                    ("error", true, row)
                }
            }
        }
    }))
    .buffer_unordered(concurrency);

    let outcomes: Vec<_> = probe_stream.collect().await;
    let mut results = Vec::with_capacity(outcomes.len());
    let (mut normal_count, mut degraded_count, mut error_count) = (0i32, 0i32, 0i32);
    for (status, is_err, row) in outcomes {
        if is_err {
            error_count += 1;
        } else {
            match status {
                "normal" => normal_count += 1,
                "degraded" => degraded_count += 1,
                _ => {}
            }
        }
        results.push(row);
    }

    let finished_at = iso_from_ms(now());
    let summary = json!({
        "method": dubias::METHOD,
        "model": cfg.model,
        "concurrency": concurrency,
        "total": total,
        "normal": normal_count,
        "degraded": degraded_count,
        "error": error_count,
        "inconclusive": (total as i32) - normal_count - degraded_count - error_count,
        "probes": results,
    });
    let run = PluginRunRecord {
        id: format!("dubias_{}", Uuid::new_v4().simple()),
        plugin_id: PLUGIN_ID.to_owned(),
        trigger_kind,
        vm_id: target_vm_id,
        started_at,
        finished_at: finished_at.clone(),
        total: total as i32,
        normal_count,
        degraded_count,
        error_count,
        switched_count: 0,
        summary: summary.clone(),
    };
    let saved_run = world
        .insert_run(&run)
        .await
        .map_err(PluginRunError::internal)?;
    let _ = world
        .update_last_run(enabled, &cfg.to_json(), &finished_at, &summary)
        .await;
    world.on_state_changed();
    Ok(DubiasRunResult {
        run: saved_run,
        results,
    })
}

impl DubiasFingerprintMonitor {
    pub fn new(
        world: Arc<dyn DubiasFingerprintWorld>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            world,
            now,
            running: Arc::new(AtomicBool::new(false)),
            run_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    fn now_ms(&self) -> i64 {
        (self.now)()
    }

    fn now_iso(&self) -> String {
        iso_from_ms(self.now_ms())
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub async fn summary(&self) -> Result<Value, PluginRunError> {
        let rec = self
            .world
            .load_plugin()
            .await
            .map_err(PluginRunError::internal)?;
        let enabled = rec.as_ref().map_or(DEFAULT_ENABLED, |r| r.enabled);
        let cfg = DubiasFingerprintConfig::from_stored(rec.as_ref().map(|r| &r.config));
        let slots = self.world.list_openai_slots().await;
        let states = self
            .world
            .load_slot_states()
            .await
            .map_err(PluginRunError::internal)?;
        let deg_states = self
            .world
            .load_openai_degraded_states()
            .await
            .unwrap_or_default();

        let (mut normal, mut degraded, mut unknown, mut with_error, mut restricted) =
            (0usize, 0usize, 0usize, 0usize, 0usize);
        for slot in &slots {
            let deg = deg_states.get(&slot.id);
            if deg.is_some_and(|d| d.restricted) {
                restricted += 1;
            }
            let st = states.get(&slot.id);
            if let Some(s) = st.filter(|r| r.last_probe_at.is_some()) {
                match s.status.as_str() {
                    "normal" => normal += 1,
                    "degraded" => degraded += 1,
                    _ => unknown += 1,
                }
                if s.last_error.as_deref().is_some_and(|e| !e.is_empty()) {
                    with_error += 1;
                }
            } else if let Some((st_name, ..)) = deg.and_then(inherited_dubias_from_degraded) {
                match st_name.as_str() {
                    "normal" => normal += 1,
                    "degraded" => degraded += 1,
                    _ => unknown += 1,
                }
            } else {
                unknown += 1;
            }
        }
        let running_slots = slots.iter().filter(|s| s.status == "running").count();
        let next_at = next_scheduled_ms(rec.as_ref(), self.now_ms()).map(iso_from_ms);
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
            "default_config": DubiasFingerprintConfig::default().to_json(),
            "last_run_at": rec.as_ref().and_then(|r| r.last_run_at.clone()),
            "last_run_summary": rec.as_ref().and_then(|r| r.last_run_summary.clone()),
            "updated_at": rec.as_ref().map(|r| r.updated_at.clone()),
            "next_scheduled_run_at": next_at,
            "scheduled_target_count": if enabled { running_slots } else { 0 },
            "stats": {
                "total_slots": slots.len(),
                "running_slots": running_slots,
                "normal": normal,
                "degraded": degraded,
                "unknown": unknown,
                "with_error": with_error,
                "restricted": restricted,
            }
        }))
    }

    pub async fn detail(&self, runs_limit: i64) -> Result<Value, PluginRunError> {
        let mut base = self.summary().await?;
        let slots = self.world.list_openai_slots().await;
        let states = self
            .world
            .load_slot_states()
            .await
            .map_err(PluginRunError::internal)?;
        let deg_states = self
            .world
            .load_openai_degraded_states()
            .await
            .unwrap_or_default();
        let runs = self
            .world
            .list_runs(runs_limit)
            .await
            .map_err(PluginRunError::internal)?;

        let slot_views: Vec<Value> = slots
            .into_iter()
            .map(|slot| {
                let st = states.get(&slot.id);
                let deg = deg_states.get(&slot.id);
                let (suspected, suspected_at) = is_manual_suspected(deg);
                let auto_rest = deg.is_some_and(|d| {
                    d.restricted && d.restricted_reason.as_deref() == Some("openai_quality_rest")
                });
                let manual_hold = deg.is_some_and(|d| d.restricted) && !auto_rest;

                let has_own = st.is_some_and(|r| r.last_probe_at.is_some());
                let inherited = (!has_own)
                    .then(|| deg.and_then(inherited_dubias_from_degraded))
                    .flatten();

                let (
                    status,
                    last_probe_at,
                    last_probe_result,
                    last_probe_detail,
                    last_signals,
                    source,
                ) = if let Some((ist, iat, ires, idet, isig)) = inherited {
                    (
                        ist,
                        iat,
                        ires,
                        idet,
                        Some(isig),
                        Some("openai_degraded_inherited".to_owned()),
                    )
                } else {
                    (
                        st.map_or("unknown", |r| r.status.as_str()).to_owned(),
                        st.and_then(|r| r.last_probe_at.clone()),
                        st.and_then(|r| r.last_probe_result.clone()),
                        st.and_then(|r| r.last_probe_detail.clone()),
                        st.and_then(|r| r.last_signals.clone()),
                        st.and_then(|r| r.detection_source.clone()),
                    )
                };

                json!({
                    "vm_id": slot.id,
                    "vm_name": slot.name,
                    "email": slot.email,
                    "vm_status": slot.status,
                    "schedulable": slot.schedulable,
                    "proxy_id": slot.proxy_id,
                    "proxy_host": slot.proxy_host,
                    "proxy_port": slot.proxy_port,
                    "proxy_label": slot.proxy_label,
                    "schedule_level": if deg.is_some_and(crate::openai_degraded::needs_recovery) { Some(1) } else { slot.schedule_level },
                    "plan_type": slot.plan_type,
                    "status": status,
                    "consecutive_degraded": st.map_or(0, |r| r.consecutive_degraded),
                    "last_probe_at": last_probe_at,
                    "last_probe_result": last_probe_result,
                    "last_probe_detail": last_probe_detail,
                    "last_error": st.and_then(|r| r.last_error.clone()),
                    "last_error_at": st.and_then(|r| r.last_error_at.clone()),
                    "last_model": st.and_then(|r| r.last_model.clone()),
                    "last_action": st.and_then(|r| r.last_action.clone()),
                    "detection_source": source,
                    "last_signals": last_signals,
                    "restricted": deg.is_some_and(|d| d.restricted),
                    "restricted_at": deg.and_then(|d| d.restricted_at.clone()),
                    "restricted_reason": deg.and_then(|d| d.restricted_reason.clone()),
                    "manual_hold": manual_hold,
                    "automatic_rest": auto_rest,
                    "suspected_recovered": suspected,
                    "suspected_recovered_at": suspected_at,
                    "tried_proxies": [],
                    "switches": [],
                    "updated_at": st.map(|r| r.updated_at.clone()),
                    "scheduled_eligible": slot.status == "running",
                })
            })
            .collect();
        if let Some(obj) = base.as_object_mut() {
            obj.insert("slots".into(), Value::Array(slot_views));
            obj.insert(
                "runs".into(),
                serde_json::to_value(runs).unwrap_or_else(|_| json!([])),
            );
        }
        Ok(base)
    }

    pub async fn set_manual_verdict(
        &self,
        vm_id: &str,
        verdict: &str,
        sync_openai_degraded: bool,
    ) -> Result<Value, PluginRunError> {
        let vm_id = vm_id.trim();
        let verdict = verdict.trim().to_ascii_lowercase();
        if vm_id.is_empty() {
            return Err(PluginRunError::bad_request("invalid_vm_id", "缺少 vm_id"));
        }
        if !matches!(verdict.as_str(), "normal" | "degraded" | "clear") {
            return Err(PluginRunError::bad_request(
                "invalid_verdict",
                "verdict 必须是 normal、degraded 或 clear",
            ));
        }
        let exists = self
            .world
            .list_openai_slots()
            .await
            .into_iter()
            .any(|s| s.id == vm_id);
        if !exists {
            return Err(PluginRunError::not_found(
                "slot_not_found",
                format!("未找到槽位: {vm_id}"),
            ));
        }
        let now_iso = self.now_iso();
        let mut st = self
            .world
            .get_slot_state(vm_id)
            .await
            .map_err(PluginRunError::internal)?
            .unwrap_or_else(|| PluginSlotStateRecord {
                plugin_id: PLUGIN_ID.to_owned(),
                vm_id: vm_id.to_owned(),
                status: "unknown".to_owned(),
                ..Default::default()
            });
        st.plugin_id = PLUGIN_ID.to_owned();
        st.vm_id = vm_id.to_owned();
        let mut signals = st
            .last_signals
            .take()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        match verdict.as_str() {
            "normal" => {
                signals["manual_verdict"] = json!("normal");
                signals["manual_verdict_at"] = json!(now_iso);
                st.status = "normal".to_owned();
                st.last_action = Some("MANUAL_NORMAL".to_owned());
                if sync_openai_degraded {
                    signals["synced_openai_degraded"] = json!(false);
                    self.world
                        .apply_manual_degraded_sync(vm_id, false)
                        .await
                        .map_err(PluginRunError::internal)?;
                }
            }
            "degraded" => {
                signals["manual_verdict"] = json!("degraded");
                signals["manual_verdict_at"] = json!(now_iso);
                st.status = "degraded".to_owned();
                st.last_action = Some("MANUAL_DEGRADED".to_owned());
                if sync_openai_degraded {
                    signals["synced_openai_degraded"] = json!(true);
                    self.world
                        .apply_manual_degraded_sync(vm_id, true)
                        .await
                        .map_err(PluginRunError::internal)?;
                }
            }
            _ => {
                if let Some(obj) = signals.as_object_mut() {
                    obj.remove("manual_verdict");
                    obj.remove("manual_verdict_at");
                }
                st.last_action = Some("MANUAL_CLEAR".to_owned());
            }
        }
        st.last_signals = Some(signals);
        st.updated_at = now_iso;
        self.world
            .save_slot_state(&st)
            .await
            .map_err(PluginRunError::internal)?;
        self.world.on_state_changed();
        self.detail(50).await
    }

    pub async fn update(&self, body: &Value) -> Result<Value, PluginRunError> {
        let Some(obj) = body.as_object() else {
            return Err(PluginRunError::bad_request(
                "invalid_body",
                "请求体必须是 JSON 对象",
            ));
        };
        if let Some(mv) = obj.get("manual_verdict") {
            let Some(m) = mv.as_object() else {
                return Err(PluginRunError::bad_request(
                    "invalid_manual_verdict",
                    "manual_verdict 必须是对象",
                ));
            };
            let vm_id = m.get("vm_id").and_then(Value::as_str).unwrap_or("");
            let verdict = m.get("verdict").and_then(Value::as_str).unwrap_or("");
            let sync = m
                .get("sync_openai_degraded")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            return self.set_manual_verdict(vm_id, verdict, sync).await;
        }
        let existing = self
            .world
            .load_plugin()
            .await
            .map_err(PluginRunError::internal)?;
        let enabled = obj
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| existing.as_ref().map_or(DEFAULT_ENABLED, |r| r.enabled));
        let mut cfg = DubiasFingerprintConfig::from_stored(existing.as_ref().map(|r| &r.config));
        if let Some(patch) = obj.get("config").and_then(Value::as_object) {
            let mut merged = cfg.to_json();
            if let Some(m) = merged.as_object_mut() {
                for (k, v) in patch {
                    m.insert(k.clone(), v.clone());
                }
            }
            cfg = DubiasFingerprintConfig::from_stored(Some(&merged));
        }
        let rec = PluginRecord {
            id: PLUGIN_ID.to_owned(),
            enabled,
            config: cfg.to_json(),
            last_run_at: existing.as_ref().and_then(|r| r.last_run_at.clone()),
            last_run_summary: existing.as_ref().and_then(|r| r.last_run_summary.clone()),
            updated_at: self.now_iso(),
        };
        self.world
            .save_plugin(&rec)
            .await
            .map_err(PluginRunError::internal)?;
        self.world.on_state_changed();
        self.detail(50).await
    }

    pub async fn maybe_run_scheduled(&self) -> Option<DubiasRunResult> {
        let rec = self.world.load_plugin().await.ok().flatten()?;
        if !rec.enabled {
            return None;
        }
        let cfg = DubiasFingerprintConfig::from_stored(Some(&rec.config));
        let now_ms = self.now_ms();
        let interval_ms = (cfg.interval_sec as i64).saturating_mul(1_000);
        let last_ms = rec
            .last_run_at
            .as_deref()
            .and_then(crate::js::date_parse)
            .filter(|v| v.is_finite())
            .map(|v| v as i64)
            .unwrap_or(0);
        if last_ms > 0 && now_ms.saturating_sub(last_ms) < interval_ms {
            return None;
        }
        self.run_internal("scheduled", None, false).await.ok()
    }

    pub async fn run_now(
        &self,
        vm_id: Option<&str>,
        only_untested: bool,
    ) -> Result<DubiasRunResult, PluginRunError> {
        let target = vm_id.map(str::trim).filter(|s| !s.is_empty());
        let trigger = if target.is_some() { "single" } else { "manual" };
        self.run_internal(trigger, target, only_untested).await
    }

    pub async fn start_manual_run(
        self: &Arc<Self>,
        vm_id: Option<&str>,
        only_untested: bool,
    ) -> Result<Value, PluginRunError> {
        let target = vm_id.map(str::trim).filter(|s| !s.is_empty());
        if target.is_some() {
            let out = self.run_now(target, only_untested).await?;
            return Ok(json!({
                "plugin_id": PLUGIN_ID,
                "started": false,
                "async": false,
                "run": out.run,
                "results": out.results,
            }));
        }
        let Ok(guard) = Arc::clone(&self.run_lock).try_lock_owned() else {
            return Err(PluginRunError::conflict(
                "plugin_already_running",
                "dubias-fingerprint 正在执行检测，请稍后重试",
            ));
        };
        let prepared = self.prepare_run(None, only_untested).await?;
        let total = prepared.targets.len();
        if total == 0 {
            drop(guard);
            let out = execute_targets(
                Arc::clone(&self.world),
                Arc::clone(&self.now),
                "manual".to_owned(),
                None,
                prepared,
            )
            .await?;
            return Ok(json!({
                "plugin_id": PLUGIN_ID,
                "started": false,
                "async": false,
                "run": out.run,
                "results": out.results,
            }));
        }
        let concurrency = prepared.cfg.concurrency.clamp(1, 4);
        self.running.store(true, Ordering::SeqCst);
        let running = Arc::clone(&self.running);
        let world = Arc::clone(&self.world);
        let now = Arc::clone(&self.now);
        tokio::spawn(async move {
            let _guard = guard;
            let _flag = RunningGuard(running);
            let _ = execute_targets(world, now, "manual".to_owned(), None, prepared).await;
        });
        Ok(json!({
            "plugin_id": PLUGIN_ID,
            "started": true,
            "async": true,
            "total": total,
            "concurrency": concurrency,
            "results": [],
        }))
    }

    async fn prepare_run(
        &self,
        target_vm_id: Option<&str>,
        only_untested: bool,
    ) -> Result<PreparedRun, PluginRunError> {
        if !dubias::installed() {
            return Err(PluginRunError::conflict(
                "scorer_not_installed",
                "当前服务端未安装指纹评分器，未发送模型请求；请在槽位测试页使用浏览器本地评分",
            ));
        }
        let rec = self
            .world
            .load_plugin()
            .await
            .map_err(PluginRunError::internal)?;
        let enabled = rec.as_ref().map_or(DEFAULT_ENABLED, |r| r.enabled);
        let cfg = DubiasFingerprintConfig::from_stored(rec.as_ref().map(|r| &r.config));

        let existing_states = self
            .world
            .load_slot_states()
            .await
            .map_err(PluginRunError::internal)?;
        let deg_states = self
            .world
            .load_openai_degraded_states()
            .await
            .unwrap_or_default();
        let all_slots = self.world.list_openai_slots().await;
        let targets: Vec<OpenAiSlotInfo> = all_slots
            .into_iter()
            .filter(|s| {
                if let Some(id) = target_vm_id {
                    return s.id == id;
                }
                if s.status != "running" {
                    return false;
                }
                if only_untested {
                    let has_own = existing_states.get(&s.id).is_some_and(|r| {
                        r.last_probe_at.is_some() && has_valid_ranking(r.last_signals.as_ref())
                    });
                    let has_inherited = deg_states
                        .get(&s.id)
                        .and_then(inherited_dubias_from_degraded)
                        .is_some();
                    return !has_own && !has_inherited;
                }
                true
            })
            .collect();
        if let Some(id) = target_vm_id {
            if targets.is_empty() {
                return Err(PluginRunError::not_found(
                    "slot_not_found",
                    format!("未找到槽位: {id}"),
                ));
            }
            if targets[0].status != "running" {
                return Err(PluginRunError::conflict(
                    "slot_not_running",
                    format!("槽位 {id} 当前未运行"),
                ));
            }
        }
        Ok(PreparedRun {
            enabled,
            cfg,
            targets,
            existing_states,
        })
    }

    async fn run_internal(
        &self,
        trigger_kind: &str,
        target_vm_id: Option<&str>,
        only_untested: bool,
    ) -> Result<DubiasRunResult, PluginRunError> {
        let Ok(_guard) = self.run_lock.try_lock() else {
            return Err(PluginRunError::conflict(
                "plugin_already_running",
                "dubias-fingerprint 正在执行检测，请稍后重试",
            ));
        };
        self.running.store(true, Ordering::SeqCst);
        let _flag = RunningGuard(Arc::clone(&self.running));
        let prepared = self.prepare_run(target_vm_id, only_untested).await?;
        if trigger_kind == "scheduled" {
            // Claim the interval first: an interrupted round must not restart every tick.
            self.world
                .update_last_run(
                    prepared.enabled,
                    &prepared.cfg.to_json(),
                    &self.now_iso(),
                    &Value::Null,
                )
                .await
                .map_err(PluginRunError::internal)?;
        }
        execute_targets(
            Arc::clone(&self.world),
            Arc::clone(&self.now),
            trigger_kind.to_owned(),
            target_vm_id.map(str::to_owned),
            prepared,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    #[test]
    fn interpret_score_keeps_top_model_and_probability_for_match_mismatch_and_low_confidence() {
        let high_match = json!({
            "bank": dubias::BANK,
            "candidates": dubias::BANK_SIZE,
            "valid": 3,
            "code": "ranked",
            "prediction": "gpt-6.3-astra",
            "confidence": 0.986,
            "target_rank": 1,
            "target_probability": 0.986,
        });
        let m = interpret_score("gpt-6.3-astra", &high_match, 0.95, Some("gpt-6.3-astra"));
        assert_eq!(m.code, "match");
        assert_eq!(m.status, "normal");
        assert_eq!(m.top_model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(m.top_probability, Some(0.986));
        assert!(m.detail.contains("98.6%"));

        let mismatch = json!({
            "bank": dubias::BANK,
            "candidates": dubias::BANK_SIZE,
            "valid": 3,
            "code": "ranked",
            "prediction": "gpt-6.2-sol",
            "confidence": 0.972,
            "target_rank": 5,
            "target_probability": 0.008,
        });
        let bad = interpret_score("gpt-6.3-astra", &mismatch, 0.95, Some("gpt-6.3-astra"));
        assert_eq!(bad.code, "mismatch");
        assert_eq!(bad.status, "degraded");
        assert_eq!(bad.top_model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(bad.target_rank, Some(5));
        assert!(bad.detail.contains("gpt-6.2-sol"));

        let low = json!({
            "bank": dubias::BANK,
            "candidates": dubias::BANK_SIZE,
            "valid": 3,
            "code": "ranked",
            "prediction": "gpt-6.2-sol",
            "confidence": 0.614,
            "target_rank": 2,
            "target_probability": 0.312,
        });
        let lc = interpret_score("gpt-6.3-astra", &low, 0.95, Some("gpt-6.3-astra"));
        assert_eq!(lc.code, "low_confidence");
        assert_eq!(lc.status, "unknown");
        assert_eq!(lc.top_model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(lc.top_probability, Some(0.614));
        assert_eq!(lc.evidence["top_probability"], 0.614);
        assert!(lc.detail.contains("61.4%"));
    }

    #[derive(Default)]
    struct MockState {
        plugin: Option<PluginRecord>,
        states: HashMap<String, PluginSlotStateRecord>,
        deg_states: HashMap<String, PluginSlotStateRecord>,
        runs: Vec<PluginRunRecord>,
        syncs: Vec<(String, bool)>,
        suspects: Vec<String>,
    }

    struct MockWorld(Mutex<MockState>);
    impl DubiasFingerprintWorld for MockWorld {
        fn list_openai_slots(&self) -> BoxFut<'_, Vec<OpenAiSlotInfo>> {
            Box::pin(async {
                vec![OpenAiSlotInfo {
                    id: "gpt-slot-02".into(),
                    name: "slot-02".into(),
                    email: Some("a@example.com".into()),
                    status: "running".into(),
                    schedulable: true,
                    proxy_id: None,
                    proxy_host: None,
                    proxy_port: None,
                    proxy_label: None,
                    schedule_level: None,
                    plan_type: None,
                    binding: None,
                }]
            })
        }
        fn fingerprint_sample<'a>(&'a self, _: &'a str, _: &'a Value) -> BoxFut<'a, Value> {
            Box::pin(async { json!({"ok": false}) })
        }
        fn load_plugin(&self) -> BoxFut<'_, Result<Option<PluginRecord>, String>> {
            let p = self.0.lock().plugin.clone();
            Box::pin(async move { Ok(p) })
        }
        fn save_plugin<'a>(&'a self, rec: &'a PluginRecord) -> BoxFut<'a, Result<(), String>> {
            self.0.lock().plugin = Some(rec.clone());
            Box::pin(async { Ok(()) })
        }
        fn update_last_run<'a>(
            &'a self,
            _: bool,
            _: &'a Value,
            _: &'a str,
            _: &'a Value,
        ) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn load_slot_states(
            &self,
        ) -> BoxFut<'_, Result<HashMap<String, PluginSlotStateRecord>, String>> {
            let s = self.0.lock().states.clone();
            Box::pin(async move { Ok(s) })
        }
        fn get_slot_state<'a>(
            &'a self,
            id: &'a str,
        ) -> BoxFut<'a, Result<Option<PluginSlotStateRecord>, String>> {
            let s = self.0.lock().states.get(id).cloned();
            Box::pin(async move { Ok(s) })
        }
        fn save_slot_state<'a>(
            &'a self,
            rec: &'a PluginSlotStateRecord,
        ) -> BoxFut<'a, Result<(), String>> {
            self.0.lock().states.insert(rec.vm_id.clone(), rec.clone());
            Box::pin(async { Ok(()) })
        }
        fn insert_run<'a>(
            &'a self,
            rec: &'a PluginRunRecord,
        ) -> BoxFut<'a, Result<PluginRunRecord, String>> {
            let r = rec.clone();
            self.0.lock().runs.push(r.clone());
            Box::pin(async move { Ok(r) })
        }
        fn list_runs(&self, _: i64) -> BoxFut<'_, Result<Vec<PluginRunRecord>, String>> {
            let r = self.0.lock().runs.clone();
            Box::pin(async move { Ok(r) })
        }
        fn load_openai_degraded_states(
            &self,
        ) -> BoxFut<'_, Result<HashMap<String, PluginSlotStateRecord>, String>> {
            let s = self.0.lock().deg_states.clone();
            Box::pin(async move { Ok(s) })
        }
        fn apply_manual_degraded_sync<'a>(
            &'a self,
            id: &'a str,
            deg: bool,
        ) -> BoxFut<'a, Result<(), String>> {
            self.0.lock().syncs.push((id.to_owned(), deg));
            Box::pin(async { Ok(()) })
        }
        fn note_manual_suspected_recovery<'a>(
            &'a self,
            id: &'a str,
            _: &'a str,
            _: &'a str,
            _: &'a Value,
            _: &'a str,
        ) -> BoxFut<'a, Result<bool, String>> {
            self.0.lock().suspects.push(id.to_owned());
            Box::pin(async { Ok(true) })
        }
        fn on_state_changed(&self) {}
    }

    #[tokio::test]
    async fn detail_inherits_dubias_evidence_and_manual_verdict_syncs() {
        let mut st = MockState::default();
        st.deg_states.insert(
            "gpt-slot-02".into(),
            PluginSlotStateRecord {
                plugin_id: "openai-degraded".into(),
                vm_id: "gpt-slot-02".into(),
                status: "degraded".into(),
                restricted: true,
                restricted_reason: Some(MANUAL_RESTRICTION.into()),
                last_signals: Some(json!({
                    "quality": {
                        "model": "gpt-6.3-astra",
                        "suspected_recovered": true,
                        "suspected_recovered_at": "2026-12-23T16:00:00.000Z",
                        "last": {
                            "at": "2026-12-23T16:00:00.000Z",
                            "method": "dubias-v1",
                            "fingerprint": {
                                "bank": dubias::BANK,
                                "candidates": dubias::BANK_SIZE,
                                "valid": 3,
                                "code": "match",
                                "prediction": "gpt-6.3-astra",
                                "confidence": 0.991,
                                "target_rank": 1,
                                "target_probability": 0.991,
                            }
                        }
                    }
                })),
                ..Default::default()
            },
        );
        let world = Arc::new(MockWorld(Mutex::new(st)));
        let mon = DubiasFingerprintMonitor::new(world.clone(), Arc::new(|| 1_800_000_000_000));
        let detail = mon.detail(20).await.unwrap();
        let row = &detail["slots"][0];
        assert_eq!(row["suspected_recovered"], true);
        assert_eq!(row["last_signals"]["top_model"], "gpt-6.3-astra");
        assert_eq!(row["last_signals"]["top_probability"], 0.991);
        assert_eq!(row["last_signals"]["inherited_from"], "openai-degraded");
        mon.set_manual_verdict("gpt-slot-02", "normal", true)
            .await
            .unwrap();
        assert_eq!(
            world.0.lock().syncs,
            vec![("gpt-slot-02".to_owned(), false)]
        );
    }

    #[test]
    fn interpret_score_distinguishes_quota_exhausted_cooldown_and_timeout() {
        let q = interpret_score(
            "gpt-6.3-astra",
            &json!({"bank": dubias::BANK, "candidates": dubias::BANK_SIZE, "valid": 0, "code": "quota_exhausted"}),
            0.95,
            None,
        );
        assert_eq!(q.code, "quota_exhausted");
        assert!(q.detail.contains("额度已用尽"));

        let c = interpret_score(
            "gpt-6.3-astra",
            &json!({"bank": dubias::BANK, "candidates": dubias::BANK_SIZE, "valid": 0, "code": "cooldown"}),
            0.95,
            None,
        );
        assert_eq!(c.code, "cooldown");
        assert!(c.detail.contains("冷却期"));

        let t = interpret_score(
            "gpt-6.3-astra",
            &json!({"bank": dubias::BANK, "candidates": dubias::BANK_SIZE, "valid": 0, "code": "timeout"}),
            0.95,
            None,
        );
        assert_eq!(t.code, "timeout");
        assert!(t.detail.contains("360 秒"));
        assert!(t.detail.contains("75 秒"));

        let ov = interpret_score(
            "gpt-6.3-astra",
            &json!({"bank": dubias::BANK, "candidates": dubias::BANK_SIZE, "valid": 1, "code": "output_overflow"}),
            0.95,
            None,
        );
        assert_eq!(ov.code, "output_overflow");
        assert!(ov.detail.contains("超长"));
    }

    #[test]
    fn inherited_dubias_accepts_combined_method() {
        let deg = PluginSlotStateRecord {
            plugin_id: "openai-degraded".into(),
            vm_id: "gpt-slot-02".into(),
            status: "normal".into(),
            last_signals: Some(json!({
                "quality": {
                    "model": "gpt-6.3-astra",
                    "last": {
                        "at": "2026-12-23T18:00:00.000Z",
                        "method": "audio-and-dubias-v1",
                        "audio": "pass",
                        "behavior": "pass",
                        "fingerprint": {
                            "bank": dubias::BANK,
                            "candidates": dubias::BANK_SIZE,
                            "valid": 3,
                            "code": "match",
                            "prediction": "gpt-6.3-astra",
                            "confidence": 0.992,
                            "target_rank": 1,
                            "target_probability": 0.992,
                        }
                    }
                }
            })),
            ..Default::default()
        };
        let (status, _, _, _, sig) = inherited_dubias_from_degraded(&deg).expect("should inherit");
        assert_eq!(status, "normal");
        assert_eq!(sig["top_model"], "gpt-6.3-astra");
        assert_eq!(sig["top_probability"], 0.992);
    }

    #[tokio::test]
    async fn transient_failure_preserves_previous_valid_ranking() {
        let mut st = MockState::default();
        st.states.insert(
            "gpt-slot-02".into(),
            PluginSlotStateRecord {
                plugin_id: PLUGIN_ID.into(),
                vm_id: "gpt-slot-02".into(),
                status: "normal".into(),
                last_probe_at: Some("2026-12-23T17:00:00.000Z".into()),
                last_probe_result: Some("normal".into()),
                last_probe_detail: Some("最高概率 GPT-6.3 Astra (99.1%)".into()),
                last_model: Some("gpt-6.3-astra".into()),
                last_signals: Some(json!({
                    "method": dubias::METHOD,
                    "top_model": "gpt-6.3-astra",
                    "top_display_name": "GPT-6.3 Astra",
                    "top_probability": 0.991,
                    "target_model": "gpt-6.3-astra",
                    "target_rank": 1,
                    "target_probability": 0.991,
                    "valid": 3,
                    "code": "match",
                })),
                ..Default::default()
            },
        );
        let world = Arc::new(MockWorld(Mutex::new(st)));
        let existing = world.0.lock().states.clone();
        let out = execute_targets(
            world.clone(),
            Arc::new(|| 1_800_000_000_000),
            "manual".into(),
            Some("gpt-slot-02".into()),
            PreparedRun {
                enabled: false,
                cfg: DubiasFingerprintConfig::default(),
                targets: vec![OpenAiSlotInfo {
                    id: "gpt-slot-02".into(),
                    name: "02".into(),
                    email: None,
                    status: "running".into(),
                    schedulable: true,
                    proxy_id: None,
                    proxy_host: None,
                    proxy_port: None,
                    proxy_label: None,
                    schedule_level: None,
                    plan_type: None,
                    binding: None,
                }],
                existing_states: existing,
            },
        )
        .await
        .unwrap();
        assert_eq!(out.results[0]["preserved_previous"], true);
        let saved = world.0.lock().states["gpt-slot-02"].clone();
        assert_eq!(saved.status, "normal");
        assert_eq!(
            saved.last_signals.as_ref().unwrap()["top_model"],
            "gpt-6.3-astra"
        );
        assert!(saved.last_error.is_some());
    }
}
