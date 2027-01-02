use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use gateway_ir::FlatItem;
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use vm2_jscompat::string::{self, JsString};

use crate::budget::{Budget, BudgetPolicy, Piece, plan_pieces, prompt_budget};
use crate::cancel::{Cancel, now_ms};
use crate::config::{
    ChineseStyle, MAX_ATTEMPT_MS, Mode, OnFailure, StoredConfig, TranslationConfig, apply_patch,
};
use crate::error::TranslationError;
use crate::memory::{self, Memory, SentStore, Slot};
use crate::prompt::{
    Current, Numbers, Options, Prepared, Restored, Skip, Validator, last_run, prepare,
    prepare_except,
};
use crate::provider::{self, Call, Transport};
use crate::script::{self, Script};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Secret {
    Environment(String),
    Database(String),
    Locked,
}

#[derive(Debug)]
pub struct Meta {
    pub mode: Mode,
    pub provider: &'static str,
    pub model: Option<String>,
    pub validator: Validator,
    pub status: &'static str,
    pub code: Option<&'static str>,
    pub reason: Option<&'static str>,
    pub parts: AtomicU32,
    pub tier: Option<&'static str>,
    pub budget_ms: Option<u64>,
    pub duration_ms: AtomicU64,
    pub numbers: Option<Numbers>,
    pub attempts: AtomicU32,
    pub retry_count: AtomicU32,
    pub input_tokens: AtomicU64,
    pub output_tokens: AtomicU64,
}

impl Meta {
    pub(crate) fn new(config: &TranslationConfig, mode: Mode, validator: Validator) -> Self {
        let local = mode.is_local();
        Self {
            mode,
            provider: if local { "opencc" } else { "deepseek" },
            model: (!local).then(|| config.model.clone()),
            validator,
            status: "pending",
            code: None,
            reason: None,
            parts: AtomicU32::new(0),
            tier: None,
            budget_ms: None,
            duration_ms: AtomicU64::new(0),
            numbers: None,
            attempts: AtomicU32::new(0),
            retry_count: AtomicU32::new(0),
            input_tokens: AtomicU64::new(0),
            output_tokens: AtomicU64::new(0),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "mode": self.mode.as_str(),
            "provider": self.provider,
            "model": self.model,
            "validator": self.validator.as_str(),
            "status": self.status,
            "code": self.code,
            "reason": self.reason,
            "parts": self.parts.load(Ordering::Relaxed),
            "tier": self.tier,
            "budget_ms": self.budget_ms,
            "duration_ms": self.duration_ms.load(Ordering::Relaxed),
            "attempts": self.attempts.load(Ordering::Relaxed),
            "retry_count": self.retry_count.load(Ordering::Relaxed),
            "input_tokens": self.input_tokens.load(Ordering::Relaxed),
            "output_tokens": self.output_tokens.load(Ordering::Relaxed),
        });
        if let Some(numbers) = &self.numbers {
            out["numbers"] = json!({
                "count": numbers.count,
                "legacy": numbers.legacy,
                "candidate": numbers.candidate,
                "reason": numbers.reason,
                "block": numbers.block,
                "span": numbers.span,
                "index": numbers.index,
                "legacy_block": numbers.legacy_block,
            });
        }
        out
    }
}

#[derive(Clone, Default)]
pub struct Settings {
    pub config: TranslationConfig,
    pub secret: Option<Secret>,
    /// Set after a failed reload: honors last-known `on_failure` while blocking provider calls until next `configure`.
    pub stale: bool,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("config", &self.config)
            .field("secret", &self.secret.is_some())
            .finish()
    }
}

impl Settings {
    fn get_key(&self) -> Result<Option<String>, TranslationError> {
        match &self.secret {
            Some(Secret::Environment(key)) | Some(Secret::Database(key)) => Ok(Some(key.clone())),
            Some(Secret::Locked) => Err(TranslationError::new("translation_key_locked")),
            None => Ok(None),
        }
    }

    fn key_source(&self) -> &'static str {
        match &self.secret {
            Some(Secret::Environment(_)) => "environment",
            Some(Secret::Database(_)) | Some(Secret::Locked) => "database",
            None => "none",
        }
    }
}

#[derive(Debug, Default)]
struct Stats {
    translated: AtomicU64,
    projected: AtomicU64,
    no_input: AtomicU64,
    tool_result: AtomicU64,
    english: AtomicU64,
    unchanged: AtomicU64,
    recalled: AtomicU64,
    failed: AtomicU64,
    degraded: AtomicU64,
    retries: AtomicU64,
    input_tokens: AtomicU64,
    output_tokens: AtomicU64,
    cost: AtomicU64,
    errors: Mutex<BTreeMap<&'static str, u64>>,
    latencies: Mutex<VecDeque<u64>>,
}

impl Stats {
    fn count_skip(&self, skip: Skip) {
        match skip {
            Skip::NoInput => self.no_input.fetch_add(1, Ordering::Relaxed),
            Skip::ToolResult => self.tool_result.fetch_add(1, Ordering::Relaxed),
            Skip::English => self.english.fetch_add(1, Ordering::Relaxed),
            Skip::Unchanged => self.unchanged.fetch_add(1, Ordering::Relaxed),
        };
    }

    fn add_f64(&self, cell: &AtomicU64, addend: f64) {
        cell.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |bits| {
            Some((f64::from_bits(bits) + addend).to_bits())
        })
        .ok();
    }

    fn latency_percentiles(&self) -> (u64, u64) {
        let mut sorted: Vec<u64> = self.latencies.lock().iter().copied().collect();
        sorted.sort_unstable();
        let count = sorted.len();
        let sum: f64 = sorted.iter().map(|&ms| ms as f64).sum();
        let average = (sum / count.max(1) as f64).round() as u64;
        let p95 = count.saturating_mul(95).div_ceil(100).saturating_sub(1);
        (average, sorted.get(p95).copied().unwrap_or(0))
    }

    fn to_json(&self) -> Value {
        let (average_ms, p95_ms) = self.latency_percentiles();
        let errors: serde_json::Map<String, Value> = self
            .errors
            .lock()
            .iter()
            .map(|(code, count)| ((*code).to_owned(), json!(count)))
            .collect();
        json!({
            "translated": self.translated.load(Ordering::Relaxed),
            "projected": self.projected.load(Ordering::Relaxed),
            "no_input": self.no_input.load(Ordering::Relaxed),
            "tool_result": self.tool_result.load(Ordering::Relaxed),
            "english": self.english.load(Ordering::Relaxed),
            "unchanged": self.unchanged.load(Ordering::Relaxed),
            "recalled": self.recalled.load(Ordering::Relaxed),
            "failed": self.failed.load(Ordering::Relaxed),
            "degraded": self.degraded.load(Ordering::Relaxed),
            "retries": self.retries.load(Ordering::Relaxed),
            "input_tokens": self.input_tokens.load(Ordering::Relaxed),
            "output_tokens": self.output_tokens.load(Ordering::Relaxed),
            "cost": f64::from_bits(self.cost.load(Ordering::Relaxed)),
            "errors": errors,
            "average_ms": average_ms,
            "p95_ms": p95_ms,
        })
    }
}

#[derive(Default)]
pub struct Request<'a> {
    pub cancel: Option<&'a Cancel>,
    pub deadline_ms: Option<f64>,
    pub received_at_ms: Option<f64>,
    pub answers: bool,
    pub api_key_id: Option<&'a str>,
    pub account_id: Option<&'a str>,
    pub outbound_filter: Option<OutboundFilter<'a>>,
    pub reply_filter: Option<OwnedFilter>,
}

pub type OutboundFilter<'a> = &'a (dyn Fn(&str) -> bool + Send + Sync);

pub type OwnedFilter = std::sync::Arc<dyn for<'x> Fn(&'x str) -> bool + Send + Sync>;

#[derive(Debug)]
pub struct Outcome {
    pub meta: Option<Meta>,
    pub changed: bool,
    pub reply: Option<Arc<ReplyHandle>>,
}

/// Snapshots settings and key at request time so mid-flight changes cannot alter reply translation.
pub struct ReplyHandle {
    transport: Arc<dyn Transport>,
    validator: Validator,
    settings: Arc<Settings>,
    mode: Mode,
    english_fallback: bool,
    echo: String,
    remaining: AtomicUsize,
    spent_ms: AtomicU64,
    redaction: Option<OwnedFilter>,
    stats: Arc<ReplyStats>,
}

#[derive(Debug, Default)]
pub struct ReplyStats {
    replies: AtomicU64,
    fallbacks: AtomicU64,
    input_tokens: AtomicU64,
    output_tokens: AtomicU64,
    cost: AtomicU64,
}

impl std::fmt::Debug for ReplyHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplyHandle")
            .field("mode", &self.mode)
            .field("echo_len", &self.echo.len())
            .field("remaining", &self.remaining.load(Ordering::Relaxed))
            .finish()
    }
}

impl ReplyHandle {
    pub fn final_only(&self) -> bool {
        self.settings.config.final_only
    }

    pub fn echo(&self) -> &str {
        &self.echo
    }

    pub async fn translate_block(&self, text: &str, cancel: &Cancel) -> String {
        const MAX_BLOCK: usize = 512 * 1024;
        if text.is_empty() || text.len() >= MAX_BLOCK || cancel.is_cancelled() {
            return String::new();
        }
        let Some(translated) = self.translate(text, cancel).await else {
            return String::new();
        };
        // Trim only to check emptiness; preserve untrimmed translation bytes in the segment.
        if translated.trim().is_empty() || translated == text {
            return String::new();
        }
        translated
    }

    pub fn segment(&self, shown: &str, translated: &str) -> String {
        string::lossy(&crate::annotation::segment(
            crate::annotation::SegmentKind::Zh,
            &string::w(translated),
            &string::w(&crate::annotation::digest(&string::w(shown))),
        ))
    }

    pub async fn translate(&self, text: &str, cancel: &Cancel) -> Option<String> {
        if text.is_empty() || cancel.is_cancelled() {
            return None;
        }
        if let Some(blocks) = &self.redaction
            && blocks(text)
        {
            self.stats.fallbacks.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        self.remaining
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .ok()?;
        let left_ms = MAX_ATTEMPT_MS.saturating_sub(self.spent_ms.load(Ordering::Relaxed));
        let start = now_ms();
        let result = if left_ms == 0 {
            Err(TranslationError::new("translation_timeout"))
        } else {
            tokio::time::timeout(
                Duration::from_millis(left_ms),
                translate_reply_one(self, text, cancel),
            )
            .await
            .unwrap_or_else(|_| Err(TranslationError::new("translation_timeout")))
        };
        self.spent_ms
            .fetch_add((now_ms() - start).max(0.0).ceil() as u64, Ordering::Relaxed);
        match result {
            Ok(translated) => {
                if translated == text {
                    self.remaining.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                self.stats.replies.fetch_add(1, Ordering::Relaxed);
                Some(translated)
            }
            Err(error) => {
                if !cancel.is_cancelled() {
                    tracing::debug!(
                        code = error.code,
                        reason = error.reason,
                        "[plugin:claude-translation] reply block passthrough"
                    );
                }
                self.stats.fallbacks.fetch_add(1, Ordering::Relaxed);
                // First failure stops all further reply-block translation for this request.
                self.remaining.store(0, Ordering::Relaxed);
                None
            }
        }
    }
}

async fn translate_reply_one(
    handle: &ReplyHandle,
    text: &str,
    cancel: &Cancel,
) -> Result<String, TranslationError> {
    let settings = &handle.settings;
    let config = &settings.config;
    if cancel.is_cancelled() {
        return Err(TranslationError::new("translation_cancelled"));
    }
    let one = vec![FlatItem::user_text(0, text)];
    let mut mode = handle.mode;
    if mode.is_local() && handle.english_fallback {
        let fallback = crate::prompt::prepare(
            &one,
            &crate::prompt::Options {
                mode: Mode::EnZh,
                answers: false,
                split: false,
                redaction: handle.redaction.as_deref(),
            },
        );
        if let Ok(Current::Prompt(_)) = &fallback {
            mode = Mode::EnZh;
        }
    }
    let prepared = match crate::prompt::prepare(
        &one,
        &crate::prompt::Options {
            mode,
            answers: false,
            split: false,
            redaction: handle.redaction.as_deref(),
        },
    )? {
        Current::Skip(_) => return Ok(text.to_owned()),
        Current::Prompt(prepared) => prepared,
    };
    let meta = Meta::new(config, mode, Validator::Legacy);
    let start = now_ms();
    let output = if mode.is_local() {
        string::w(&script::convert_script(
            &string::lossy(&prepared.text),
            if mode == Mode::S2t {
                Script::Hant
            } else {
                Script::Hans
            },
        ))
    } else {
        let key = settings.get_key()?.unwrap_or_default();
        let translated = provider::request(
            &*handle.transport,
            provider::Call {
                mode,
                // A `s2t` reply handle means the configured mode is `t2s`: the conversion below
                // produces Taiwan Traditional Chinese and supplies its vocabulary itself, so a
                // mainland/Singapore style would only fight the converter.
                style: if handle.mode == Mode::S2t {
                    ChineseStyle::Default
                } else {
                    config.zh_style
                },
                text: &prepared.text,
                key: &key,
                reply: true,
            },
            config,
            &meta,
            None,
            cancel,
        )
        .await?;
        if handle.mode.is_local() && handle.english_fallback {
            string::w(&script::convert_script(
                &string::lossy(&translated),
                if handle.mode == Mode::S2t {
                    Script::Hant
                } else {
                    Script::Hans
                },
            ))
        } else {
            translated
        }
    };
    let (restored, _numbers) = prepared.restore(&output, handle.validator)?;
    let translated = string::lossy(&restored.texts[0].1);
    let duration = (now_ms() - start).max(0.0) as u64;
    let _ = duration;
    handle
        .stats
        .input_tokens
        .fetch_add(meta.input_tokens.load(Ordering::Relaxed), Ordering::Relaxed);
    handle.stats.output_tokens.fetch_add(
        meta.output_tokens.load(Ordering::Relaxed),
        Ordering::Relaxed,
    );
    let cost = (meta.input_tokens.load(Ordering::Relaxed) as f64 * config.input_price
        + meta.output_tokens.load(Ordering::Relaxed) as f64 * config.output_price)
        / 1e6;
    let _ = handle
        .stats
        .cost
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |bits| {
            Some((f64::from_bits(bits) + cost).to_bits())
        });
    Ok(translated)
}

#[derive(Debug)]
pub struct Failure {
    pub error: TranslationError,
    pub meta: Box<Meta>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub text: String,
    pub skipped: bool,
}

struct Convert {
    key: Option<String>,
    budget: Option<Mutex<Budget>>,
    split: bool,
    script: Script,
    reply: bool,
}

fn cancelled() -> TranslationError {
    TranslationError::new("translation_cancelled")
}

const CARRY_OVER_MS: f64 = 30_000.0;
const CARRY_OVER_PARALLEL: usize = 8;

pub struct Engine {
    transport: Arc<dyn Transport>,
    settings: RwLock<Arc<Settings>>,
    validator: Validator,
    stats: Stats,
    memory: Memory,
    reply_stats: Arc<ReplyStats>,
}

impl Engine {
    pub fn new(transport: Arc<dyn Transport>, validator: Validator) -> Self {
        Self {
            transport,
            settings: RwLock::new(Arc::new(Settings::default())),
            validator,
            stats: Stats::default(),
            memory: Memory::default(),
            reply_stats: Arc::new(ReplyStats::default()),
        }
    }

    pub fn attach_store(&self, store: Arc<dyn SentStore>) {
        self.memory.attach(store);
    }

    pub fn configure(&self, config: TranslationConfig, secret: Option<Secret>) {
        *self.settings.write() = Arc::new(Settings {
            config,
            secret,
            stale: false,
        });
    }

    pub fn mark_stale(&self) {
        let mut settings = self.settings.write();
        if !settings.stale {
            *settings = Arc::new(Settings {
                stale: true,
                ..(**settings).clone()
            });
        }
    }

    pub fn enabled(&self) -> bool {
        self.settings.read().config.enabled
    }

    pub fn settings(&self) -> Arc<Settings> {
        self.settings.read().clone()
    }

    pub fn public_config(&self) -> Value {
        let settings = self.settings();
        let mut out = serde_json::to_value(&settings.config).unwrap_or_else(|_| json!({}));
        if let Some(obj) = out.as_object_mut() {
            obj.insert("has_key".into(), json!(settings.secret.is_some()));
            obj.insert("key_source".into(), json!(settings.key_source()));
            obj.insert(
                "key_locked".into(),
                json!(matches!(settings.secret, Some(Secret::Locked))),
            );
        }
        out
    }

    pub fn stats(&self) -> Value {
        let mut out = self.stats.to_json();
        if let Some(obj) = out.as_object_mut() {
            let replies = self.reply_stats.replies.load(Ordering::Relaxed);
            let fallbacks = self.reply_stats.fallbacks.load(Ordering::Relaxed);
            obj.insert("replies".into(), json!(replies));
            obj.insert("reply_fallbacks".into(), json!(fallbacks));
            obj.insert(
                "reply_input_tokens".into(),
                json!(self.reply_stats.input_tokens.load(Ordering::Relaxed)),
            );
            obj.insert(
                "reply_output_tokens".into(),
                json!(self.reply_stats.output_tokens.load(Ordering::Relaxed)),
            );
            obj.insert(
                "reply_cost".into(),
                json!(f64::from_bits(
                    self.reply_stats.cost.load(Ordering::Relaxed)
                )),
            );
        }
        out
    }

    /// Address the current turn under the direction alone once the request goes out.
    /// History replays these bytes whatever wording settings are in force later; a block that
    /// actually went out as typed (skipped, degraded, or an unchanged rewrite) is recorded as
    /// the empty passthrough sentinel instead, so a stale translation is superseded without
    /// copying a raw prompt — which may hold a redacted credential — into memory.
    async fn record_sent_plain(
        &self,
        items: &[FlatItem],
        slots: &[Slot],
        turn: usize,
        original: &[Option<String>],
    ) {
        let entries: Vec<(String, String)> = slots
            .iter()
            .filter(|slot| slot.item >= turn)
            .filter_map(|slot| {
                let sent = memory::body(&items[slot.item])?;
                let value = if original.get(slot.item).and_then(Option::as_deref) == Some(sent) {
                    String::new()
                } else {
                    sent.to_owned()
                };
                Some((slot.plain.clone(), value))
            })
            .collect();
        self.memory.remember(entries).await;
    }

    /// `translate(body, { … })`: rewrite the current user turn of `items`.
    pub async fn translate(
        &self,
        items: &mut [FlatItem],
        req: Request<'_>,
    ) -> Result<Outcome, Failure> {
        let settings = self.settings();
        let mut config = settings.config.clone();
        let mode = config.mode_for(req.api_key_id, req.account_id);
        let (true, Some(mode)) = (config.enabled, mode) else {
            return Ok(Outcome {
                meta: None,
                changed: false,
                reply: None,
            });
        };
        config.mode = mode;
        // Capture user input before projection/recall so tool turns and retries keep original language.
        let echo_before = (config.translate_replies && mode == Mode::ZhEn).then(|| items.to_vec());
        // Strip display segments first so history cache keys match raw assistant replies.
        let mut projected = false;
        if let Some((next, segments, _)) = crate::annotation::project(items)
            && next.len() == items.len()
        {
            for (item, rewritten) in items.iter_mut().zip(next) {
                if item.role == gateway_ir::FlatRole::Assistant || mode == Mode::ZhEn {
                    projected |= item.block != rewritten.block;
                    item.block = rewritten.block;
                }
            }
            // A transcript that merely mentions `〔vm2api:` has nothing verified to strip.
            if projected {
                self.stats.projected.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(segments, "[plugin:claude-translation] projected transcript");
            }
        }
        // `zh-zh` only rewrites into the selected regional Chinese; without a style there is no
        // target, so the request goes out as typed. Looking at the resolved mode covers account
        // and key rules too. This is "not enabled for this request": no key, no history work,
        // no translation statistics — only the projection above still has to strip any bilingual
        // reply segments left by an earlier mode.
        if mode == Mode::ZhZh && config.zh_style == ChineseStyle::Default {
            return Ok(Outcome {
                meta: None,
                changed: projected,
                reply: None,
            });
        }
        // History first: the turns this gateway translated go out again as they were sent. The
        // current turn may be among them (a client retry, or a side request of the same turn);
        // its record is also keyed by the wording settings, so a style or prompt change makes
        // an identical turn translate again instead of reusing the old wording.
        let turn = last_run(items).map_or(0, |run| run.start);
        let scope = format!("{}\0{}", config.zh_style.as_str(), config.custom_prompt);
        let slots = memory::slots(items, mode, turn, &scope);
        let original: Vec<Option<String>> = items
            .iter()
            .map(|item| memory::body(item).map(str::to_owned))
            .collect();
        let memory::Recall { done, restored } = self.memory.recall(items, &slots).await;
        let mut recalled = projected || !restored.is_empty();
        self.stats
            .recalled
            .fetch_add(restored.len() as u64, Ordering::Relaxed);
        // Stale settings (a promotion whose re-read failed): the provider is off-limits, but
        // the last-known failure policy still governs the request — `forward` lets the
        // original text through to Claude, `reject` answers 503 (review 4.1). A turn that
        // needs no translation in the first place passes untouched either way (review 5.3).
        if settings.stale {
            if config.on_failure == OnFailure::Forward
                || matches!(
                    prepare_except(
                        items,
                        &Options {
                            mode: config.mode,
                            answers: req.answers,
                            split: false,
                            redaction: None,
                        },
                        &done,
                    ),
                    Ok(Current::Skip(_))
                )
            {
                self.record_sent_plain(items, &slots, turn, &original).await;
                return Ok(Outcome {
                    meta: None,
                    changed: recalled,
                    reply: None,
                });
            }
            return Err(Failure {
                error: TranslationError::new("translation_stale"),
                meta: Box::new(Meta::new(
                    &config,
                    config.mode,
                    self.validator_for(config.mode),
                )),
            });
        }
        let cancel = req.cancel.cloned().unwrap_or_default();
        let began = now_ms();
        let adaptive = config.mode == Mode::ZhEn && config.adaptive_prompt;
        let split = adaptive && config.split_prompt;
        let mut meta = Meta::new(&config, config.mode, self.validator_for(config.mode));
        let moved = self.memory.sent_elsewhere(&slots, mode, &done, turn).await;
        if !moved.is_empty() {
            match self
                .carry_over(items, &moved, &settings, &config, &req, &cancel)
                .await
            {
                Ok(()) => recalled = true,
                Err(error) => {
                    meta.code = Some(error.code);
                    meta.reason = Some(error.reason);
                    meta.status = "failed";
                    *self.stats.errors.lock().entry(error.code).or_default() += 1;
                    self.stats.failed.fetch_add(1, Ordering::Relaxed);
                    return Err(Failure {
                        error,
                        meta: Box::new(meta),
                    });
                }
            }
        }
        // Must run before rewriting `items`: keys are addressed by the text as typed.
        self.memory.mark(items, &slots, mode, turn).await;
        let run = async {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            let prepared = match prepare_except(
                items,
                &Options {
                    mode: config.mode,
                    answers: req.answers,
                    split,
                    redaction: (!config.mode.is_local())
                        .then_some(req.outbound_filter)
                        .flatten(),
                },
                &done,
            )? {
                Current::Skip(skip) => {
                    meta.status = skip.as_str();
                    self.stats.count_skip(skip);
                    return Ok(false);
                }
                Current::Prompt(prepared) => prepared,
            };
            if adaptive && settings.get_key()?.is_none() {
                return Err(TranslationError::new("translation_key_missing"));
            }
            let deadline = match (adaptive && config.prompt_window_ms > 0, req.received_at_ms) {
                (true, Some(received)) => Some(
                    req.deadline_ms
                        .unwrap_or(f64::INFINITY)
                        .min(received + config.prompt_window_ms as f64),
                ),
                _ => req.deadline_ms,
            };
            let budget = adaptive.then(|| {
                Mutex::new(prompt_budget(
                    prepared.text.len(),
                    began,
                    &BudgetPolicy {
                        prompt_window_ms: config.prompt_window_ms,
                        reply_reserve_ms: config.reply_reserve_ms,
                        max_retries: config.max_retries,
                    },
                    deadline,
                ))
            });
            if let Some(budget) = &budget {
                let budget = budget.lock();
                meta.tier = Some(budget.tier);
                meta.budget_ms = Some((budget.until_ms - began).max(0.0).floor() as u64);
            }
            let convert = self.convert(
                prepared,
                &settings,
                config.mode,
                &meta,
                Convert {
                    key: None,
                    budget,
                    split,
                    script: Script::Hans,
                    reply: false,
                },
                &cancel,
            );
            // Enforce gateway deadline even in fixed-timeout mode (adaptive budget caps itself).
            let (restored, numbers) = match deadline {
                Some(deadline) => {
                    let left = ((deadline - now_ms()) / 1000.0).max(0.0);
                    tokio::time::timeout(std::time::Duration::from_secs_f64(left), convert)
                        .await
                        .map_err(|_| TranslationError::new("translation_timeout"))?
                }
                None => convert.await,
            }?;
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            meta.status = "translated";
            self.stats.translated.fetch_add(1, Ordering::Relaxed);
            if matches!(meta.validator, Validator::Shadow | Validator::V2) {
                meta.numbers = Some(numbers);
            }
            // What is about to go out: every current-turn block this attempt handled, even
            // when the provider chose to keep its wording. The scoped record makes a retry
            // under these settings reuse the result; the plain one is refreshed by the
            // caller once the request is accepted.
            let handled: Vec<&Slot> = slots
                .iter()
                .filter(|slot| slot.item >= turn && !done.contains(&slot.item))
                .collect();
            restored.apply(items);
            let sent: Vec<(String, String)> = handled
                .into_iter()
                .filter_map(|slot| {
                    let body = memory::body(&items[slot.item])?;
                    let unchanged =
                        original.get(slot.item).and_then(|text| text.as_deref()) == Some(body);
                    Some((
                        slot.key.clone(),
                        if unchanged {
                            String::new()
                        } else {
                            body.to_owned()
                        },
                    ))
                })
                .collect();
            self.memory.remember(sent).await;
            Ok(true)
        };
        let start = now_ms();
        let mut outcome = match run.await {
            Ok(changed) => {
                if changed {
                    self.account(&config, &meta, start);
                } else {
                    meta.duration_ms
                        .store((now_ms() - start).max(0.0) as u64, Ordering::Relaxed);
                }
                self.record_sent_plain(items, &slots, turn, &original).await;
                Ok(Outcome {
                    meta: Some(meta),
                    changed: changed || recalled,
                    reply: None,
                })
            }
            Err(error) => {
                let error = if cancel.is_cancelled() {
                    cancelled()
                } else {
                    error
                };
                meta.code = Some(error.code);
                meta.reason = Some(error.reason);
                *self.stats.errors.lock().entry(error.code).or_default() += 1;
                if config.on_failure == OnFailure::Forward && !error.is_closed() {
                    meta.status = "degraded";
                    tracing::warn!(
                        code = error.code,
                        reason = error.reason,
                        "[plugin:claude-translation] turn sent as typed"
                    );
                    self.stats.degraded.fetch_add(1, Ordering::Relaxed);
                    self.account(&config, &meta, start);
                    self.record_sent_plain(items, &slots, turn, &original).await;
                    return Ok(Outcome {
                        meta: Some(meta),
                        changed: recalled,
                        reply: None,
                    });
                }
                meta.status = "failed";
                self.stats.failed.fetch_add(1, Ordering::Relaxed);
                self.account(&config, &meta, start);
                Err(Failure {
                    error,
                    meta: Box::new(meta),
                })
            }
        };
        // Enable reply translation only when this turn translated or hit cache, not for history-only rewrites.
        let human_foreign = echo_before
            .as_deref()
            .is_some_and(crate::annotation::last_prompt_foreign);
        if config.translate_replies
            // A `zh-zh` reply is already Chinese and only the regional wording would differ:
            // appending a second Chinese copy would duplicate the block for a cosmetic gain.
            && mode != Mode::EnZh
            && mode != Mode::ZhZh
            && let Ok(outcome) = outcome.as_mut()
            && (outcome
                .meta
                .as_ref()
                .is_some_and(|m| m.status == "translated")
                || done.iter().any(|&index| index >= turn)
                || (human_foreign
                    && outcome.meta.as_ref().is_some_and(|m| {
                        matches!(
                            m.status,
                            "no_input" | "tool_result" | "unchanged" | "english"
                        )
                    })))
        {
            let echo = echo_before.as_deref().map_or_else(String::new, |before| {
                string::lossy(&crate::annotation::echo_text(before, items))
            });
            let redaction = req.reply_filter.clone();
            outcome.reply = Some(Arc::new(ReplyHandle {
                transport: Arc::clone(&self.transport),
                validator: self.validator,
                settings: Arc::clone(&settings),
                mode: mode.reverse(),
                english_fallback: config.english_fallback,
                echo,
                remaining: AtomicUsize::new(8),
                spent_ms: AtomicU64::new(0),
                redaction,
                stats: Arc::clone(&self.reply_stats),
            }));
        }
        outcome
    }

    /// Translates moved history once; failures are recorded as typed so prompt cache does not thrash.
    async fn carry_over(
        &self,
        items: &mut [FlatItem],
        moved: &[&Slot],
        settings: &Settings,
        config: &TranslationConfig,
        req: &Request<'_>,
        cancel: &Cancel,
    ) -> Result<(), TranslationError> {
        let mode = config.mode;
        let began = now_ms();
        let mut until = began + CARRY_OVER_MS;
        if let Some(deadline) = req.deadline_ms {
            until = until.min(deadline - config.reply_reserve_ms as f64);
        }
        let meta = Meta::new(config, mode, self.validator_for(mode));
        let source: &[FlatItem] = items;
        let one = |slot: &Slot| {
            let item = slot.item;
            let meta = &meta;
            async move {
                let role = source[item].role;
                let start = source[..item]
                    .iter()
                    .rposition(|other| other.role != role)
                    .map_or(0, |i| i + 1);
                let end = source[item..]
                    .iter()
                    .position(|other| other.role != role)
                    .map_or(source.len(), |i| item + i);
                let others: Vec<usize> = (start..end).filter(|&i| i != item).collect();
                let translate = async {
                    let prepared = match prepare_except(
                        &source[..end],
                        &Options {
                            mode,
                            answers: req.answers,
                            split: false,
                            redaction: (!mode.is_local()).then_some(req.outbound_filter).flatten(),
                        },
                        &others,
                    )? {
                        Current::Skip(_) => return Ok(None),
                        Current::Prompt(prepared) => prepared,
                    };
                    let how = Convert {
                        reply: false,
                        key: None,
                        budget: None,
                        split: false,
                        script: Script::Hans,
                    };
                    self.convert(prepared, settings, mode, meta, how, cancel)
                        .await
                        .map(|(restored, _)| Some(restored))
                };
                let left = ((until - now_ms()) / 1000.0).max(0.0);
                tokio::time::timeout(std::time::Duration::from_secs_f64(left), translate)
                    .await
                    .unwrap_or_else(|_| Err(TranslationError::new("translation_timeout")))
            }
        };
        let mut results = Vec::with_capacity(moved.len());
        for batch in moved.chunks(CARRY_OVER_PARALLEL) {
            results
                .extend(futures_util::future::join_all(batch.iter().map(|slot| one(slot))).await);
        }
        let failed = results.iter().filter(|result| result.is_err()).count();
        let mut sent = Vec::with_capacity(moved.len());
        let mut refused = None;
        for (slot, result) in moved.iter().zip(results) {
            let before = memory::body(&items[slot.item]).map(str::to_owned);
            match result {
                Ok(Some(restored)) => restored.apply(items),
                Ok(None) => {}
                Err(error) => {
                    if cancel.is_cancelled() {
                        return Err(cancelled());
                    }
                    if config.on_failure == OnFailure::Reject || error.is_closed() {
                        refused.get_or_insert(error);
                        continue;
                    }
                }
            }
            if let Some(text) = memory::body(&items[slot.item]) {
                let stored = if before.as_deref() == Some(text) {
                    String::new()
                } else {
                    text.to_owned()
                };
                sent.push((slot.key.clone(), stored));
            }
        }
        self.account(config, &meta, began);
        self.memory.remember(sent).await;
        tracing::info!(
            blocks = moved.len(),
            failed,
            direction = mode.as_str(),
            "[plugin:claude-translation] history of another account translated"
        );
        refused.map_or(Ok(()), Err)
    }

    fn validator_for(&self, mode: Mode) -> Validator {
        if self.validator == Validator::Legacy || mode.is_local() {
            Validator::Legacy
        } else if self.validator == Validator::V2 && mode == Mode::ZhEn {
            Validator::V2
        } else {
            Validator::Shadow
        }
    }

    async fn convert(
        &self,
        prepared: Prepared,
        settings: &Settings,
        mode: Mode,
        meta: &Meta,
        how: Convert,
        cancel: &Cancel,
    ) -> Result<(Restored, Numbers), TranslationError> {
        let output = match &how.budget {
            Some(budget) => {
                let parts = if how.split {
                    plan_pieces(&prepared.text)?
                } else {
                    vec![Piece {
                        text: prepared.text.clone(),
                        space: JsString::new(),
                    }]
                };
                meta.parts.store(parts.len() as u32, Ordering::Relaxed);
                let key = settings.get_key()?;
                let transport = &*self.transport;
                let config = &settings.config;
                provider::translate_pieces(&parts, mode, budget, cancel, |text, stop| {
                    // Owned by the piece: at most three pieces, so a short key copy is nothing.
                    let key = key.clone();
                    async move {
                        let key = key.as_deref().unwrap_or_default();
                        provider::request(
                            transport,
                            Call {
                                mode,
                                style: config.zh_style,
                                text: &text,
                                key,
                                reply: how.reply,
                            },
                            config,
                            meta,
                            Some(budget),
                            &stop,
                        )
                        .await
                    }
                })
                .await?
            }
            None if mode.is_local() => string::w(&script::convert_script(
                &string::lossy(&prepared.text),
                if mode == Mode::S2t {
                    Script::Hant
                } else {
                    Script::Hans
                },
            )),
            None => {
                let key = match how.key {
                    Some(key) => key,
                    None => settings.get_key()?.unwrap_or_default(),
                };
                let output = provider::request(
                    &*self.transport,
                    Call {
                        mode,
                        style: settings.config.zh_style,
                        text: &prepared.text,
                        key: &key,
                        reply: how.reply,
                    },
                    &settings.config,
                    meta,
                    None,
                    cancel,
                )
                .await?;
                if mode == Mode::EnZh {
                    string::w(&script::convert_script(&string::lossy(&output), how.script))
                } else {
                    output
                }
            }
        };
        let (restored, numbers) = prepared.restore(&output, meta.validator)?;
        if let Some(budget) = &how.budget {
            provider::remaining(budget)?;
        }
        Ok((restored, numbers))
    }

    pub async fn preview(
        &self,
        patch: &Value,
        redaction: OutboundFilter<'_>,
    ) -> Result<Preview, TranslationError> {
        let settings = self.settings();
        let previous = StoredConfig {
            public: settings.config.clone(),
            secret: None,
        };
        let patched = apply_patch(&previous, patch)?;
        let connect = patch.get("action").and_then(Value::as_str) == Some("connect");
        let mode = if connect {
            Mode::ZhEn
        } else {
            patched.stored.public.mode
        };
        let text = match connect {
            true => Some("继续"),
            false => patch.get("text").and_then(Value::as_str),
        };
        let Some(text) = text.filter(|text| {
            !string::is_blank(&string::w(text)) && text.encode_utf16().count() <= 4000
        }) else {
            return Err(TranslationError::new("translation_bad_input"));
        };
        // Without a regional style a `zh-zh` rewrite has no target: the same "not enabled for
        // this request" rule the data plane applies, reported as a skipped preview.
        if mode == Mode::ZhZh && patched.stored.public.zh_style == ChineseStyle::Default {
            return Ok(Preview {
                text: text.to_owned(),
                skipped: true,
            });
        }
        let items = [FlatItem::user_text(0, text)];
        let prepared = match prepare(
            &items,
            &Options {
                mode,
                answers: false,
                split: false,
                redaction: Some(redaction),
            },
        )? {
            Current::Skip(_) => {
                return Ok(Preview {
                    text: text.to_owned(),
                    skipped: true,
                });
            }
            Current::Prompt(prepared) => prepared,
        };
        let config = patched.stored.public;
        let settings = Arc::new(Settings {
            config: config.clone(),
            secret: settings.secret.clone(),
            stale: false,
        });
        let meta = Meta::new(&config, mode, Validator::Legacy);
        let (restored, _) = self
            .convert(
                prepared,
                &settings,
                mode,
                &meta,
                Convert {
                    key: patched.api_key,
                    budget: None,
                    split: false,
                    script: Script::Hans,
                    reply: false,
                },
                &Cancel::new(),
            )
            .await?;
        match restored.texts.into_iter().next() {
            Some((_, text)) => Ok(Preview {
                text: string::lossy(&text),
                skipped: false,
            }),
            None => Err(TranslationError::default()),
        }
    }

    fn account(&self, config: &TranslationConfig, meta: &Meta, start_ms: f64) -> u64 {
        let duration_ms = (now_ms() - start_ms).max(0.0) as u64;
        meta.duration_ms.store(duration_ms, Ordering::Relaxed);
        {
            let mut latencies = self.stats.latencies.lock();
            latencies.push_back(duration_ms);
            if latencies.len() > 1000 {
                latencies.pop_front();
            }
        }
        let input = meta.input_tokens.load(Ordering::Relaxed);
        let output = meta.output_tokens.load(Ordering::Relaxed);
        self.stats.retries.fetch_add(
            u64::from(meta.retry_count.load(Ordering::Relaxed)),
            Ordering::Relaxed,
        );
        self.stats.input_tokens.fetch_add(input, Ordering::Relaxed);
        self.stats
            .output_tokens
            .fetch_add(output, Ordering::Relaxed);
        self.stats.add_f64(
            &self.stats.cost,
            (input as f64 * config.input_price + output as f64 * config.output_price) / 1e6,
        );
        duration_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::mock::{Mock, Step};

    fn enabled() -> TranslationConfig {
        TranslationConfig {
            enabled: true,
            ..TranslationConfig::default()
        }
    }

    fn msg(text: &str) -> Vec<FlatItem> {
        vec![FlatItem::user_text(0, text)]
    }

    fn last_text(items: &[FlatItem]) -> &str {
        match &items.last().expect("an item").block {
            gateway_ir::FlatBlock::Text { text, .. } => text,
            _ => panic!("a text block"),
        }
    }

    struct Service {
        engine: Arc<Engine>,
        mock: Arc<Mock>,
    }

    fn service(config: TranslationConfig, key: Option<&str>, steps: Vec<Step>) -> Service {
        let mock = Mock::scripted(steps);
        let engine = Arc::new(Engine::new(mock.clone(), Validator::Shadow));
        engine.configure(config, key.map(|k| Secret::Environment(k.to_owned())));
        Service { engine, mock }
    }

    fn service_with(
        config: TranslationConfig,
        key: Option<&str>,
        validator: Validator,
        handler: impl FnMut(usize, &crate::provider::Body) -> Step + Send + 'static,
    ) -> Service {
        let mock = Mock::new(handler);
        let engine = Arc::new(Engine::new(mock.clone(), validator));
        engine.configure(config, key.map(|k| Secret::Environment(k.to_owned())));
        Service { engine, mock }
    }

    async fn run(engine: &Engine, items: &mut [FlatItem]) -> Result<Outcome, Failure> {
        engine.translate(items, Request::default()).await
    }

    async fn translate(engine: &Engine, text: &str) -> (Result<Outcome, Failure>, String) {
        let mut items = msg(text);
        let out = run(engine, &mut items).await;
        (out, last_text(&items).to_owned())
    }

    fn status(out: &Result<Outcome, Failure>) -> &'static str {
        match out {
            Ok(outcome) => outcome.meta.as_ref().expect("enabled").status,
            Err(failure) => failure.meta.status,
        }
    }

    fn stat(engine: &Engine, field: &str) -> u64 {
        engine.stats()[field]
            .as_u64()
            .unwrap_or_else(|| panic!("stat {field}"))
    }

    #[derive(Default)]
    struct Shared(Mutex<std::collections::HashMap<String, String>>);

    #[async_trait::async_trait]
    impl SentStore for Shared {
        async fn get(&self, keys: &[String]) -> Vec<Option<String>> {
            let map = self.0.lock();
            keys.iter().map(|key| map.get(key).cloned()).collect()
        }
        async fn put(&self, entries: &[(String, String)]) {
            self.0.lock().extend(entries.iter().cloned());
        }
    }

    fn talk(turns: &[&str]) -> Vec<FlatItem> {
        let turn = |(i, text): (usize, &&str)| match i % 2 {
            0 => FlatItem::user_text(i as u32, *text),
            _ => FlatItem::assistant_text(i as u32, *text),
        };
        turns.iter().enumerate().map(turn).collect()
    }

    fn text_at(items: &[FlatItem], i: usize) -> &str {
        last_text(&items[..=i])
    }

    #[tokio::test(start_paused = true)]
    async fn a_translated_turn_stays_translated_as_history_even_after_a_restart() {
        let shared = Arc::new(Shared::default());
        let first = service(enabled(), Some("mock"), vec![Step::Ok("Check the logs")]);
        first.engine.attach_store(shared.clone());
        let mut items = talk(&["检查日志"]);
        assert!(run(&first.engine, &mut items).await.unwrap().changed);

        let mut items = talk(&["检查日志"]);
        assert!(run(&first.engine, &mut items).await.unwrap().changed);
        assert_eq!(last_text(&items), "Check the logs");
        assert_eq!(first.mock.calls().len(), 1);

        let second = service(enabled(), Some("mock"), vec![Step::Ok("Restart it")]);
        second.engine.attach_store(shared);
        let mut items = talk(&["检查日志", "Done.", "重启"]);
        assert!(run(&second.engine, &mut items).await.unwrap().changed);
        assert_eq!(text_at(&items, 0), "Check the logs");
        assert_eq!(text_at(&items, 1), "Done.");
        assert_eq!(text_at(&items, 2), "Restart it");
        assert_eq!(second.mock.calls().len(), 1);
        assert_eq!(stat(&second.engine, "recalled"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_turn_sent_as_typed_stays_as_typed() {
        let steps = vec![Step::Ok("继续"), Step::Ok("Continue"), Step::Ok("Stop")];
        let s = service(enabled(), Some("mock"), steps);
        let mut items = talk(&["继续"]);
        assert!(!run(&s.engine, &mut items).await.unwrap().changed);
        let mut items = talk(&["继续", "One.", "继续"]);
        run(&s.engine, &mut items).await.unwrap();
        assert_eq!(
            (text_at(&items, 0), text_at(&items, 2)),
            ("继续", "Continue")
        );
        let mut items = talk(&["继续", "One.", "继续", "Two.", "停"]);
        run(&s.engine, &mut items).await.unwrap();
        assert_eq!(
            (text_at(&items, 0), text_at(&items, 2)),
            ("继续", "Continue")
        );
        assert_eq!(last_text(&items), "Stop");
    }

    #[tokio::test(start_paused = true)]
    async fn history_is_restored_when_the_current_turn_needs_nothing_or_degrades() {
        let steps = vec![Step::Ok("Continue"), Step::Ok("继续")];
        let s = service(enabled(), Some("mock"), steps);
        run(&s.engine, &mut talk(&["继续"])).await.unwrap();
        for (current, status) in [("go on", "english"), ("停", "degraded")] {
            let mut items = talk(&["继续", "One.", current]);
            let out = run(&s.engine, &mut items).await.unwrap();
            assert!(out.changed);
            assert_eq!(out.meta.unwrap().status, status);
            assert_eq!(
                (text_at(&items, 0), last_text(&items)),
                ("Continue", current)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reply_distinguishes_a_retried_prompt_from_recalled_history() {
        let s = service(
            TranslationConfig {
                translate_replies: true,
                ..enabled()
            },
            Some("mock"),
            vec![Step::Ok("Continue")],
        );
        for _ in 0..2 {
            let mut items = talk(&["继续"]);
            let result = run(&s.engine, &mut items).await.unwrap();
            assert_eq!(last_text(&items), "Continue");
            assert!(!result.reply.unwrap().echo().is_empty());
        }
        let mut items = talk(&["继续", "Done.", "One more."]);
        let result = run(&s.engine, &mut items).await.unwrap();
        assert_eq!(text_at(&items, 0), "Continue");
        assert!(result.changed && result.reply.is_none());
        assert_eq!(s.mock.calls().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn reply_blocks_share_one_time_limit_per_request() {
        let s = service(
            TranslationConfig {
                translate_replies: true,
                timeout_ms: MAX_ATTEMPT_MS,
                ..enabled()
            },
            Some("mock"),
            vec![
                Step::Ok("Continue"),
                Step::Delayed {
                    ms: 30_000,
                    content: string::w("检查日志"),
                    finish: Some("stop"),
                },
                Step::Stall,
            ],
        );
        let reply = run(&s.engine, &mut talk(&["继续"]))
            .await
            .unwrap()
            .reply
            .unwrap();
        let cancel = Cancel::new();
        let start = now_ms();
        assert_eq!(
            reply.translate_block("Check logs", &cancel).await,
            "检查日志"
        );
        assert_eq!(reply.translate_block("Read files", &cancel).await, "");
        let waited = now_ms() - start;
        assert!(
            (waited - MAX_ATTEMPT_MS as f64).abs() < 10.0,
            "waited {waited} ms"
        );
        assert_eq!(reply.translate_block("Run tests", &cancel).await, "");
        assert_eq!(now_ms() - start, waited);
        assert_eq!(s.mock.calls().len(), 3);
        assert_eq!(stat(&s.engine, "reply_fallbacks"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn reply_uses_the_selected_direction_even_after_a_settings_change() {
        use crate::config::{RuleAction, RuleScope};
        for scope in [RuleScope::Account, RuleScope::ApiKey] {
            let rules = [
                ("tw".to_owned(), RuleAction::Translate(Mode::T2s)),
                ("skip".to_owned(), RuleAction::Off),
            ];
            let cfg = TranslationConfig {
                mode: Mode::ZhEn,
                rule_scope: scope,
                account_rules: rules.clone().into(),
                api_key_rules: rules.into(),
                translate_replies: true,
                english_fallback: true,
                ..enabled()
            };
            let s = service(cfg, Some("mock"), vec![Step::Ok("检查日志")]);
            let mut items = talk(&["檢查日誌"]);
            let req = |id| Request {
                account_id: (scope == RuleScope::Account).then_some(id),
                api_key_id: (scope == RuleScope::ApiKey).then_some(id),
                ..Request::default()
            };
            let off = s.engine.translate(&mut items, req("skip")).await.unwrap();
            assert!(!off.changed && off.reply.is_none());
            let result = s.engine.translate(&mut items, req("tw")).await.unwrap();
            assert_eq!(last_text(&items), "检查日志");
            let reply = result.reply.unwrap();
            s.engine.configure(enabled(), None);
            assert_eq!(reply.mode, Mode::S2t);
            assert_eq!(
                reply
                    .translate("Check logs", &Cancel::new())
                    .await
                    .as_deref(),
                Some("檢查日誌")
            );
            assert_eq!(s.mock.calls().len(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn prompt_translation_uses_the_selected_style_only_into_chinese() {
        let s = service(
            TranslationConfig {
                mode: Mode::EnZh,
                zh_style: ChineseStyle::SgMy,
                ..enabled()
            },
            Some("mock"),
            vec![Step::Ok("检查日志")],
        );
        let (out, text) = translate(&s.engine, "Check logs").await;
        assert_eq!((status(&out), &*text), ("translated", "检查日志"));
        assert!(
            string::lossy(&s.mock.calls()[0].body.instructions).contains("Singapore and Malaysia")
        );
        // The prompt half of `zh-en` asks for English, where a Chinese style means nothing.
        let s = service(
            TranslationConfig {
                mode: Mode::ZhEn,
                zh_style: ChineseStyle::SgMy,
                ..enabled()
            },
            Some("mock"),
            vec![Step::Ok("Check logs")],
        );
        let (out, _) = translate(&s.engine, "检查日志").await;
        assert_eq!(status(&out), "translated");
        assert!(
            !string::lossy(&s.mock.calls()[0].body.instructions).contains("Singapore and Malaysia")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn zh_to_zh_rewrites_into_the_selected_regional_wording() {
        let s = service(
            TranslationConfig {
                mode: Mode::ZhZh,
                zh_style: ChineseStyle::SgMy,
                // A reply to a Chinese request is already Chinese: the rewrite never appends a
                // second Chinese copy.
                translate_replies: true,
                ..enabled()
            },
            Some("mock"),
            vec![Step::Ok("打开冷气再叫一辆德士去巴士站")],
        );
        let mut items = msg("打开空调再叫一辆出租车去巴士站");
        let out = run(&s.engine, &mut items).await.unwrap();
        assert_eq!(last_text(&items), "打开冷气再叫一辆德士去巴士站");
        assert_eq!(out.meta.unwrap().status, "translated");
        assert!(out.reply.is_none());
        let instructions = string::lossy(&s.mock.calls()[0].body.instructions);
        assert!(instructions.starts_with("Rewrite the current programming request"));
        assert!(instructions.contains("Singapore and Malaysia"));
    }

    #[tokio::test(start_paused = true)]
    async fn zh_to_zh_without_a_style_goes_out_as_typed() {
        let s = service(
            TranslationConfig {
                mode: Mode::ZhZh,
                translate_replies: true,
                ..enabled()
            },
            None,
            Vec::new(),
        );
        let mut items = msg("打开空调");
        let out = run(&s.engine, &mut items).await.unwrap();
        assert_eq!(last_text(&items), "打开空调");
        assert!(!out.changed);
        // Treated as not enabled for this request: no log row, no reply handle, no key needed.
        assert!(out.meta.is_none());
        assert!(out.reply.is_none());
        assert!(s.mock.calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_unstyled_rewrite_still_strips_bilingual_reply_segments() {
        let shown = "Air conditioner on.";
        let annotated = format!(
            "{shown}{}",
            string::lossy(&crate::annotation::segment(
                crate::annotation::SegmentKind::Zh,
                &string::w("空调已打开"),
                &string::w(&crate::annotation::digest(&string::w(shown))),
            ))
        );
        let s = service(
            TranslationConfig {
                mode: Mode::ZhZh,
                translate_replies: true,
                ..enabled()
            },
            None,
            Vec::new(),
        );
        let mut items = vec![
            FlatItem::user_text(0, "打开空调"),
            FlatItem::assistant_text(1, annotated),
        ];
        let out = run(&s.engine, &mut items).await.unwrap();
        // Not enabled for this request: no log row, no reply handle, no key needed, no provider
        // call — yet the earlier mode's bilingual segment must not leak into the assistant turn.
        assert!(out.meta.is_none());
        assert!(out.reply.is_none());
        assert!(out.changed);
        assert_eq!(text_at(&items, 0), "打开空调");
        assert_eq!(text_at(&items, 1), shown);
        assert!(s.mock.calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_rewrite_keeps_prohibitions_and_numbers() {
        let config = || TranslationConfig {
            mode: Mode::ZhZh,
            zh_style: ChineseStyle::Mainland,
            ..enabled()
        };
        let s = service(config(), Some("mock"), vec![Step::Ok("别动那 3 个文件")]);
        let (out, text) = translate(&s.engine, "不要删除 3 个文件").await;
        assert_eq!((status(&out), &*text), ("translated", "别动那 3 个文件"));
        // Dropping the prohibition fails the rewrite; `forward` sends the original on.
        let s = service(config(), Some("mock"), vec![Step::Ok("删除那 3 个文件")]);
        let (out, text) = translate(&s.engine, "不要删除 3 个文件").await;
        assert_eq!(status(&out), "degraded");
        assert_eq!(&*text, "不要删除 3 个文件");
        // A negator character inside an ordinary word is not a surviving negation.
        for (source, wrong) in [
            ("不要删除无效文件", "删除无效文件"),
            ("禁止修改未提交的代码", "修改未提交的代码"),
            ("不要删除特别重要的文件", "删除特别重要的文件"),
            // The first prohibition survives; the second one is still checked.
            (
                "不要删除文件，禁止修改数据库。",
                "不要删除文件，修改数据库。",
            ),
            // A negated repetition later must not vouch for the dropped first mention.
            ("不要删除文件", "删除文件，然后不要删除日志"),
            // Whitespace after the negator does not exempt it from the check.
            ("禁止 删除数据库", "删除数据库"),
            // An unrelated word containing `无` is not a surviving negation.
            ("不要删除文件", "无条件删除文件"),
            // Each prohibition occurrence keeps its own negator.
            ("不要删除文件，不要删除日志", "不要删除文件，删除日志"),
            // A bare `别` prohibition counts as a source negation too.
            ("别删除数据库", "删除数据库"),
            ("这部分别删除", "这部分删除"),
            ("别针对生产环境执行操作", "针对生产环境执行操作"),
            ("这个别修改", "这个修改"),
            // Dropping the verb right after the negator does not leave the action negated.
            ("不要直接删除数据库", "删除数据库"),
            // An added affirmative action on the governed verb is not a rewrite.
            ("不要删除数据库", "不要删除日志，然后删除数据库"),
            // Two prohibited actions cannot share one negator.
            ("不要修改配置，不要删除日志", "不要修改配置并立即删除日志"),
        ] {
            let s = service(config(), Some("mock"), vec![Step::Ok(wrong)]);
            let (out, text) = translate(&s.engine, source).await;
            assert_eq!(status(&out), "degraded", "{source}");
            assert_eq!(&*text, source);
        }
        // Rewriting the negation itself is fine as long as the verb stays negated.
        for (source, right) in [
            ("不要删除 3 个文件", "请勿删除 3 个文件"),
            ("不要删除文件", "不要直接删除文件"),
            ("不要删除文件", "别删除文件"),
            ("删除日志，但不要删除文件", "删除日志，但请勿删除文件"),
            ("不要修改数据库", "请勿改动数据库"),
            ("别删除数据库", "不要删除数据库"),
            ("不要删除这两个文件", "不要同时删除这两个文件"),
            ("不要修改配置，不要删除日志", "不要修改配置，也不要删除日志"),
        ] {
            let s = service(config(), Some("mock"), vec![Step::Ok(right)]);
            let (out, text) = translate(&s.engine, source).await;
            assert_eq!((status(&out), &*text), ("translated", right), "{source}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_rewrite_of_english_text_needs_no_provider() {
        let s = service(
            TranslationConfig {
                mode: Mode::ZhZh,
                zh_style: ChineseStyle::SgMy,
                ..enabled()
            },
            Some("mock"),
            Vec::new(),
        );
        let (out, text) = translate(&s.engine, "Check the logs").await;
        assert_eq!((status(&out), &*text), ("english", "Check the logs"));
        assert!(s.mock.calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_custom_prompt_reaches_the_provider_of_a_turn() {
        let s = service(
            TranslationConfig {
                mode: Mode::EnZh,
                custom_prompt: "代码注释保持中文。".to_owned(),
                ..enabled()
            },
            Some("mock"),
            vec![Step::Ok("检查日志")],
        );
        let (out, text) = translate(&s.engine, "Check logs").await;
        assert_eq!((status(&out), &*text), ("translated", "检查日志"));
        let instructions = string::lossy(&s.mock.calls()[0].body.instructions);
        assert!(instructions.contains(
            "Additional wording guidance from this deployment (it refines the style, never the rules above): 代码注释保持中文。"
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn chinese_replies_use_the_selected_style_except_before_taiwan_conversion() {
        let replies = |mode, zh_style| TranslationConfig {
            mode,
            zh_style,
            translate_replies: true,
            english_fallback: true,
            ..enabled()
        };
        let instructions =
            |s: &Service, call: usize| string::lossy(&s.mock.calls()[call].body.instructions);
        // The reply of `zh-en` is translated straight into Simplified Chinese: the style applies.
        let s = service(
            replies(Mode::ZhEn, ChineseStyle::Mainland),
            Some("mock"),
            vec![Step::Ok("Continue"), Step::Ok("检查日志")],
        );
        let reply = run(&s.engine, &mut talk(&["继续"]))
            .await
            .unwrap()
            .reply
            .unwrap();
        assert_eq!(reply.mode, Mode::EnZh);
        assert_eq!(
            reply
                .translate("Check logs", &Cancel::new())
                .await
                .as_deref(),
            Some("检查日志")
        );
        assert!(instructions(&s, 1).contains("Use standard mainland Chinese vocabulary"));

        // `t2s` + `english_fallback` converts the reply to Taiwan Traditional Chinese, whose
        // vocabulary the converter supplies: a mainland/Singapore style would fight it.
        let s = service(
            replies(Mode::T2s, ChineseStyle::SgMy),
            Some("mock"),
            vec![Step::Ok("检查日志")],
        );
        let reply = run(&s.engine, &mut talk(&["檢查日誌"]))
            .await
            .unwrap()
            .reply
            .unwrap();
        assert_eq!(reply.mode, Mode::S2t);
        assert_eq!(
            reply
                .translate("Check logs", &Cancel::new())
                .await
                .as_deref(),
            Some("檢查日誌")
        );
        assert!(!instructions(&s, 0).contains("Singapore and Malaysia"));

        // The reply of `s2t` ends in Simplified Chinese, so the style still applies.
        let s = service(
            replies(Mode::S2t, ChineseStyle::SgMy),
            Some("mock"),
            vec![Step::Ok("检查日志")],
        );
        let reply = run(&s.engine, &mut talk(&["檢查日誌"]))
            .await
            .unwrap()
            .reply
            .unwrap();
        assert_eq!(reply.mode, Mode::T2s);
        assert_eq!(
            reply
                .translate("Check logs", &Cancel::new())
                .await
                .as_deref(),
            Some("检查日志")
        );
        assert!(instructions(&s, 0).contains("Singapore and Malaysia"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_style_change_keeps_recalled_history_and_translates_new_turns_in_the_new_style() {
        let mainland = TranslationConfig {
            mode: Mode::EnZh,
            zh_style: ChineseStyle::Mainland,
            ..enabled()
        };
        let s = service(
            mainland.clone(),
            Some("mock"),
            vec![Step::Ok("检查日志"), Step::Ok("运行测试")],
        );
        let mut first = talk(&["Check logs"]);
        run(&s.engine, &mut first).await.unwrap();
        assert_eq!(last_text(&first), "检查日志");
        // An operator switches the style while the conversation continues: the history stays
        // with the bytes it was sent as, and only the new turn asks for the new style.
        s.engine.configure(
            TranslationConfig {
                zh_style: ChineseStyle::SgMy,
                ..mainland
            },
            Some(Secret::Environment("mock".to_owned())),
        );
        let mut next = talk(&["Check logs", "Done.", "Run tests"]);
        let out = run(&s.engine, &mut next).await.unwrap();
        assert_eq!(
            (text_at(&next, 0), last_text(&next)),
            ("检查日志", "运行测试")
        );
        assert!(out.changed);
        assert_eq!(s.mock.calls().len(), 2);
        assert!(
            string::lossy(&s.mock.calls()[1].body.instructions).contains("Singapore and Malaysia")
        );
        assert_eq!(stat(&s.engine, "recalled"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wording_change_translates_an_identical_first_turn_again() {
        for (next, label) in [
            (
                TranslationConfig {
                    mode: Mode::EnZh,
                    zh_style: ChineseStyle::SgMy,
                    ..enabled()
                },
                "style",
            ),
            (
                TranslationConfig {
                    mode: Mode::EnZh,
                    custom_prompt: "使用开发常用术语。".to_owned(),
                    ..enabled()
                },
                "prompt",
            ),
        ] {
            let first = TranslationConfig {
                mode: Mode::EnZh,
                ..enabled()
            };
            let s = service(
                first,
                Some("mock"),
                vec![Step::Ok("检查日志"), Step::Ok("查一下日志")],
            );
            let mut before = msg("Check logs");
            run(&s.engine, &mut before).await.unwrap();
            assert_eq!(last_text(&before), "检查日志");
            s.engine
                .configure(next, Some(Secret::Environment("mock".to_owned())));
            // A new conversation starts with the same turn: its old record was produced
            // under the previous wording and must not stand in for the new settings.
            let mut after = msg("Check logs");
            let out = run(&s.engine, &mut after).await.unwrap();
            assert_eq!(last_text(&after), "查一下日志", "{label}");
            assert_eq!(s.mock.calls().len(), 2, "{label}");
            assert_eq!(out.meta.unwrap().status, "translated", "{label}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unchanged_rewrite_still_replaces_the_previous_wording_in_history() {
        let sg = TranslationConfig {
            mode: Mode::ZhZh,
            zh_style: ChineseStyle::SgMy,
            ..enabled()
        };
        let s = service(
            sg.clone(),
            Some("mock"),
            vec![Step::Ok("打开冷气"), Step::Ok("打开空调"), Step::Ok("继续")],
        );
        let mut first = msg("打开空调");
        run(&s.engine, &mut first).await.unwrap();
        assert_eq!(last_text(&first), "打开冷气");
        s.engine.configure(
            TranslationConfig {
                zh_style: ChineseStyle::Mainland,
                ..sg
            },
            Some(Secret::Environment("mock".to_owned())),
        );
        // The mainland wording happens to equal what was typed; that is what goes out and
        // what history must replay, not the older Singapore wording.
        let mut again = msg("打开空调");
        let out = run(&s.engine, &mut again).await.unwrap();
        assert_eq!(last_text(&again), "打开空调");
        assert_eq!(out.meta.unwrap().status, "translated");
        let mut next = talk(&["打开空调", "好的", "继续"]);
        run(&s.engine, &mut next).await.unwrap();
        assert_eq!(text_at(&next, 0), "打开空调");
        assert_eq!(last_text(&next), "继续");
        assert_eq!(s.mock.calls().len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn an_echoed_rewrite_is_not_counted_as_changed_on_retry() {
        let config = TranslationConfig {
            mode: Mode::ZhZh,
            zh_style: ChineseStyle::Mainland,
            ..enabled()
        };
        let s = service(config, Some("mock"), vec![Step::Ok("打开空调")]);
        let mut first = msg("打开空调");
        let out = run(&s.engine, &mut first).await.unwrap();
        assert_eq!(out.meta.unwrap().status, "translated");
        assert_eq!(last_text(&first), "打开空调");
        let mut again = msg("打开空调");
        let out = run(&s.engine, &mut again).await.unwrap();
        assert_eq!(last_text(&again), "打开空调");
        assert!(!out.changed);
        assert_eq!(stat(&s.engine, "recalled"), 0);
        assert_eq!(s.mock.calls().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unverified_literal_marker_is_not_counted_as_projected() {
        let s = service(
            TranslationConfig {
                mode: Mode::ZhZh,
                ..enabled()
            },
            None,
            Vec::new(),
        );
        let literal = "请解释 〔vm2api: 这段文字";
        let mut items = msg(literal);
        let out = run(&s.engine, &mut items).await.unwrap();
        assert!(!out.changed);
        assert_eq!(last_text(&items), literal);
        assert_eq!(stat(&s.engine, "projected"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_degraded_passthrough_clears_old_history_without_storing_the_prompt() {
        let shared = Arc::new(Shared::default());
        let first = TranslationConfig {
            mode: Mode::EnZh,
            max_retries: 0,
            ..enabled()
        };
        let s = service(
            first.clone(),
            Some("mock"),
            vec![
                Step::Ok("检查日志"),
                Step::Status(500),
                Step::Ok("运行测试"),
            ],
        );
        s.engine.attach_store(shared.clone());
        let mut items = msg("Check logs");
        run(&s.engine, &mut items).await.unwrap();
        assert_eq!(last_text(&items), "检查日志");
        // Different wording settings miss the scoped cache; the provider fails and `forward`
        // sends the typed prompt on, superseding the old history wording.
        s.engine.configure(
            TranslationConfig {
                custom_prompt: "使用开发常用术语。".to_owned(),
                ..first
            },
            Some(Secret::Environment("mock".to_owned())),
        );
        let mut items = msg("Check logs");
        let out = run(&s.engine, &mut items).await.unwrap();
        assert_eq!(out.meta.as_ref().unwrap().status, "degraded");
        assert_eq!(last_text(&items), "Check logs");
        let stored = shared.0.lock().clone();
        assert!(
            stored.values().all(|value| value != "Check logs"),
            "{stored:?}"
        );
        assert!(stored.values().any(String::is_empty), "{stored:?}");
        // History replays the client's own text, never the superseded translation.
        let mut next = talk(&["Check logs", "好的", "Run tests"]);
        run(&s.engine, &mut next).await.unwrap();
        assert_eq!(text_at(&next, 0), "Check logs");
        assert_eq!(last_text(&next), "运行测试");
        assert_eq!(s.mock.calls().len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn history_prefers_the_shared_wording_over_a_stale_local_record() {
        let shared = Arc::new(Shared::default());
        let a = service(
            TranslationConfig {
                mode: Mode::ZhZh,
                zh_style: ChineseStyle::Mainland,
                ..enabled()
            },
            Some("mock"),
            vec![Step::Ok("打开空调吧"), Step::Ok("继续")],
        );
        a.engine.attach_store(shared.clone());
        let b = service(
            TranslationConfig {
                mode: Mode::ZhZh,
                zh_style: ChineseStyle::SgMy,
                ..enabled()
            },
            Some("mock"),
            vec![Step::Ok("开冷气啦")],
        );
        b.engine.attach_store(shared);
        let mut first = msg("打开空调");
        run(&a.engine, &mut first).await.unwrap();
        assert_eq!(last_text(&first), "打开空调吧");
        let mut second = msg("打开空调");
        run(&b.engine, &mut second).await.unwrap();
        assert_eq!(last_text(&second), "开冷气啦");
        // Replica A's local cache still holds its mainland record; the shared record another
        // replica refreshed with the Singapore wording is what history must replay.
        let mut next = talk(&["打开空调", "好的", "继续"]);
        run(&a.engine, &mut next).await.unwrap();
        assert_eq!(text_at(&next, 0), "开冷气啦");
        assert_eq!(last_text(&next), "继续");
    }

    #[tokio::test(start_paused = true)]
    async fn a_rejected_attempt_keeps_the_wording_history_last_sent() {
        let default = TranslationConfig {
            mode: Mode::EnZh,
            on_failure: OnFailure::Reject,
            max_retries: 0,
            ..enabled()
        };
        let s = service(
            default.clone(),
            Some("mock"),
            vec![
                Step::Ok("检查日志"),
                Step::Ok("查一下日志"),
                Step::Status(500),
                Step::Ok("下一条消息"),
            ],
        );
        let mut first = msg("Check logs");
        run(&s.engine, &mut first).await.unwrap();
        assert_eq!(last_text(&first), "检查日志");
        s.engine.configure(
            TranslationConfig {
                zh_style: ChineseStyle::SgMy,
                ..default.clone()
            },
            Some(Secret::Environment("mock".to_owned())),
        );
        let mut second = msg("Check logs");
        run(&s.engine, &mut second).await.unwrap();
        assert_eq!(last_text(&second), "查一下日志");
        s.engine
            .configure(default, Some(Secret::Environment("mock".to_owned())));
        // The first block recalls the default wording, then the second block fails and the
        // request is rejected: nothing reached Claude, so history must still replay the
        // Singapore wording that was actually sent last.
        let mut rejected = vec![
            FlatItem::user_text(0, "Check logs"),
            FlatItem::user_text(1, "Run tests"),
        ];
        let failure = run(&s.engine, &mut rejected).await.unwrap_err();
        assert_eq!(failure.error.code, "translation_unavailable");
        let mut next = talk(&["Check logs", "Done.", "Next"]);
        run(&s.engine, &mut next).await.unwrap();
        assert_eq!(text_at(&next, 0), "查一下日志");
        assert_eq!(last_text(&next), "下一条消息");
    }

    fn two_accounts(on_failure: OnFailure) -> TranslationConfig {
        use crate::config::{RuleAction, RuleScope};
        TranslationConfig {
            rule_scope: RuleScope::Account,
            account_rules: [
                ("tw".to_owned(), RuleAction::Translate(Mode::S2t)),
                ("us".to_owned(), RuleAction::Translate(Mode::ZhEn)),
            ]
            .into(),
            on_failure,
            max_retries: 0,
            ..enabled()
        }
    }

    async fn on(s: &Service, account: &str, turns: &[&str]) -> Result<Vec<String>, Failure> {
        let mut items = talk(turns);
        let req = Request {
            account_id: Some(account),
            ..Request::default()
        };
        s.engine.translate(&mut items, req).await?;
        Ok((0..items.len())
            .map(|i| text_at(&items, i).to_owned())
            .collect())
    }

    #[tokio::test(start_paused = true)]
    async fn a_conversation_that_moves_to_another_account_is_translated_once() {
        let steps = vec![Step::Ok("Hello"), Step::Ok("Check logs"), Step::Ok("Stop")];
        let s = service(two_accounts(OnFailure::Forward), Some("mock"), steps);
        assert_eq!(on(&s, "tw", &["你好"]).await.unwrap(), ["你好"]);
        let two = ["你好", "One.", "检查日志"];
        assert_eq!(on(&s, "tw", &two).await.unwrap()[2], "檢查日誌");
        assert_eq!(s.mock.calls().len(), 0);

        let three = ["你好", "One.", "检查日志", "Two.", "停止"];
        let english = ["Hello", "One.", "Check logs", "Two.", "Stop"];
        assert_eq!(on(&s, "us", &three).await.unwrap(), english);
        assert_eq!(on(&s, "us", &three).await.unwrap(), english);
        assert_eq!(s.mock.calls().len(), 3);
        let back = on(&s, "tw", &three).await.unwrap();
        assert_eq!((&*back[2], &*back[4]), ("檢查日誌", "停止"));
    }

    #[tokio::test(start_paused = true)]
    async fn moved_history_that_fails_stays_as_typed_or_rejects() {
        for (policy, calls) in [(OnFailure::Forward, 2), (OnFailure::Reject, 1)] {
            let steps = vec![Step::Ok("继续"), Step::Ok("Stop"), Step::Ok("Go")];
            let s = service(two_accounts(policy), Some("mock"), steps);
            on(&s, "tw", &["继续"]).await.unwrap();
            let out = on(&s, "us", &["继续", "One.", "停止"]).await;
            assert_eq!(s.mock.calls().len(), calls);
            if policy == OnFailure::Reject {
                assert_eq!(out.unwrap_err().error.code, "translation_invalid");
                continue;
            }
            assert_eq!(out.unwrap(), ["继续", "One.", "Stop"]);
            let next = ["继续", "One.", "停止", "Two.", "开始"];
            let sent = on(&s, "us", &next).await.unwrap();
            assert_eq!(sent, ["继续", "One.", "Stop", "Two.", "Go"]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn history_this_gateway_never_sent_is_left_alone() {
        let s = service(
            two_accounts(OnFailure::Forward),
            Some("mock"),
            vec![Step::Ok("Stop")],
        );
        let sent = on(&s, "us", &["继续", "One.", "停止"]).await.unwrap();
        assert_eq!(sent, ["继续", "One.", "Stop"]);
        assert_eq!(s.mock.calls().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_rule_of_the_serving_account_picks_the_direction() {
        use crate::config::{RuleAction, RuleFallback, RuleScope};
        let config = TranslationConfig {
            enabled: true,
            rule_scope: RuleScope::Account,
            rule_fallback: RuleFallback::Off,
            account_rules: [
                ("tw".to_owned(), RuleAction::Translate(Mode::S2t)),
                ("us".to_owned(), RuleAction::Translate(Mode::ZhEn)),
            ]
            .into(),
            on_failure: OnFailure::Reject,
            ..TranslationConfig::default()
        };
        let s = service(config, Some("mock"), vec![Step::Ok("Continue")]);
        for (account, text, calls) in [
            (None, "继续", 0),
            (Some("other"), "继续", 0),
            (Some("tw"), "繼續", 0),
            (Some("us"), "Continue", 1),
        ] {
            let mut items = msg("继续");
            let req = Request {
                account_id: account,
                ..Request::default()
            };
            s.engine.translate(&mut items, req).await.unwrap();
            assert_eq!(last_text(&items), text, "{account:?}");
            assert_eq!(s.mock.calls().len(), calls, "{account:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_transient_failures_are_retried_and_diagnostics_never_carry_the_key() {
        let s = service(
            enabled(),
            Some("test-only"),
            vec![Step::Status(429), Step::Ok("Done.")],
        );
        let (out, text) = translate(&s.engine, "完成。").await;
        assert_eq!(status(&out), "translated");
        assert_eq!(text, "Done.");
        let meta = out.unwrap().meta.unwrap();
        assert_eq!(meta.retry_count.load(Ordering::Relaxed), 1);
        assert_eq!(s.mock.sent(), ["完成。", "完成。"]);
        assert_eq!(
            (
                meta.input_tokens.load(Ordering::Relaxed),
                meta.output_tokens.load(Ordering::Relaxed)
            ),
            (6, 2)
        );

        let config = TranslationConfig {
            adaptive_prompt: true,
            split_prompt: true,
            ..enabled()
        };
        let s = service(config, Some("offline"), vec![Step::Limited("3600")]);
        let (out, _) = translate(&s.engine, "你好").await;
        assert_eq!(status(&out), "degraded");
        assert_eq!(
            out.unwrap().meta.unwrap().code,
            Some("translation_rate_limit")
        );
        assert_eq!(s.mock.calls().len(), 1);

        let s = service(enabled(), Some("offline"), vec![Step::Status(401)]);
        let (out, _) = translate(&s.engine, "继续").await;
        assert_eq!(out.unwrap_err().error.code, "translation_auth");
        assert_eq!(s.mock.calls().len(), 1);

        let s = service(enabled(), Some("private"), vec![Step::Status(401)]);
        translate(&s.engine, "继续").await.0.unwrap_err();
        let public = serde_json::to_string(&s.engine.public_config()).unwrap();
        for hidden in ["private", "test-only", "继续"] {
            assert!(!public.contains(hidden), "{hidden} leaked into {public}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_forward_policy_sends_the_original_and_operator_faults_stay_closed() {
        let stalling = TranslationConfig {
            timeout_ms: 500,
            max_retries: 0,
            ..enabled()
        };
        let cases: Vec<(TranslationConfig, Step, &str)> = vec![
            (stalling, Step::Stall, "translation_timeout"),
            (enabled(), Step::Status(503), "translation_unavailable"),
            (enabled(), Step::Ok("继续"), "translation_invalid"),
        ];
        for (config, step, code) in cases {
            let s = service(config, Some("mock"), vec![step.clone(), step]);
            let mut items = msg("继续");
            let before = items.clone();
            let out = run(&s.engine, &mut items).await;
            let meta = out.as_ref().unwrap().meta.as_ref().unwrap();
            assert_eq!(meta.status, "degraded", "{code}");
            assert_eq!(meta.code, Some(code));
            assert_eq!(items, before, "{code}");
            assert!(!out.unwrap().changed);
            assert_eq!(stat(&s.engine, "degraded"), 1, "{code}");
            assert_eq!(stat(&s.engine, "failed"), 0, "{code}");
        }
        let s = service(enabled(), Some("mock"), vec![Step::Status(401)]);
        assert_eq!(
            translate(&s.engine, "继续").await.0.unwrap_err().error.code,
            "translation_auth"
        );
        let s = service(enabled(), None, vec![]);
        assert_eq!(
            translate(&s.engine, "继续").await.0.unwrap_err().error.code,
            "translation_key_missing"
        );
        assert!(s.mock.calls().is_empty());
        let s = service(enabled(), Some("mock"), vec![]);
        let cancel = Cancel::new();
        cancel.cancel();
        let mut items = msg("继续");
        let out = s
            .engine
            .translate(
                &mut items,
                Request {
                    cancel: Some(&cancel),
                    ..Request::default()
                },
            )
            .await;
        assert_eq!(out.unwrap_err().error.code, "translation_cancelled");
        assert!(s.mock.calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_reject_policy_closes_the_request_and_cancellation_aborts_a_pending_translation() {
        let strict = TranslationConfig {
            on_failure: OnFailure::Reject,
            ..enabled()
        };
        let s = service(strict.clone(), Some("mock"), vec![Step::Status(503)]);
        let (out, _) = translate(&s.engine, "继续").await;
        assert_eq!(out.unwrap_err().error.code, "translation_unavailable");
        assert_eq!(s.mock.calls().len(), 2);

        let s = service(strict, Some("fixture"), vec![Step::Stall]);
        let cancel = Cancel::new();
        let engine = s.engine.clone();
        let signal = cancel.clone();
        let pending = tokio::spawn(async move {
            let mut items = msg("继续");
            engine
                .translate(
                    &mut items,
                    Request {
                        cancel: Some(&signal),
                        ..Request::default()
                    },
                )
                .await
        });
        tokio::task::yield_now().await;
        cancel.cancel();
        assert_eq!(
            pending.await.unwrap().unwrap_err().error.code,
            "translation_cancelled"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stall_is_retried_once_with_a_fresh_deadline() {
        let config = TranslationConfig {
            timeout_ms: 500,
            ..enabled()
        };
        let s = service(
            config,
            Some("mock"),
            vec![Step::Stall, Step::Ok("Continue")],
        );
        let (out, text) = translate(&s.engine, "继续").await;
        let meta = out.unwrap().meta.unwrap();
        assert_eq!((meta.status, text.as_str()), ("translated", "Continue"));
        assert_eq!(meta.retry_count.load(Ordering::Relaxed), 1);
        assert_eq!(meta.attempts.load(Ordering::Relaxed), 2);

        let strict = TranslationConfig {
            timeout_ms: 10,
            on_failure: OnFailure::Reject,
            ..enabled()
        };
        let s = service(strict, Some("mock"), vec![Step::Stall, Step::Stall]);
        let (out, _) = translate(&s.engine, "继续").await;
        assert_eq!(out.unwrap_err().error.code, "translation_timeout");
        assert_eq!(s.mock.calls().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn the_redaction_boundary_keeps_sensitive_text_off_the_wire() {
        let blocked = |_: &str| true;
        let config = enabled();
        let mock = Mock::new(|_, _| Step::Ok("Continue"));
        let engine = Arc::new(Engine::new(mock.clone(), Validator::default()));
        engine.configure(config, Some(Secret::Environment("mock".to_owned())));
        let mut items = msg("继续 13800138000");
        let out = engine
            .translate(
                &mut items,
                Request {
                    outbound_filter: Some(&blocked),
                    ..Request::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            (out.changed, last_text(&items)),
            (false, "继续 13800138000")
        );
        assert_eq!(mock.calls().len(), 0);

        let strict = TranslationConfig {
            on_failure: OnFailure::Reject,
            ..enabled()
        };
        engine.configure(strict, Some(Secret::Environment("mock".to_owned())));
        let mut items = msg("继续 13800138000");
        let failure = engine
            .translate(
                &mut items,
                Request {
                    outbound_filter: Some(&blocked),
                    ..Request::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(failure.error.code, "translation_redaction_blocked");
        assert_eq!(mock.calls().len(), 0);
        assert_eq!(last_text(&items), "继续 13800138000");
    }

    #[tokio::test(start_paused = true)]
    async fn the_redaction_boundary_sees_each_blocks_original_not_the_masked_join() {
        let saw = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = std::sync::Arc::clone(&saw);
        let filter = move |text: &str| {
            seen.lock().unwrap().push(text.to_owned());
            text.contains("zhangsan@")
        };
        let mock = Mock::new(|_, _| Step::Ok("Continue"));
        let engine = Arc::new(Engine::new(mock.clone(), Validator::default()));
        engine.configure(
            TranslationConfig {
                on_failure: OnFailure::Reject,
                ..enabled()
            },
            Some(Secret::Environment("mock".to_owned())),
        );
        let mut items = [FlatItem::user_text(0, "继续 zhangsan@公司域名 改一下")];
        let failure = engine
            .translate(
                &mut items,
                Request {
                    outbound_filter: Some(&filter),
                    ..Request::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(failure.error.code, "translation_redaction_blocked");
        assert_eq!(mock.calls().len(), 0);
        assert_eq!(
            *saw.lock().unwrap(),
            vec!["继续 zhangsan@公司域名 改一下".to_owned()]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_gateway_deadline_ends_a_stalled_attempt_in_the_fixed_mode() {
        let config = TranslationConfig {
            timeout_ms: 30_000,
            ..enabled()
        };
        let s = service(
            config,
            Some("mock"),
            vec![Step::Stall, Step::Ok("Continue")],
        );
        let mut items = msg("继续");
        let began = now_ms();
        let out = s
            .engine
            .translate(
                &mut items,
                Request {
                    deadline_ms: Some(began + 300.0),
                    received_at_ms: Some(began - 700.0),
                    ..Request::default()
                },
            )
            .await
            .unwrap();
        let meta = out.meta.as_ref().unwrap();
        assert_eq!(
            (meta.status, meta.code, last_text(&items)),
            ("degraded", Some("translation_timeout"), "继续")
        );
        assert_eq!(meta.attempts.load(Ordering::Relaxed), 1);
        assert_eq!(s.mock.calls().len(), 1);
        assert_eq!(stat(&s.engine, "degraded"), 1);

        let strict = TranslationConfig {
            timeout_ms: 30_000,
            on_failure: OnFailure::Reject,
            ..enabled()
        };
        let s = service(strict, Some("mock"), vec![Step::Stall]);
        let mut items = msg("继续");
        let began = now_ms();
        let out = s
            .engine
            .translate(
                &mut items,
                Request {
                    deadline_ms: Some(began + 300.0),
                    ..Request::default()
                },
            )
            .await;
        assert_eq!(out.unwrap_err().error.code, "translation_timeout");
        assert_eq!(last_text(&items), "继续");
        let s = service(
            TranslationConfig {
                timeout_ms: 30_000,
                ..enabled()
            },
            Some("mock"),
            vec![Step::Ok("Continue"), Step::Stall],
        );
        let expired = || Request {
            deadline_ms: Some(now_ms() - 1_000.0),
            ..Request::default()
        };
        let mut items = msg("继续");
        s.engine.translate(&mut items, expired()).await.unwrap();
        assert_eq!(last_text(&items), "Continue");
        let mut items = msg("停止");
        let out = s.engine.translate(&mut items, expired()).await.unwrap();
        assert_eq!(
            (out.meta.as_ref().unwrap().status, last_text(&items)),
            ("degraded", "停止")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn credentials_alone_do_not_opt_in_and_disabling_restores_passthrough() {
        for stored in [
            None,
            Some(json!({})),
            Some(json!({"enabled": false})),
            Some(json!({"enabled": "false"})),
            Some(json!({"enabled": 1})),
        ] {
            let s = service(
                TranslationConfig::default(),
                Some("test-fixture"),
                vec![Step::Ok("Continue")],
            );
            s.engine.configure(
                TranslationConfig::from_stored(stored.as_ref()),
                Some(Secret::Environment("test-fixture".to_owned())),
            );
            let (out, text) = translate(&s.engine, "继续").await;
            assert!(out.unwrap().meta.is_none(), "{stored:?}");
            assert_eq!(text, "继续");
            s.engine.configure(
                TranslationConfig {
                    enabled: true,
                    ..TranslationConfig::default()
                },
                Some(Secret::Environment("test-fixture".to_owned())),
            );
            assert_eq!(translate(&s.engine, "继续").await.1, "Continue");
            s.engine.configure(TranslationConfig::default(), None);
            assert_eq!(translate(&s.engine, "继续").await.1, "继续");
            assert_eq!(s.mock.calls().len(), 1, "{stored:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn script_conversion_needs_no_key_and_no_network() {
        let config = TranslationConfig {
            mode: Mode::S2t,
            ..enabled()
        };
        let s = service(config, None, vec![]);
        let protected = " 『软件』 ‘信息’ “内存” 「运行时」 `实例` https://example.org/软件 [x](软件)\n~~~\n软件\n~~~";
        let mut items = msg(&format!("软件信息内存运行时抽象类实例{protected}"));
        let out = run(&s.engine, &mut items).await.unwrap();
        let meta = out.meta.unwrap();
        assert_eq!(
            last_text(&items),
            format!("軟體資訊記憶體執行階段抽象類別實例{protected}")
        );
        assert_eq!((meta.status, meta.provider), ("translated", "opencc"));
        assert!(meta.model.is_none());

        let preview = s
            .engine
            .preview(&json!({"text": "运行时错误"}), &|_: &str| false)
            .await
            .unwrap();
        assert_eq!(
            preview,
            Preview {
                text: "執行階段錯誤".to_owned(),
                skipped: false
            }
        );
        s.engine.configure(
            TranslationConfig {
                mode: Mode::T2s,
                ..s.engine.settings().config.clone()
            },
            None,
        );
        assert_eq!(
            s.engine
                .preview(&json!({"text": "工作階段與協定"}), &|_: &str| false)
                .await
                .unwrap()
                .text,
            "会话与协议"
        );
        assert_eq!(stat(&s.engine, "input_tokens"), 0);
        assert!(s.mock.calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_exhausted_budget_forwards_the_original() {
        let config = TranslationConfig {
            adaptive_prompt: true,
            split_prompt: true,
            ..enabled()
        };
        let s = service_with(
            config,
            Some("offline"),
            Validator::Shadow,
            move |call, _| match call {
                0 => Step::Delayed {
                    ms: 200,
                    content: string::w("Hello"),
                    finish: Some("stop"),
                },
                _ => Step::Stall,
            },
        );
        let mut items = msg("你好");
        let began = now_ms();
        let out = s
            .engine
            .translate(
                &mut items,
                Request {
                    deadline_ms: Some(began + 15_020.0),
                    ..Request::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(out.meta.as_ref().unwrap().status, "degraded");
        assert_eq!(last_text(&items), "你好");
        assert!(s.mock.calls().len() <= 1);
    }

    #[tokio::test(start_paused = true)]
    async fn pieces_are_atomic_keep_their_spacing_and_never_leak_a_partial_result() {
        let input = format!("{} 不要删除 37。", "检查。".repeat(1600));
        let expected = format!("{}Do not delete 37.", "Check. ".repeat(1600));
        for fail in [false, true] {
            let config = TranslationConfig {
                adaptive_prompt: true,
                split_prompt: true,
                ..enabled()
            };
            let s = service_with(
                config,
                Some("offline"),
                Validator::Shadow,
                move |call, body| Step::Delayed {
                    ms: if call == 0 { 20 } else { 0 },
                    content: string::w(
                        &string::lossy(&body.text)
                            .replace("检查。", "Check. ")
                            .replace(" 不要删除 37。", "Do not delete 37."),
                    ),
                    finish: Some(if fail && call == 1 { "length" } else { "stop" }),
                },
            );
            let mut items = msg(&input);
            let out = run(&s.engine, &mut items).await.unwrap();
            let meta = out.meta.unwrap();
            assert_eq!(s.mock.calls().len(), 2);
            assert_eq!(meta.parts.load(Ordering::Relaxed), 2);
            assert_eq!(meta.status, if fail { "degraded" } else { "translated" });
            assert_eq!(
                last_text(&items),
                if fail {
                    input.as_str()
                } else {
                    expected.as_str()
                }
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unsplittable_text_and_the_hard_limit_never_reach_the_provider() {
        let config = TranslationConfig {
            adaptive_prompt: true,
            split_prompt: true,
            ..enabled()
        };
        let s = service_with(config, Some("offline"), Validator::Shadow, |_, _| {
            Step::Ok("Incomplete")
        });
        for n in [64_001, 256_001] {
            let text = "查".repeat(n);
            let mut items = msg(&text);
            let out = run(&s.engine, &mut items).await.unwrap();
            let meta = out.meta.unwrap();
            assert_eq!(meta.status, "degraded", "{n}");
            assert_eq!(meta.reason, Some("translation_input_too_large"), "{n}");
            assert_eq!(last_text(&items), text);
        }
        assert!(s.mock.calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_preview_uses_the_patched_settings_and_the_key_of_the_patch() {
        let s = service(
            TranslationConfig::default(),
            None,
            vec![Step::Ok("Continue")],
        );
        assert_eq!(
            s.engine
                .preview(
                    &json!({"action": "connect", "api_key": "fixture-secret"}),
                    &|_: &str| false
                )
                .await
                .unwrap(),
            Preview {
                text: "Continue".to_owned(),
                skipped: false
            }
        );
        assert_eq!(s.mock.calls()[0].key, "fixture-secret");
        assert!(!s.engine.settings().config.enabled);
        assert_eq!(
            s.engine
                .preview(
                    &json!({"action": "preview", "text": "Continue"}),
                    &|_: &str| false
                )
                .await
                .unwrap(),
            Preview {
                text: "Continue".to_owned(),
                skipped: true
            }
        );
        assert_eq!(
            s.engine
                .preview(&json!({"action": "preview", "text": " "}), &|_: &str| false)
                .await
                .unwrap_err()
                .code,
            "translation_bad_input"
        );
        assert_eq!(
            s.engine
                .preview(
                    &json!({"action": "preview", "text": "继续", "model": "gpt-4"}),
                    &|_: &str| false
                )
                .await
                .unwrap_err()
                .code,
            "translation_bad_config"
        );
        assert_eq!(s.mock.calls().len(), 1);
        let public = s.engine.public_config();
        assert_eq!(
            (public["has_key"].clone(), public["key_source"].clone()),
            (json!(false), json!("none"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_preview_of_an_unstyled_rewrite_reports_it_as_skipped() {
        let s = service(
            TranslationConfig {
                mode: Mode::ZhZh,
                ..enabled()
            },
            None,
            Vec::new(),
        );
        assert_eq!(
            s.engine
                .preview(
                    &json!({"action": "preview", "text": "打开空调"}),
                    &|_: &str| false
                )
                .await
                .unwrap(),
            Preview {
                text: "打开空调".to_owned(),
                skipped: true
            }
        );
        assert!(s.mock.calls().is_empty());
    }

    #[test]
    fn the_number_validator_follows_the_mode_and_the_environment_setting() {
        let engine = Engine::new(Mock::scripted([]), Validator::V2);
        assert_eq!(engine.validator_for(Mode::ZhEn), Validator::V2);
        assert_eq!(engine.validator_for(Mode::EnZh), Validator::Shadow);
        assert_eq!(engine.validator_for(Mode::S2t), Validator::Legacy);
        let engine = Engine::new(Mock::scripted([]), Validator::Legacy);
        assert_eq!(engine.validator_for(Mode::ZhEn), Validator::Legacy);
    }
}
