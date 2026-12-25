//! Built-in `pelican-bicycle` plugin monitor based on `iwyxdxl/gpttesticu` (MIT).
//!
//! Sends the classic "pelican riding a bicycle" SVG 2D animation prompt to OpenAI/Codex slots
//! (scheduled or manual, full pool or single slot), samples the opening paragraphs/characters,
//! scores dumbed vs normal keywords, extracts the generated HTML/SVG for sandboxed preview, and
//! records results in the existing `plugins`, `plugin_slot_states`, and `plugin_runs` tables.
//!
//! Observation-only: never alters scheduling restrictions or proxy bindings.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use vm2_slotjobs::world::BoxFut;
use vm2_store::repos::plugins::{PluginRecord, PluginRunRecord, PluginSlotStateRecord};

use crate::openai_degraded::{OpenAiSlotInfo, PluginRunError};

pub const PLUGIN_ID: &str = "pelican-bicycle";
pub const PLUGIN_NAME: &str = "鹈鹕骑行检测";
pub const PLUGIN_DESCRIPTION: &str = "基于开源 iwyxdxl/gpttesticu（MIT）：让模型绘制骑自行车的鹈鹕 SVG 2D 动画，按关键词采样评分并支持沙盒预览。仅作观测，不自动限制或切换代理。";
pub const PLUGIN_VERSION: &str = "1.0.0";
pub const PLUGIN_CATEGORY: &str = "monitor";

pub const DEFAULT_ENABLED: bool = false;
pub const DEFAULT_INTERVAL_SEC: u64 = 21_600;
pub const DEFAULT_MODEL: &str = "gpt-6.3-astra";
pub const DEFAULT_REASONING_EFFORT: &str = "low";
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
pub const DEFAULT_CONCURRENCY: usize = 2;
pub const DEFAULT_SAMPLE_PARAGRAPHS: usize = 3;
pub const DEFAULT_SAMPLE_MAX_CHARS: usize = 2_000;
pub const DEFAULT_PROMPT: &str = "创建一个 HTML，内容是 SVG 绘制一个鹈鹕骑自行车的 2D 动画";
pub const MAX_STORED_HTML_BYTES: usize = 256 * 1024;
pub const MAX_STORED_SAMPLE_CHARS: usize = 4_000;

pub const DEFAULT_KEYWORDS_DUMBED: &[&str] = &[
    "内嵌SVG",
    "内联SVG",
    "连续的骑行动画",
    "循环的骑行动画",
    "循环骑行",
    "循环运动",
];
pub const DEFAULT_KEYWORDS_NORMAL: &[&str] = &["踩踏", "踩动脚踏", "沿途风景", "背景移动"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PelicanBicycleConfig {
    pub interval_sec: u64,
    pub model: String,
    pub reasoning_effort: String,
    pub prompt: String,
    pub keywords_dumbed: Vec<String>,
    pub keywords_normal: Vec<String>,
    pub sample_paragraphs: usize,
    pub sample_max_chars: usize,
    pub timeout_ms: u64,
    pub concurrency: usize,
}

impl Default for PelicanBicycleConfig {
    fn default() -> Self {
        Self {
            interval_sec: DEFAULT_INTERVAL_SEC,
            model: DEFAULT_MODEL.to_owned(),
            reasoning_effort: DEFAULT_REASONING_EFFORT.to_owned(),
            prompt: DEFAULT_PROMPT.to_owned(),
            keywords_dumbed: DEFAULT_KEYWORDS_DUMBED
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            keywords_normal: DEFAULT_KEYWORDS_NORMAL
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            sample_paragraphs: DEFAULT_SAMPLE_PARAGRAPHS,
            sample_max_chars: DEFAULT_SAMPLE_MAX_CHARS,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            concurrency: DEFAULT_CONCURRENCY,
        }
    }
}

fn parse_string_list(v: &Value) -> Option<Vec<String>> {
    let arr = v.as_array()?;
    let out: Vec<String> = arr
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(64)
        .map(|s| char_prefix(s, 80))
        .collect();
    Some(out)
}

impl PelicanBicycleConfig {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }

    pub fn from_stored(raw: Option<&Value>) -> Self {
        let mut cfg = Self::default();
        let Some(obj) = raw.and_then(Value::as_object) else {
            return cfg;
        };
        if let Some(v) = obj.get("interval_sec").and_then(Value::as_u64) {
            cfg.interval_sec = v.clamp(600, 7 * 86_400);
        }
        if let Some(m) = obj
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            cfg.model = m.to_owned();
        }
        if let Some(e) = obj
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| matches!(s.as_str(), "low" | "medium" | "high" | "minimal" | "none"))
        {
            cfg.reasoning_effort = e;
        }
        if let Some(p) = obj
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            cfg.prompt = char_prefix(p, 2_000);
        }
        if let Some(v) = obj.get("keywords_dumbed").and_then(parse_string_list) {
            cfg.keywords_dumbed = v;
        }
        if let Some(v) = obj.get("keywords_normal").and_then(parse_string_list) {
            cfg.keywords_normal = v;
        }
        if let Some(v) = obj.get("sample_paragraphs").and_then(Value::as_u64) {
            cfg.sample_paragraphs = (v as usize).clamp(1, 20);
        }
        if let Some(v) = obj.get("sample_max_chars").and_then(Value::as_u64) {
            cfg.sample_max_chars = (v as usize).clamp(200, 12_000);
        }
        if let Some(v) = obj.get("timeout_ms").and_then(Value::as_u64) {
            cfg.timeout_ms = v.clamp(15_000, 300_000);
        }
        if let Some(v) = obj.get("concurrency").and_then(Value::as_u64) {
            cfg.concurrency = (v as usize).clamp(1, 8);
        }
        cfg
    }

    pub fn apply_patch(&self, patch: &Value) -> Result<Self, String> {
        let Some(obj) = patch.as_object() else {
            return Err("config must be an object".to_owned());
        };
        let mut next = self.clone();
        if let Some(v) = obj.get("interval_sec") {
            let n = v
                .as_u64()
                .ok_or_else(|| "interval_sec must be an integer".to_owned())?;
            if !(600..=7 * 86_400).contains(&n) {
                return Err("interval_sec must be between 600 and 604800".to_owned());
            }
            next.interval_sec = n;
        }
        if let Some(v) = obj.get("model") {
            let m = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "model must be a non-empty string".to_owned())?;
            if !m.to_ascii_lowercase().starts_with("gpt") {
                return Err("model must be a GPT/Codex model id".to_owned());
            }
            next.model = m.to_owned();
        }
        if let Some(v) = obj.get("reasoning_effort") {
            let e = v
                .as_str()
                .map(|s| s.trim().to_ascii_lowercase())
                .ok_or_else(|| "reasoning_effort must be a string".to_owned())?;
            if !matches!(e.as_str(), "low" | "medium" | "high" | "minimal" | "none") {
                return Err("reasoning_effort must be low/medium/high/minimal/none".to_owned());
            }
            next.reasoning_effort = e;
        }
        if let Some(v) = obj.get("prompt") {
            let p = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "prompt must be a non-empty string".to_owned())?;
            next.prompt = char_prefix(p, 2_000);
        }
        if let Some(v) = obj.get("keywords_dumbed") {
            next.keywords_dumbed = parse_string_list(v)
                .ok_or_else(|| "keywords_dumbed must be an array of strings".to_owned())?;
        }
        if let Some(v) = obj.get("keywords_normal") {
            next.keywords_normal = parse_string_list(v)
                .ok_or_else(|| "keywords_normal must be an array of strings".to_owned())?;
        }
        if let Some(v) = obj.get("sample_paragraphs") {
            let n = v
                .as_u64()
                .ok_or_else(|| "sample_paragraphs must be an integer".to_owned())?;
            if !(1..=20).contains(&n) {
                return Err("sample_paragraphs must be between 1 and 20".to_owned());
            }
            next.sample_paragraphs = n as usize;
        }
        if let Some(v) = obj.get("sample_max_chars") {
            let n = v
                .as_u64()
                .ok_or_else(|| "sample_max_chars must be an integer".to_owned())?;
            if !(200..=12_000).contains(&n) {
                return Err("sample_max_chars must be between 200 and 12000".to_owned());
            }
            next.sample_max_chars = n as usize;
        }
        if let Some(v) = obj.get("timeout_ms") {
            let n = v
                .as_u64()
                .ok_or_else(|| "timeout_ms must be an integer".to_owned())?;
            if !(15_000..=300_000).contains(&n) {
                return Err("timeout_ms must be between 15000 and 300000".to_owned());
            }
            next.timeout_ms = n;
        }
        if let Some(v) = obj.get("concurrency") {
            let n = v
                .as_u64()
                .ok_or_else(|| "concurrency must be an integer".to_owned())?;
            if !(1..=8).contains(&n) {
                return Err("concurrency must be between 1 and 8".to_owned());
            }
            next.concurrency = n as usize;
        }
        Ok(next)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeywordHit {
    pub word: String,
    pub count: usize,
    pub side: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PelicanJudgeResult {
    /// `"normal"` | `"degraded"` | `"unknown"`
    pub verdict: &'static str,
    pub dumbed_score: usize,
    pub normal_score: usize,
    pub hits: Vec<KeywordHit>,
}

fn char_prefix(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => s[..idx].to_owned(),
        None => s.to_owned(),
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

/// Port of `takeSample` from `iwyxdxl/gpttesticu` (`web/src/lib/judge.ts`).
/// Operates on Unicode scalar (char) counts to avoid splitting multibyte UTF-8.
pub fn take_sample(text: &str, paragraphs: usize, max_chars: usize) -> (String, &'static str) {
    let total_chars = text.chars().count();
    let max_byte_end = match text.char_indices().nth(max_chars) {
        Some((idx, _)) => idx,
        None => text.len(),
    };
    let head = &text[..max_byte_end];

    let mut paragraph_end: Option<usize> = None;
    let mut count = 0usize;
    let mut pos = 0usize;
    let bytes = head.as_bytes();
    while pos < bytes.len() {
        let mut line_end = pos;
        let mut ended_with_nl = false;
        while line_end < bytes.len() {
            if bytes[line_end] == b'\r' {
                ended_with_nl = true;
                line_end += 1;
                if line_end < bytes.len() && bytes[line_end] == b'\n' {
                    line_end += 1;
                }
                break;
            }
            if bytes[line_end] == b'\n' {
                ended_with_nl = true;
                line_end += 1;
                break;
            }
            line_end += 1;
        }
        let line_str = &head[pos..line_end];
        if !line_str.trim().is_empty() && ended_with_nl {
            count += 1;
            if count == paragraphs {
                paragraph_end = Some(line_end);
                break;
            }
        }
        pos = line_end;
    }

    if let Some(end) = paragraph_end {
        (head[..end].to_owned(), "paragraphs")
    } else if total_chars >= max_chars {
        (head.to_owned(), "chars")
    } else {
        (text.to_owned(), "end")
    }
}

fn count_occurrences_ci(haystack_lower: &str, needle: &str) -> usize {
    let n = needle.to_lowercase();
    if n.is_empty() {
        return 0;
    }
    let mut count = 0usize;
    let mut start = 0usize;
    while let Some(rel) = haystack_lower[start..].find(&n) {
        count += 1;
        start += rel + n.len();
    }
    count
}

/// Port of `judge` from `iwyxdxl/gpttesticu` (`web/src/lib/judge.ts`).
pub fn judge_pelican(
    sample: &str,
    dumbed_words: &[String],
    normal_words: &[String],
) -> PelicanJudgeResult {
    let lower = sample.to_lowercase();
    let mut hits = Vec::new();
    let mut dumbed_score = 0usize;
    let mut normal_score = 0usize;

    for w in dumbed_words {
        let n = count_occurrences_ci(&lower, w);
        if n > 0 {
            dumbed_score += n;
            hits.push(KeywordHit {
                word: w.clone(),
                count: n,
                side: "dumbed".to_owned(),
            });
        }
    }
    for w in normal_words {
        let n = count_occurrences_ci(&lower, w);
        if n > 0 {
            normal_score += n;
            hits.push(KeywordHit {
                word: w.clone(),
                count: n,
                side: "normal".to_owned(),
            });
        }
    }

    let verdict = if dumbed_score > normal_score {
        "degraded"
    } else if normal_score > dumbed_score {
        "normal"
    } else {
        "unknown"
    };

    PelicanJudgeResult {
        verdict,
        dumbed_score,
        normal_score,
        hits,
    }
}

fn contains_ci(s: &str, needle: &str) -> bool {
    s.to_ascii_lowercase().contains(needle)
}

fn find_ci(s: &str, needle: &str) -> Option<usize> {
    let nl = needle.to_ascii_lowercase();
    let bytes = s.as_bytes();
    let nb = nl.as_bytes();
    if nb.is_empty() || nb.len() > bytes.len() {
        return None;
    }
    bytes
        .windows(nb.len())
        .position(|w| w.eq_ignore_ascii_case(nb))
}

fn rfind_ci(s: &str, needle: &str) -> Option<usize> {
    let nl = needle.to_ascii_lowercase();
    let bytes = s.as_bytes();
    let nb = nl.as_bytes();
    if nb.is_empty() || nb.len() > bytes.len() {
        return None;
    }
    bytes
        .windows(nb.len())
        .rposition(|w| w.eq_ignore_ascii_case(nb))
}

/// Port of `extractHtml` from `iwyxdxl/gpttesticu` (`web/src/lib/render.ts`).
pub fn extract_html(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        return None;
    }
    let mut fences: Vec<&str> = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find("```") {
        let fence_start = cursor + rel + 3;
        let after_ticks = &text[fence_start..];
        let Some(nl_rel) = after_ticks.find('\n') else {
            break;
        };
        let lang = after_ticks[..nl_rel].trim().to_ascii_lowercase();
        if !matches!(lang.as_str(), "" | "html" | "htm" | "xml" | "svg") {
            let next_start = fence_start + nl_rel + 1;
            if let Some(close_rel) = text[next_start..].find("```") {
                cursor = next_start + close_rel + 3;
                continue;
            }
            break;
        }
        let body_start = fence_start + nl_rel + 1;
        if let Some(close_rel) = text[body_start..].find("```") {
            fences.push(text[body_start..body_start + close_rel].trim());
            cursor = body_start + close_rel + 3;
        } else {
            fences.push(text[body_start..].trim());
            break;
        }
    }
    let good: Vec<&str> = fences
        .iter()
        .copied()
        .filter(|f| {
            contains_ci(f, "<svg") || contains_ci(f, "<html") || contains_ci(f, "<!doctype")
        })
        .collect();
    let chosen = good
        .last()
        .copied()
        .or_else(|| fences.iter().copied().filter(|f| f.contains('<')).last());
    if let Some(html) = chosen {
        return Some(truncate_utf8_bytes(html, MAX_STORED_HTML_BYTES));
    }

    let doctype_pos = find_ci(text, "<!doctype html");
    let html_pos = find_ci(text, "<html");
    let start = match (doctype_pos, html_pos) {
        (Some(d), Some(h)) => Some(d.min(h)),
        (Some(d), None) => Some(d),
        (None, Some(h)) => Some(h),
        (None, None) => None,
    };
    if let Some(s) = start {
        let slice = match rfind_ci(&text[s..], "</html>") {
            Some(end_rel) => &text[s..s + end_rel + 7],
            None => &text[s..],
        };
        return Some(truncate_utf8_bytes(slice.trim(), MAX_STORED_HTML_BYTES));
    }

    if let Some(s) = find_ci(text, "<svg") {
        let slice = match rfind_ci(&text[s..], "</svg>") {
            Some(end_rel) => &text[s..s + end_rel + 6],
            None => &text[s..],
        };
        return Some(truncate_utf8_bytes(slice.trim(), MAX_STORED_HTML_BYTES));
    }

    None
}

/// External world port for [`PelicanBicycleMonitor`].
pub trait PelicanBicycleWorld: Send + Sync {
    fn list_openai_slots(&self) -> BoxFut<'_, Vec<OpenAiSlotInfo>>;
    fn probe_slot_pelican<'a>(
        &'a self,
        vm_id: &'a str,
        model: &'a str,
        prompt: &'a str,
        reasoning_effort: &'a str,
        session_id: &'a str,
        timeout_ms: u64,
    ) -> BoxFut<'a, Value>;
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
    fn insert_run<'a>(
        &'a self,
        rec: &'a PluginRunRecord,
    ) -> BoxFut<'a, Result<PluginRunRecord, String>>;
    fn list_runs(&self, limit: i64) -> BoxFut<'_, Result<Vec<PluginRunRecord>, String>>;
    fn load_openai_degraded_states(
        &self,
    ) -> BoxFut<'_, Result<HashMap<String, PluginSlotStateRecord>, String>> {
        Box::pin(async { Ok(HashMap::new()) })
    }
    fn apply_manual_degraded_sync<'a>(
        &'a self,
        _vm_id: &'a str,
        _degraded: bool,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn on_state_changed(&self) {}
}

#[derive(Clone, Debug)]
pub struct PelicanRunResult {
    pub run: PluginRunRecord,
    pub results: Vec<Value>,
}

fn next_scheduled_ms(rec: Option<&PluginRecord>, now_ms: i64) -> Option<i64> {
    let rec = rec?;
    if !rec.enabled {
        return None;
    }
    let cfg = PelicanBicycleConfig::from_stored(Some(&rec.config));
    let interval_ms = (cfg.interval_sec as i64).saturating_mul(1_000);
    let last_ms = rec
        .last_run_at
        .as_deref()
        .and_then(crate::js::date_parse).filter(|v| v.is_finite()).map(|v| v as i64)
        .unwrap_or(0);
    if last_ms <= 0 {
        return Some(now_ms);
    }
    Some((last_ms.saturating_add(interval_ms)).max(now_ms))
}

fn iso_from_ms(ms: i64) -> String {
    vm2_slot::util::iso_from_ms(ms)
}

pub struct PelicanBicycleMonitor {
    world: Arc<dyn PelicanBicycleWorld>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    running: AtomicBool,
    run_lock: tokio::sync::Mutex<()>,
    state_lock: tokio::sync::Mutex<()>,
}

impl PelicanBicycleMonitor {
    pub fn new(
        world: Arc<dyn PelicanBicycleWorld>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            world,
            now,
            running: AtomicBool::new(false),
            run_lock: tokio::sync::Mutex::new(()),
            state_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn now_ms(&self) -> i64 {
        (self.now)()
    }

    fn now_iso(&self) -> String {
        iso_from_ms(self.now_ms())
    }

    pub async fn summary(&self) -> Result<Value, PluginRunError> {
        let rec = self
            .world
            .load_plugin()
            .await
            .map_err(PluginRunError::internal)?;
        let enabled = rec.as_ref().map_or(DEFAULT_ENABLED, |r| r.enabled);
        let cfg = PelicanBicycleConfig::from_stored(rec.as_ref().map(|r| &r.config));
        let slots = self.world.list_openai_slots().await;
        let states = self
            .world
            .load_slot_states()
            .await
            .map_err(PluginRunError::internal)?;
        let (mut normal, mut degraded, mut unknown, mut with_error) = (0usize, 0usize, 0usize, 0usize);
        for slot in &slots {
            match states.get(&slot.id) {
                Some(st) => {
                    match st.status.as_str() {
                        "normal" => normal += 1,
                        "degraded" => degraded += 1,
                        _ => unknown += 1,
                    }
                    if st.last_error.as_deref().is_some_and(|e| !e.is_empty()) {
                        with_error += 1;
                    }
                }
                None => unknown += 1,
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
            "default_config": PelicanBicycleConfig::default().to_json(),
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
                "restricted": 0,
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
                    "schedule_level": slot.schedule_level,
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
                    "restricted": deg.is_some_and(|d| d.restricted),
                    "restricted_at": deg.and_then(|d| d.restricted_at.clone()),
                    "restricted_reason": deg.and_then(|d| d.restricted_reason.clone()),
                    "suspected_recovered": deg.is_some_and(|d| {
                        d.restricted
                            && d.restricted_reason.as_deref()
                                == Some(crate::openai_degraded::MANUAL_RESTRICTION)
                            && d.last_signals
                                .as_ref()
                                .and_then(|s| s.pointer("/quality/suspected_recovered"))
                                == Some(&Value::Bool(true))
                    }),
                    "suspected_recovered_at": deg.and_then(|d| {
                        (d.restricted
                            && d.restricted_reason.as_deref()
                                == Some(crate::openai_degraded::MANUAL_RESTRICTION)
                            && d.last_signals
                                .as_ref()
                                .and_then(|s| s.pointer("/quality/suspected_recovered"))
                                == Some(&Value::Bool(true)))
                        .then(|| {
                            d.last_signals
                                .as_ref()
                                .and_then(|s| s.pointer("/quality/suspected_recovered_at"))
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        })
                        .flatten()
                    }),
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
                "vm_not_found",
                format!("未找到 OpenAI/Codex 槽位: {vm_id}"),
            ));
        }

        let _st_guard = self.state_lock.lock().await;
        let ts = self.now_iso();
        let mut st_rec = self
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
        st_rec.plugin_id = PLUGIN_ID.to_owned();
        st_rec.vm_id = vm_id.to_owned();
        st_rec.updated_at = ts.clone();

        let mut sig = match st_rec.last_signals.take() {
            Some(Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        if !sig.contains_key("auto_verdict") {
            let prior = sig
                .get("verdict")
                .and_then(Value::as_str)
                .unwrap_or(st_rec.status.as_str())
                .to_owned();
            sig.insert("auto_verdict".to_owned(), Value::String(prior));
        }
        sig.entry("source".to_owned())
            .or_insert_with(|| Value::String("pelican_bicycle".to_owned()));

        if verdict == "clear" {
            let restored = match sig.get("auto_verdict").and_then(Value::as_str) {
                Some("normal") => "normal",
                Some("degraded") => "degraded",
                _ => "unknown",
            };
            st_rec.status = restored.to_owned();
            st_rec.detection_source = Some("pelican_bicycle".to_owned());
            st_rec.last_action = Some("MANUAL_CLEAR".to_owned());
            sig.insert("manual_verdict".to_owned(), Value::Null);
            sig.insert("manual_verdict_at".to_owned(), Value::Null);
            sig.insert("verdict".to_owned(), Value::String(restored.to_owned()));
            sig.insert("degraded".to_owned(), Value::Bool(restored == "degraded"));
            sig.insert("synced_openai_degraded".to_owned(), Value::Bool(false));
        } else {
            let is_deg = verdict == "degraded";
            st_rec.status = verdict.clone();
            st_rec.consecutive_degraded = if is_deg { 1 } else { 0 };
            st_rec.detection_source = Some("manual_override".to_owned());
            st_rec.last_action = Some(if sync_openai_degraded {
                format!("MANUAL_{}_SYNC", verdict.to_ascii_uppercase())
            } else {
                format!("MANUAL_{}", verdict.to_ascii_uppercase())
            });
            sig.insert("manual_verdict".to_owned(), Value::String(verdict.clone()));
            sig.insert("manual_verdict_at".to_owned(), Value::String(ts));
            sig.insert("verdict".to_owned(), Value::String(verdict.clone()));
            sig.insert("degraded".to_owned(), Value::Bool(is_deg));
            sig.insert(
                "synced_openai_degraded".to_owned(),
                Value::Bool(sync_openai_degraded),
            );
        }
        st_rec.last_signals = Some(Value::Object(sig));

        self.world
            .save_slot_state(&st_rec)
            .await
            .map_err(PluginRunError::internal)?;
        if verdict != "clear" && sync_openai_degraded {
            self.world
                .apply_manual_degraded_sync(vm_id, verdict == "degraded")
                .await
                .map_err(PluginRunError::internal)?;
        }
        drop(_st_guard);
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
                .unwrap_or(false);
            return self.set_manual_verdict(vm_id, verdict, sync).await;
        }
        let existing = self
            .world
            .load_plugin()
            .await
            .map_err(PluginRunError::internal)?;
        let mut enabled = existing.as_ref().map_or(DEFAULT_ENABLED, |r| r.enabled);
        let mut cfg = PelicanBicycleConfig::from_stored(existing.as_ref().map(|r| &r.config));

        if let Some(v) = obj.get("enabled") {
            enabled = v.as_bool().ok_or_else(|| {
                PluginRunError::bad_request("invalid_enabled", "enabled 必须是布尔值")
            })?;
        }
        if let Some(c) = obj.get("config") {
            cfg = cfg
                .apply_patch(c)
                .map_err(|m| PluginRunError::bad_request("invalid_config", m))?;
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
        self.detail(50).await
    }

    pub async fn maybe_run_scheduled(&self) -> Option<PelicanRunResult> {
        let rec = self.world.load_plugin().await.ok().flatten()?;
        if !rec.enabled {
            return None;
        }
        let cfg = PelicanBicycleConfig::from_stored(Some(&rec.config));
        let now_ms = self.now_ms();
        let interval_ms = (cfg.interval_sec as i64).saturating_mul(1_000);
        let last_ms = rec
            .last_run_at
            .as_deref()
            .and_then(crate::js::date_parse).filter(|v| v.is_finite()).map(|v| v as i64)
            .unwrap_or(0);
        if last_ms > 0 && now_ms.saturating_sub(last_ms) < interval_ms {
            return None;
        }
        self.run_internal("scheduled", None).await.ok()
    }

    pub async fn run_now(&self, vm_id: Option<&str>) -> Result<PelicanRunResult, PluginRunError> {
        let target = vm_id.map(str::trim).filter(|s| !s.is_empty());
        let trigger = if target.is_some() { "single" } else { "manual" };
        self.run_internal(trigger, target).await
    }

    async fn run_internal(
        &self,
        trigger_kind: &str,
        target_vm_id: Option<&str>,
    ) -> Result<PelicanRunResult, PluginRunError> {
        let Ok(_guard) = self.run_lock.try_lock() else {
            return Err(PluginRunError::conflict(
                "plugin_already_running",
                "pelican-bicycle 正在执行测试，请稍后重试",
            ));
        };
        self.running.store(true, Ordering::SeqCst);
        let res = self.run_locked(trigger_kind, target_vm_id).await;
        self.running.store(false, Ordering::SeqCst);
        res
    }

    async fn run_locked(
        &self,
        trigger_kind: &str,
        target_vm_id: Option<&str>,
    ) -> Result<PelicanRunResult, PluginRunError> {
        let plugin_rec = self
            .world
            .load_plugin()
            .await
            .map_err(PluginRunError::internal)?;
        let cfg = PelicanBicycleConfig::from_stored(plugin_rec.as_ref().map(|r| &r.config));
        let all_slots = self.world.list_openai_slots().await;
        let targets: Vec<OpenAiSlotInfo> = match target_vm_id {
            Some(id) => match all_slots.into_iter().find(|s| s.id == id) {
                Some(s) => vec![s],
                None => {
                    return Err(PluginRunError::not_found(
                        "vm_not_found",
                        format!("未找到 OpenAI/Codex 槽位: {id}"),
                    ));
                }
            },
            None => all_slots
                .into_iter()
                .filter(|s| s.status == "running")
                .collect(),
        };

        let started_at = self.now_iso();
        let sem = Arc::new(tokio::sync::Semaphore::new(cfg.concurrency.max(1)));
        let mut join_set = tokio::task::JoinSet::new();

        for slot in targets {
            let permit = Arc::clone(&sem);
            let world = Arc::clone(&self.world);
            let cfg_c = cfg.clone();
            join_set.spawn(async move {
                let _p = permit.acquire_owned().await.ok();
                let session_id = format!("pelican-probe-{}-{}", slot.id, Uuid::new_v4());
                let raw = world
                    .probe_slot_pelican(
                        &slot.id,
                        &cfg_c.model,
                        &cfg_c.prompt,
                        &cfg_c.reasoning_effort,
                        &session_id,
                        cfg_c.timeout_ms,
                    )
                    .await;
                (slot, raw)
            });
        }

        let mut results = Vec::new();
        let mut normal_count = 0i32;
        let mut degraded_count = 0i32;
        let mut error_count = 0i32;
        let mut unknown_count = 0i32;

        while let Some(joined) = join_set.join_next().await {
            let Ok((slot, raw)) = joined else {
                continue;
            };
            let ts = self.now_iso();
            let ok = raw.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let duration_ms = raw.get("duration_ms").and_then(Value::as_i64).unwrap_or(0);
            let status_code = raw.get("status").and_then(Value::as_u64).unwrap_or(0);
            let text = raw.get("text").and_then(Value::as_str).unwrap_or("");
            let response_model = raw
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| cfg.model.clone());

            let _st_guard = self.state_lock.lock().await;
            let mut st_rec = self
                .world
                .get_slot_state(&slot.id)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| PluginSlotStateRecord {
                    plugin_id: PLUGIN_ID.to_owned(),
                    vm_id: slot.id.clone(),
                    status: "unknown".to_owned(),
                    ..Default::default()
                });
            st_rec.plugin_id = PLUGIN_ID.to_owned();
            st_rec.vm_id = slot.id.clone();
            st_rec.last_probe_at = Some(ts.clone());
            st_rec.last_model = Some(response_model.clone());
            st_rec.detection_source = Some("pelican_bicycle".to_owned());
            st_rec.updated_at = ts.clone();

            let row_json = if ok && (200..300).contains(&status_code) {
                let (sample, stopped_by) =
                    take_sample(text, cfg.sample_paragraphs, cfg.sample_max_chars);
                let judged =
                    judge_pelican(&sample, &cfg.keywords_dumbed, &cfg.keywords_normal);
                let html = extract_html(text);
                let has_svg = html
                    .as_deref()
                    .is_some_and(|h| contains_ci(h, "<svg") && contains_ci(h, "</svg>"));
                let svg_truncated = html
                    .as_deref()
                    .is_some_and(|h| contains_ci(h, "<svg") && !contains_ci(h, "</svg>"));
                let char_count = text.chars().count();
                let detail = format!(
                    "正常 {} / 降智 {} · {} 字 ({}ms){}",
                    judged.normal_score,
                    judged.dumbed_score,
                    char_count,
                    duration_ms,
                    if has_svg {
                        " · SVG"
                    } else if svg_truncated {
                        " · SVG 未闭合"
                    } else {
                        ""
                    }
                );
                let result_label = match judged.verdict {
                    "normal" => {
                        normal_count += 1;
                        st_rec.status = "normal".to_owned();
                        st_rec.consecutive_degraded = 0;
                        "normal"
                    }
                    "degraded" => {
                        degraded_count += 1;
                        st_rec.status = "degraded".to_owned();
                        st_rec.consecutive_degraded = st_rec.consecutive_degraded.saturating_add(1);
                        "degraded"
                    }
                    _ => {
                        unknown_count += 1;
                        st_rec.status = "unknown".to_owned();
                        "unknown"
                    }
                };
                st_rec.last_probe_result = Some(result_label.to_owned());
                st_rec.last_probe_detail = Some(detail.clone());
                st_rec.last_error = None;
                st_rec.last_error_at = None;
                st_rec.last_action = Some("-".to_owned());
                st_rec.last_signals = Some(json!({
                    "source": "pelican_bicycle",
                    "verdict": judged.verdict,
                    "degraded": judged.verdict == "degraded",
                    "dumbed_score": judged.dumbed_score,
                    "normal_score": judged.normal_score,
                    "hits": judged.hits,
                    "stopped_by": stopped_by,
                    "sample": char_prefix(&sample, MAX_STORED_SAMPLE_CHARS),
                    "html": html,
                    "has_svg": has_svg,
                    "svg_truncated": svg_truncated,
                    "char_count": char_count,
                    "duration_ms": duration_ms,
                    "model": response_model,
                    "reasoning_effort": cfg.reasoning_effort,
                    "detail": detail,
                }));
                json!({
                    "vm_id": slot.id,
                    "vm_name": slot.name,
                    "email": slot.email,
                    "result": result_label,
                    "status": st_rec.status,
                    "detail": detail,
                    "consecutive_degraded": st_rec.consecutive_degraded,
                    "threshold": 1,
                    "action": "-",
                    "last_error": Value::Null,
                })
            } else {
                error_count += 1;
                let err_msg = raw
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .or_else(|| raw.pointer("/error/code").and_then(Value::as_str))
                    .unwrap_or("pelican probe failed");
                let err_text = format!("HTTP_{status_code}: {}", char_prefix(err_msg, 120));
                st_rec.status = "unknown".to_owned();
                st_rec.last_probe_result = Some("error".to_owned());
                st_rec.last_probe_detail = Some(err_text.clone());
                st_rec.last_error = Some(err_text.clone());
                st_rec.last_error_at = Some(ts);
                st_rec.last_action = Some("-".to_owned());
                st_rec.last_signals = Some(json!({
                    "source": "pelican_bicycle",
                    "verdict": "error",
                    "degraded": false,
                    "has_svg": false,
                    "svg_truncated": false,
                    "html": Value::Null,
                    "error": err_text,
                    "duration_ms": duration_ms,
                    "status_code": status_code,
                    "model": response_model,
                    "detail": err_text,
                }));
                json!({
                    "vm_id": slot.id,
                    "vm_name": slot.name,
                    "email": slot.email,
                    "result": "error",
                    "status": st_rec.status,
                    "detail": err_text,
                    "consecutive_degraded": st_rec.consecutive_degraded,
                    "threshold": 1,
                    "action": "-",
                    "last_error": err_text,
                })
            };

            let _ = self.world.save_slot_state(&st_rec).await;
            results.push(row_json);
        }

        results.sort_by(|a, b| {
            a["vm_id"]
                .as_str()
                .unwrap_or("")
                .cmp(b["vm_id"].as_str().unwrap_or(""))
        });

        let finished_at = self.now_iso();
        let total = results.len() as i32;
        let summary = json!({
            "method": "pelican_bicycle",
            "model": cfg.model,
            "reasoning_effort": cfg.reasoning_effort,
            "total": total,
            "normal": normal_count,
            "degraded": degraded_count,
            "unknown": unknown_count,
            "error": error_count,
        });
        let run_rec = PluginRunRecord {
            id: format!("prun_{}", Uuid::new_v4().simple()),
            plugin_id: PLUGIN_ID.to_owned(),
            trigger_kind: trigger_kind.to_owned(),
            vm_id: target_vm_id.map(str::to_owned),
            started_at,
            finished_at: finished_at.clone(),
            total,
            normal_count,
            degraded_count,
            error_count,
            switched_count: 0,
            summary: summary.clone(),
        };
        let saved_run = self
            .world
            .insert_run(&run_rec)
            .await
            .map_err(PluginRunError::internal)?;
        if trigger_kind == "scheduled" {
            let _ = self
                .world
                .update_last_run(
                    DEFAULT_ENABLED,
                    &PelicanBicycleConfig::default().to_json(),
                    &finished_at,
                    &summary,
                )
                .await;
        } else if let Some(mut cur) = self.world.load_plugin().await.ok().flatten() {
            cur.last_run_summary = Some(summary);
            cur.updated_at = finished_at;
            let _ = self.world.save_plugin(&cur).await;
        }
        self.world.on_state_changed();
        Ok(PelicanRunResult {
            run: saved_run,
            results,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn take_sample_respects_paragraphs_and_utf8_char_limits() {
        let text = "第一段\n第二段\n第三段\n第四段\n```html\n<svg></svg>\n```";
        let (s, by) = take_sample(text, 3, 2000);
        assert_eq!(by, "paragraphs");
        assert_eq!(s, "第一段\n第二段\n第三段\n");

        let (s2, by2) = take_sample("你好世界abcdef", 3, 4);
        assert_eq!(by2, "chars");
        assert_eq!(s2, "你好世界");
    }

    #[test]
    fn judge_pelican_classifies_normal_degraded_and_tie() {
        let dumbed = words(DEFAULT_KEYWORDS_DUMBED);
        let normal = words(DEFAULT_KEYWORDS_NORMAL);

        let r_deg = judge_pelican("我来创建一个内嵌SVG的循环骑行动画。", &dumbed, &normal);
        assert_eq!(r_deg.verdict, "degraded");
        assert_eq!(r_deg.dumbed_score, 2);
        assert_eq!(r_deg.normal_score, 0);

        let r_ok = judge_pelican("鹈鹕会踩踏板，同时沿途风景和背景移动。", &dumbed, &normal);
        assert_eq!(r_ok.verdict, "normal");
        assert_eq!(r_ok.normal_score, 3);
        assert_eq!(r_ok.dumbed_score, 0);

        let r_tie = judge_pelican("内嵌SVG 踩踏", &dumbed, &normal);
        assert_eq!(r_tie.verdict, "unknown");
        assert_eq!(r_tie.normal_score, 1);
        assert_eq!(r_tie.dumbed_score, 1);
    }

    #[test]
    fn extract_html_handles_fenced_raw_and_svg() {
        let fenced = "好的\n```html\n<!DOCTYPE html><html><body><svg id=\"a\"></svg></body></html>\n```\n说明";
        let h1 = extract_html(fenced).unwrap();
        assert!(h1.starts_with("<!DOCTYPE html>"));
        assert!(h1.contains("<svg"));

        let svg = "如下：<svg viewBox=\"0 0 100 100\"><circle cx=\"50\" cy=\"50\" r=\"20\"/></svg> 完成";
        let h2 = extract_html(svg).unwrap();
        assert!(h2.starts_with("<svg"));
        assert!(h2.ends_with("</svg>"));

        assert!(extract_html("纯文本，没有任何图形代码。").is_none());
    }

    #[derive(Default)]
    struct FakeState {
        sync_calls: Vec<(String, bool)>,
        plugin: Option<PluginRecord>,
        slots: Vec<OpenAiSlotInfo>,
        states: HashMap<String, PluginSlotStateRecord>,
        runs: Vec<PluginRunRecord>,
        replies: HashMap<String, Value>,
        sessions: Vec<String>,
    }

    struct FakeWorld(Arc<Mutex<FakeState>>);

    impl PelicanBicycleWorld for FakeWorld {
        fn list_openai_slots(&self) -> BoxFut<'_, Vec<OpenAiSlotInfo>> {
            let v = self.0.lock().slots.clone();
            Box::pin(async move { v })
        }
        fn probe_slot_pelican<'a>(
            &'a self,
            vm_id: &'a str,
            _model: &'a str,
            _prompt: &'a str,
            _reasoning_effort: &'a str,
            session_id: &'a str,
            _timeout_ms: u64,
        ) -> BoxFut<'a, Value> {
            let mut st = self.0.lock();
            st.sessions.push(session_id.to_owned());
            let r = st
                .replies
                .get(vm_id)
                .cloned()
                .unwrap_or_else(|| json!({"ok": false, "status": 500}));
            Box::pin(async move { r })
        }
        fn load_plugin(&self) -> BoxFut<'_, Result<Option<PluginRecord>, String>> {
            let v = self.0.lock().plugin.clone();
            Box::pin(async move { Ok(v) })
        }
        fn save_plugin<'a>(&'a self, rec: &'a PluginRecord) -> BoxFut<'a, Result<(), String>> {
            self.0.lock().plugin = Some(rec.clone());
            Box::pin(async { Ok(()) })
        }
        fn update_last_run<'a>(
            &'a self,
            default_enabled: bool,
            default_config: &'a Value,
            last_run_at: &'a str,
            summary: &'a Value,
        ) -> BoxFut<'a, Result<(), String>> {
            let mut st = self.0.lock();
            let rec = st.plugin.get_or_insert_with(|| PluginRecord {
                id: PLUGIN_ID.to_owned(),
                enabled: default_enabled,
                config: default_config.clone(),
                ..Default::default()
            });
            rec.last_run_at = Some(last_run_at.to_owned());
            rec.last_run_summary = Some(summary.clone());
            Box::pin(async { Ok(()) })
        }
        fn load_slot_states(
            &self,
        ) -> BoxFut<'_, Result<HashMap<String, PluginSlotStateRecord>, String>> {
            let v = self.0.lock().states.clone();
            Box::pin(async move { Ok(v) })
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
            self.0.lock().runs.push(rec.clone());
            Box::pin(async move { Ok(rec.clone()) })
        }
        fn apply_manual_degraded_sync<'a>(
            &'a self,
            vm_id: &'a str,
            degraded: bool,
        ) -> BoxFut<'a, Result<(), String>> {
            self.0.lock().sync_calls.push((vm_id.to_owned(), degraded));
            Box::pin(async { Ok(()) })
        }

        fn list_runs(&self, limit: i64) -> BoxFut<'_, Result<Vec<PluginRunRecord>, String>> {
            let v = self
                .0
                .lock()
                .runs
                .iter()
                .take(limit.max(0) as usize)
                .cloned()
                .collect();
            Box::pin(async move { Ok(v) })
        }
    }

    #[tokio::test]
    async fn single_slot_and_scheduled_runs_work() {
        let state = Arc::new(Mutex::new(FakeState {
            slots: vec![OpenAiSlotInfo {
                id: "vm-p1".into(),
                name: "Slot 1".into(),
                status: "running".into(),
                schedulable: true,
                ..Default::default()
            }],
            replies: HashMap::from([(
                "vm-p1".into(),
                json!({
                    "ok": true,
                    "status": 200,
                    "duration_ms": 1234,
                    "model": "gpt-6.3-astra",
                    "text": "这幅动画包含踩踏动作和沿途风景。\n```html\n<!DOCTYPE html><html><body><svg></svg></body></html>\n```"
                }),
            )]),
            ..Default::default()
        }));
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let c = Arc::clone(&clock);
        let mon = PelicanBicycleMonitor::new(
            Arc::new(FakeWorld(Arc::clone(&state))),
            Arc::new(move || c.load(Ordering::SeqCst)),
        );

        assert!(mon.maybe_run_scheduled().await.is_none());

        let r = mon.run_now(Some("vm-p1")).await.unwrap();
        assert_eq!(r.run.normal_count, 1);
        assert_eq!(r.run.degraded_count, 0);
        let st = state.lock();
        let rec = &st.states["vm-p1"];
        assert_eq!(rec.status, "normal");
        assert_eq!(rec.last_signals.as_ref().unwrap()["has_svg"], true);
        assert!(st.sessions[0].starts_with("pelican-probe-vm-p1-"));
    }

    #[test]
    fn extract_html_preserves_large_svg_over_50kb() {
        let padding = "<circle cx=\"10\" cy=\"10\" r=\"2\"/>\n".repeat(2200);
        let doc = format!(
            "说明：踩踏动作与沿途风景。\n```html\n<!DOCTYPE html><html><body><svg viewBox=\"0 0 800 600\">{padding}</svg></body></html>\n```"
        );
        assert!(doc.len() > 50_000);
        let extracted = extract_html(&doc).expect("should extract large html");
        assert!(extracted.contains("</svg>"));
        assert!(extracted.len() > 50_000);
    }

    #[tokio::test]
    async fn error_probe_clears_stale_verdict_and_svg_flags() {
        let state = Arc::new(Mutex::new(FakeState {
            slots: vec![OpenAiSlotInfo {
                id: "vm-p2".into(),
                name: "Slot 2".into(),
                status: "running".into(),
                schedulable: true,
                ..Default::default()
            }],
            replies: HashMap::from([(
                "vm-p2".into(),
                json!({
                    "ok": true,
                    "status": 200,
                    "duration_ms": 500,
                    "model": "gpt-6.3-astra",
                    "text": "内嵌SVG的循环运动。\n```html\n<svg></svg>\n```"
                }),
            )]),
            ..Default::default()
        }));
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let c = Arc::clone(&clock);
        let mon = PelicanBicycleMonitor::new(
            Arc::new(FakeWorld(Arc::clone(&state))),
            Arc::new(move || c.load(Ordering::SeqCst)),
        );
        let _ = mon.run_now(Some("vm-p2")).await.unwrap();
        assert_eq!(state.lock().states["vm-p2"].status, "degraded");
        assert_eq!(state.lock().states["vm-p2"].last_signals.as_ref().unwrap()["has_svg"], true);

        state.lock().replies.insert(
            "vm-p2".into(),
            json!({
                "ok": false,
                "status": 502,
                "duration_ms": 156000,
                "model": "gpt-6.3-astra",
                "error": { "code": "native_event_queue_overflow", "message": "overflow" }
            }),
        );
        let r2 = mon.run_now(Some("vm-p2")).await.unwrap();
        assert_eq!(r2.run.error_count, 1);
        let st = state.lock();
        let rec = &st.states["vm-p2"];
        assert_eq!(rec.status, "unknown");
        assert_eq!(rec.last_probe_result.as_deref(), Some("error"));
        let sig = rec.last_signals.as_ref().unwrap();
        assert_eq!(sig["has_svg"], false);
        assert_eq!(sig["verdict"], "error");
        assert!(sig["html"].is_null());
    }

    #[tokio::test]
    async fn manual_verdict_preserves_html_and_syncs_openai_degraded() {
        let state = Arc::new(Mutex::new(FakeState {
            slots: vec![OpenAiSlotInfo {
                id: "vm-m1".into(),
                name: "Slot M1".into(),
                status: "running".into(),
                schedulable: true,
                ..Default::default()
            }],
            replies: HashMap::from([(
                "vm-m1".into(),
                json!({
                    "ok": true,
                    "status": 200,
                    "duration_ms": 900,
                    "model": "gpt-6.3-astra",
                    "text": "这是一段无关键词说明。\n```html\n<svg><circle/></svg>\n```"
                }),
            )]),
            ..Default::default()
        }));
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000_000));
        let c = Arc::clone(&clock);
        let mon = PelicanBicycleMonitor::new(
            Arc::new(FakeWorld(Arc::clone(&state))),
            Arc::new(move || c.load(Ordering::SeqCst)),
        );
        let _ = mon.run_now(Some("vm-m1")).await.unwrap();
        assert_eq!(state.lock().states["vm-m1"].status, "unknown");

        let _ = mon
            .update(&json!({
                "manual_verdict": {
                    "vm_id": "vm-m1",
                    "verdict": "degraded",
                    "sync_openai_degraded": true
                }
            }))
            .await
            .unwrap();
        {
            let st = state.lock();
            let rec = &st.states["vm-m1"];
            assert_eq!(rec.status, "degraded");
            let sig = rec.last_signals.as_ref().unwrap();
            assert_eq!(sig["manual_verdict"], "degraded");
            assert_eq!(sig["auto_verdict"], "unknown");
            assert_eq!(sig["has_svg"], true);
            assert!(sig["html"].as_str().unwrap().contains("</svg>"));
            assert_eq!(st.sync_calls, vec![("vm-m1".into(), true)]);
        }

        let _ = mon
            .update(&json!({
                "manual_verdict": {
                    "vm_id": "vm-m1",
                    "verdict": "clear",
                    "sync_openai_degraded": false
                }
            }))
            .await
            .unwrap();
        let st = state.lock();
        let rec = &st.states["vm-m1"];
        assert_eq!(rec.status, "unknown");
        assert!(rec.last_signals.as_ref().unwrap()["manual_verdict"].is_null());
    }
}
