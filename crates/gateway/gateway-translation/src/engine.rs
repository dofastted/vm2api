//! The request state machine, the statistics and the failure policy. Ported from upstream PR #4058
//! `translate.mjs` (`createTranslation`, `translate`, `convert`, `preview`, `publicConfig`).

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
    MAX_ATTEMPT_MS, Mode, OnFailure, StoredConfig, TranslationConfig, apply_patch,
};
use crate::error::TranslationError;
use crate::memory::{self, Memory, SentStore, Slot};
use crate::prompt::{
    Current, Numbers, Options, Prepared, Restored, Skip, Validator, last_run, prepare,
    prepare_except,
};
use crate::provider::{self, Call, Transport};
use crate::script::{self, Script};

/// The provider key of the deployment, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Secret {
    /// `DEEPSEEK_API_KEY`.
    Environment(String),
    /// Saved from the panel and decrypted at load.
    Database(String),
    /// Saved from the panel but impossible to decrypt: the database secret is missing or was
    /// changed. An operator fault, never silently replaced by another key.
    Locked,
}

/// What one translation consumed and concluded. Kept with the request log and added to the panel
/// statistics. The counters are atomic: the pieces of a split prompt are requested in parallel.
#[derive(Debug)]
pub struct Meta {
    pub mode: Mode,
    /// `"opencc"` for a script conversion, `"deepseek"` otherwise.
    pub provider: &'static str,
    pub model: Option<String>,
    pub validator: Validator,
    /// `pending`, the name of a [`Skip`], `translated`, `degraded` or `failed`.
    pub status: &'static str,
    pub code: Option<&'static str>,
    pub reason: Option<&'static str>,
    /// Requests the prompt was split into.
    pub parts: AtomicU32,
    pub tier: Option<&'static str>,
    pub budget_ms: Option<u64>,
    /// Written once, when the translation ends.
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

    /// The fields the request log keeps.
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

/// The configuration in force and the key it runs with. Replaced whole on every change, so a
/// request reads one consistent pair.
#[derive(Clone, Default)]
pub struct Settings {
    pub config: TranslationConfig,
    pub secret: Option<Secret>,
    /// The stored settings could not be re-read when they had to be (a promotion whose
    /// database read failed). Not the administrator's switch: a stale deployment still
    /// honours its last-known `on_failure` — `forward` sends the original text to Claude,
    /// `reject` answers 503 — but nothing goes to the translation provider until a reload
    /// succeeds. Cleared by the next `configure` (review 4.1).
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
    /// `getKey(c)`: the stored key, else the environment's. A stored key that cannot be opened is
    /// an operator fault, whoever asks: a request or a test from the panel.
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

/// Counters since the process started.
#[derive(Debug, Default)]
struct Stats {
    translated: AtomicU64,
    projected: AtomicU64,
    no_input: AtomicU64,
    tool_result: AtomicU64,
    english: AtomicU64,
    unchanged: AtomicU64,
    /// Blocks of earlier requests sent again in their translation.
    recalled: AtomicU64,
    failed: AtomicU64,
    degraded: AtomicU64,
    retries: AtomicU64,
    input_tokens: AtomicU64,
    output_tokens: AtomicU64,
    /// `f64` bits.
    cost: AtomicU64,
    errors: Mutex<BTreeMap<&'static str, u64>>,
    /// The last 1000 durations in milliseconds.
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

    /// `average_ms` and `p95_ms` over the kept latencies.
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

/// What the gateway knows about the request being translated.
#[derive(Default)]
pub struct Request<'a> {
    /// Cancelled when the client goes away or the gateway's own deadline passes.
    pub cancel: Option<&'a Cancel>,
    /// Absolute end of the gateway's time for this request, on the clock of [`now_ms`].
    pub deadline_ms: Option<f64>,
    /// When the gateway received the request, on the same clock.
    pub received_at_ms: Option<f64>,
    /// Only the Anthropic protocol carries typed `AskUserQuestion` answers.
    pub answers: bool,
    /// Opaque internal ID of the inbound API key. Never the presented credential.
    pub api_key_id: Option<&'a str>,
    /// ID of the slot, and so of the Claude account, that serves the attempt.
    pub account_id: Option<&'a str>,
    /// The slot's data boundary, set when its native redaction is on: answers `true` when
    /// `text` carries content the deployment's redactor would mask. What it rejects is not
    /// sent to the provider — the failure policy then decides between forwarding the
    /// original prompt and rejecting the request. Borrowed for the duration of the call,
    /// like `cancel`.
    pub outbound_filter: Option<OutboundFilter<'a>>,
    /// The same boundary in an owned form, for the reply side: the response outlives this
    /// call (the stream task keeps the handle), so the borrowed filter cannot cross.
    /// `None` keeps the reply translation unbounded — same as a deployment whose
    /// redaction is off.
    pub reply_filter: Option<OwnedFilter>,
}

/// The redaction boundary a cloud provider request is shown to before it leaves.
pub type OutboundFilter<'a> = &'a (dyn Fn(&str) -> bool + Send + Sync);

/// The owned form of the same boundary for anything that outlives the call (the reply side's
/// stream task keeps its handle). Shared by the prompt and the reply translation.
pub type OwnedFilter = std::sync::Arc<dyn for<'x> Fn(&'x str) -> bool + Send + Sync>;

/// A request after the plugin looked at it.
#[derive(Debug)]
pub struct Outcome {
    /// `None` when the plugin is disabled.
    pub meta: Option<Meta>,
    /// Whether the request was rewritten: false when the turn needed no translation or the
    /// translation degraded into forwarding the original.
    pub changed: bool,
    /// The reply-side translator of this request, when the settings promise one: the response
    /// path appends each block's Chinese as a verified segment (#4058's `replyTranslator`).
    /// `None` keeps the response untouched.
    pub reply: Option<Arc<ReplyHandle>>,
}

/// The reply side of one request (`replyTranslator`): the settings and key frozen at request
/// time, a per-request attempt budget, and the echo block of the translated prompt. A settings
/// change while Claude is generating cannot opt an in-flight request into cloud use — or out
/// of it.
pub struct ReplyHandle {
    transport: Arc<dyn Transport>,
    validator: Validator,
    settings: Arc<Settings>,
    /// `reverse[c.mode]`: the direction a reply is translated in.
    mode: Mode,
    /// #4058's `english_fallback`: a script-only mode first translates English to Simplified
    /// Chinese, then converts.
    english_fallback: bool,
    /// The echo block of the translated prompt (`echoText(before, after)`); empty when the
    /// prompt was not rewritten.
    echo: String,
    /// `remaining = 8`: attempts budgeted per request; the first failure stops the whole
    /// response-side translation.
    remaining: AtomicUsize,
    /// Milliseconds this request has waited for reply translations. Retries and blocks add up
    /// while the slot is held, so the whole request gets [`MAX_ATTEMPT_MS`].
    spent_ms: AtomicU64,
    /// The slot's data boundary for the reply direction too: a block the deployment's
    /// redactor would mask is not sent to the provider (#4058 judges replies with the same
    /// rule as prompts). The block then passes through untranslated.
    redaction: Option<OwnedFilter>,
    /// Counters shared with the engine (`replies`, `reply_fallbacks`, token accounting).
    stats: Arc<ReplyStats>,
}

/// The reply-side counters an [`Engine`] keeps; shared with its [`ReplyHandle`]s.
#[derive(Debug, Default)]
pub struct ReplyStats {
    replies: AtomicU64,
    fallbacks: AtomicU64,
    input_tokens: AtomicU64,
    output_tokens: AtomicU64,
    /// `f64` bits.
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
    /// 与本轮翻译方向共用同一份设置快照。
    pub fn final_only(&self) -> bool {
        self.settings.config.final_only
    }

    /// The echo block to inject ahead of the first upstream block; empty when there is none.
    pub fn echo(&self) -> &str {
        &self.echo
    }

    /// The translating half of #4058's `suffix(reply, text)`: the Chinese of one block, or an
    /// empty string when the block passes through unchanged (empty, oversized, cancelled,
    /// provider failure, or a translation that came back empty or equal).
    pub async fn translate_block(&self, text: &str, cancel: &Cancel) -> String {
        const MAX_BLOCK: usize = 512 * 1024;
        if text.is_empty() || text.len() >= MAX_BLOCK || cancel.is_cancelled() {
            return String::new();
        }
        let Some(translated) = self.translate(text, cancel).await else {
            return String::new();
        };
        // #4058's `suffix`: `trim` judges emptiness only — the segment carries the
        // translation as it came back, not a trimmed copy.
        if translated.trim().is_empty() || translated == text {
            return String::new();
        }
        translated
    }

    /// The sealing half of `suffix`: the digest of `shown`, the English as the client stores
    /// it, binds the segment to the text it follows.
    pub fn segment(&self, shown: &str, translated: &str) -> String {
        string::lossy(&crate::annotation::segment(
            crate::annotation::SegmentKind::Zh,
            &string::w(translated),
            &string::w(&crate::annotation::digest(&string::w(shown))),
        ))
    }

    /// `reply(text, signal)`: the translation of one reply block, or `None` when it must pass
    /// through unchanged (no attempts left, cancelled, or the provider failed — #4058 never
    /// retries Claude or loses a tool call because translation was unavailable). A failure
    /// spends the whole remaining budget: `remaining = 0`.
    pub async fn translate(&self, text: &str, cancel: &Cancel) -> Option<String> {
        if text.is_empty() || cancel.is_cancelled() {
            return None;
        }
        // The slot's data boundary crosses into the provider call below (`prepare` checks
        // the candidate through it, like the prompt side).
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
        // Dropping the attempt on timeout aborts its provider request.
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
                // A skipped block (nothing to translate) spends no attempt: the tool loop
                // keeps its budget for the blocks that need it.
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
                // The upstream answer is already committed; no more attempts this request.
                self.remaining.store(0, Ordering::Relaxed);
                None
            }
        }
    }
}

/// One reply block through the provider: #4058's `replyTranslator` inner closure — a
/// single-message body, the reverse direction, quoted spans translatable (`reply: true`), and
/// the script conversion after an `en-zh` translation. Unlike the prompt side there is no
/// adaptive budget: each attempt gets the fixed `timeout_ms`, and the caller stops after the
/// first failure.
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
    // `const message = (text) => ({ messages: [{ role: 'user', content: text }] })`
    let one = vec![FlatItem::user_text(0, text)];
    // A script-only mode with `english_fallback` first translates English to Simplified
    // Chinese (`preparePrompt(body, undefined, { mode: 'en-zh', reply: true })`); if that
    // wants no translation, the plain script conversion runs.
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
        // #4058's `convert`: an `en-zh` reply (also the `english_fallback` path) gets the
        // script conversion the settings ask for on top of the translation.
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
    // A single-message body has exactly one slot; the restored text is the translation.
    let translated = string::lossy(&restored.texts[0].1);
    // `account(c, meta, start)`: the reply side keeps its own counters.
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

/// A translation that failed closed under the `reject` policy: the gateway answers 503.
#[derive(Debug)]
pub struct Failure {
    pub error: TranslationError,
    pub meta: Box<Meta>,
}

/// The answer of a panel preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub text: String,
    /// The text needs no translation in that direction.
    pub skipped: bool,
}

/// The options object of #4058's `convert(prompt, c, mode, meta, { … })`.
struct Convert {
    /// A key that overrides the configured one (a panel preview).
    key: Option<String>,
    /// Adaptive mode: the clock every attempt and retry is charged to.
    budget: Option<Mutex<Budget>>,
    /// Split a long prompt into sentences.
    split: bool,
    /// Target script of the extra conversion after an `en-zh` translation.
    script: Script,
    /// The subject of the provider request: the assistant reply instead of the prompt.
    reply: bool,
}

fn cancelled() -> TranslationError {
    TranslationError::new("translation_cancelled")
}

/// Time for the history of a conversation that moved to this account.
const CARRY_OVER_MS: f64 = 30_000.0;
const CARRY_OVER_PARALLEL: usize = 8;

/// One translation service per gateway. Shared by the data plane and the panel; the panel swaps
/// [`Settings`] and the data plane reads them.
pub struct Engine {
    transport: Arc<dyn Transport>,
    settings: RwLock<Arc<Settings>>,
    /// How strictly every translation checks numbers (`VM2API_TRANSLATION_VALIDATOR`).
    validator: Validator,
    stats: Stats,
    memory: Memory,
    /// The reply-side counters, shared with the [`ReplyHandle`]s handed to responses.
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

    /// Keep what was sent beyond this process.
    pub fn attach_store(&self, store: Arc<dyn SentStore>) {
        self.memory.attach(store);
    }

    /// Load or change the configuration; takes effect for the next request. Clears any
    /// stale mark: this is a settings state the deployment vouches for.
    pub fn configure(&self, config: TranslationConfig, secret: Option<Secret>) {
        *self.settings.write() = Arc::new(Settings {
            config,
            secret,
            stale: false,
        });
    }

    /// The stored settings could not be re-read when they had to be (a promotion). The
    /// last-known settings stay — `on_failure` included — but nothing goes to the provider
    /// until a reload succeeds (review 4.1). Distinct from `enabled: false`: a stale
    /// deployment has not been switched off by its administrator.
    pub fn mark_stale(&self) {
        let mut settings = self.settings.write();
        if !settings.stale {
            *settings = Arc::new(Settings {
                stale: true,
                ..(**settings).clone()
            });
        }
    }

    /// Whether requests are translated at all. The data plane asks this before it touches a request.
    pub fn enabled(&self) -> bool {
        self.settings.read().config.enabled
    }

    pub fn settings(&self) -> Arc<Settings> {
        self.settings.read().clone()
    }

    /// `publicConfig()`: the settings with the key reduced to where it comes from.
    pub fn public_config(&self) -> Value {
        let settings = self.settings();
        let mut out = serde_json::to_value(&settings.config).unwrap_or_else(|_| json!({}));
        if let Some(obj) = out.as_object_mut() {
            obj.insert("has_key".into(), json!(settings.secret.is_some()));
            obj.insert("key_source".into(), json!(settings.key_source()));
            // A stored key the deployment can no longer open. Every cloud request then fails closed,
            // so the panel has to say it here.
            obj.insert(
                "key_locked".into(),
                json!(matches!(settings.secret, Some(Secret::Locked))),
            );
        }
        out
    }

    /// The counters since the process started, as the panel lists them.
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
        // 在还原历史之前保留用户实际输入，避免工具轮和重试丢失原语言。
        let echo_before = (config.translate_replies && mode == Mode::ZhEn).then(|| items.to_vec());
        // 先去掉展示段，确保历史缓存用原始助理回复定位，不把译文当上下文。
        let mut projected = false;
        if let Some((next, segments, _)) = crate::annotation::project(items)
            && next.len() == items.len()
        {
            self.stats.projected.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(segments, "[plugin:claude-translation] projected transcript");
            for (item, rewritten) in items.iter_mut().zip(next) {
                if item.role == gateway_ir::FlatRole::Assistant || mode == Mode::ZhEn {
                    projected |= item.block != rewritten.block;
                    item.block = rewritten.block;
                }
            }
        }
        // History first: the turns this gateway translated go out again as they were sent. The
        // current turn may be among them (a client retry, or a side request of the same turn).
        let slots = memory::slots(items, mode);
        let done = self.memory.recall(items, &slots).await;
        let mut recalled = projected || !done.is_empty();
        let turn = last_run(items).map_or(0, |run| run.start);
        self.stats
            .recalled
            .fetch_add(done.len() as u64, Ordering::Relaxed);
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
        // Before the turn is rewritten: the address is that of the text as typed.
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
                    // The slot's redaction boundary: `prepare` checks each candidate block's
                    // pre-mask original; a hit stops the turn (`on_failure` then decides
                    // between forwarding the original and rejecting the request).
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
            // `getKey(c)` raises `translation_key_locked` for a stored key that cannot be opened.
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
            // The gateway's deadline ends the translation whatever the mode. The adaptive budget
            // stops before it; a fixed attempt only watches `timeout_ms` and could run past it.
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
            // What is about to change, to be recorded as sent.
            let before: Vec<(&Slot, String)> = slots
                .iter()
                .filter(|slot| slot.item >= turn && !done.contains(&slot.item))
                .filter_map(|slot| Some((slot, memory::body(&items[slot.item])?.to_owned())))
                .collect();
            restored.apply(items);
            let sent = before
                .into_iter()
                .filter_map(|(slot, before)| {
                    let now = memory::body(&items[slot.item])?;
                    (now != before).then(|| (slot.key.clone(), now.to_owned()))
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
                    // Claude reads the original language, so the prompt goes out as typed.
                    meta.status = "degraded";
                    tracing::warn!(
                        code = error.code,
                        reason = error.reason,
                        "[plugin:claude-translation] turn sent as typed"
                    );
                    self.stats.degraded.fetch_add(1, Ordering::Relaxed);
                    self.account(&config, &meta, start);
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
        // 只看本轮是否翻译或命中缓存；仅历史被改写不能为英文新问题开启回复翻译。
        let human_foreign = echo_before
            .as_deref()
            .is_some_and(crate::annotation::last_prompt_foreign);
        if config.translate_replies
            && mode != Mode::EnZh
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
            // The slot's data boundary the request was judged through, in its owned form:
            // the reply direction honours it too, and the handle outlives this call.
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

    /// Translate the turns an account with another direction was sent, once: from the next request
    /// on they are recalled. A turn that cannot be translated is recorded as typed, or the prompt
    /// cache would be rebuilt from it on every request that tries again.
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
                // The run the block stands in, as if it were the current turn, without its other
                // blocks.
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
                sent.push((slot.key.clone(), text.to_owned()));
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

    /// `validator === 'legacy' || local(mode) ? 'legacy' : selected && mode === 'zh-en' ? 'v2' : 'shadow'`
    fn validator_for(&self, mode: Mode) -> Validator {
        if self.validator == Validator::Legacy || mode.is_local() {
            Validator::Legacy
        } else if self.validator == Validator::V2 && mode == Mode::ZhEn {
            Validator::V2
        } else {
            Validator::Shadow
        }
    }

    /// `convert`: one prompt through the provider (or the script converter) and back through
    /// `restore`, which checks the answer before anything is written.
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
                provider::translate_pieces(&parts, budget, cancel, |text, stop| {
                    // Owned by the piece: at most three pieces, so a short key copy is nothing.
                    let key = key.clone();
                    async move {
                        let key = key.as_deref().unwrap_or_default();
                        provider::request(
                            transport,
                            Call {
                                mode,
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

    /// `preview(patch)`: translate one text with the settings of `patch` applied, storing nothing.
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
        let items = [FlatItem::user_text(0, text)];
        let prepared = match prepare(
            &items,
            &Options {
                mode,
                answers: false,
                split: false,
                // A panel test text is the admin's own, but it leaves for the same provider
                // a real request would: the deployment's redaction boundary applies here too
                // (review 2.5). A hit fails the preview with `translation_redaction_blocked`.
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
        // The preview keeps the stored key and checks numbers like the gateway did before the
        // quantity comparison existed.
        let settings = Arc::new(Settings {
            config: config.clone(),
            secret: settings.secret.clone(),
            // A preview runs on the panel's own text against the stored settings; stale
            // never applies here (the reload loop is the data plane's concern).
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

    /// `account(c, meta, start)`: charge one finished translation to the statistics. Returns the
    /// duration it recorded.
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

    /// `createTranslation(repo, { envKey, fetchImpl })` over a scripted transport.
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

    /// Translate one message and return `(status, last text)`.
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

        // The same turn again: no second provider call, the same bytes.
        let mut items = talk(&["检查日志"]);
        assert!(run(&first.engine, &mut items).await.unwrap().changed);
        assert_eq!(last_text(&items), "Check the logs");
        assert_eq!(first.mock.calls().len(), 1);

        // Another process, one turn later.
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
        // The first turn degrades; an equal prompt later in the conversation is translated.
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
        // `你好` is the same in both scripts, and still has to be translated later.
        assert_eq!(on(&s, "tw", &["你好"]).await.unwrap(), ["你好"]);
        let two = ["你好", "One.", "检查日志"];
        assert_eq!(on(&s, "tw", &two).await.unwrap()[2], "檢查日誌");
        assert_eq!(s.mock.calls().len(), 0);

        let three = ["你好", "One.", "检查日志", "Two.", "停止"];
        let english = ["Hello", "One.", "Check logs", "Two.", "Stop"];
        assert_eq!(on(&s, "us", &three).await.unwrap(), english);
        assert_eq!(on(&s, "us", &three).await.unwrap(), english);
        assert_eq!(s.mock.calls().len(), 3);
        // And back: the first account gets its own text again.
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
            // Not tried again: the prompt cache now holds it as typed.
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
        // #4058 "retry only transient failures; never forward credentials in diagnostics".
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
        // Only a successful response reports usage.
        assert_eq!(
            (
                meta.input_tokens.load(Ordering::Relaxed),
                meta.output_tokens.load(Ordering::Relaxed)
            ),
            (6, 2)
        );

        // A long retry-after cannot consume the response margin of a budget.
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
        // #4058 "forward policy sends the original prompt on degradation; operator faults stay
        // closed".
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
        // Credentials alone never opt in; a key that is missing or locked is an operator fault.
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
        // #4058 "5xx remains closed after configured retries and cancellation aborts a pending
        // translation".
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
        // #4058 "cancelled requests stop before calling DeepSeek; a stalled attempt is retried once
        // before timing out" and "a stall on the first attempt recovers on the retry with a fresh
        // deadline".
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
        // Review point 1: text the deployment's redactor would mask is never sent to the
        // provider; the failure policy then decides between forwarding and rejecting.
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
        // `on_failure = forward`: nothing left, the original text goes to Claude unchanged.
        assert_eq!(
            (out.changed, last_text(&items)),
            (false, "继续 13800138000")
        );
        assert_eq!(mock.calls().len(), 0);

        // `on_failure = reject`: the request is answered, not forwarded.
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
        // Review 2.1: a protected span can swallow part of an email or key during masking; the
        // boundary therefore checks the pre-mask original of each candidate block, never the
        // assembled `prepared.text`. Here the filter models the deployed redactor noticing the
        // email — the masked join would not.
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
        // The boundary judged the block's original text, before any masking.
        assert_eq!(
            *saw.lock().unwrap(),
            vec!["继续 zhangsan@公司域名 改一下".to_owned()]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_gateway_deadline_ends_a_stalled_attempt_in_the_fixed_mode() {
        // Not in #4058, whose caller owned the clock: here the request brings its deadline, and
        // the fixed mode has to honour it as the adaptive one does.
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
        // Only the deadline can have ended the attempt, 30 s before its own timeout.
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
        // A deadline that already passed lets a ready answer through and stops a stalled one.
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
        // Another prompt: the first one would be answered from what was sent before.
        let mut items = msg("停止");
        let out = s.engine.translate(&mut items, expired()).await.unwrap();
        assert_eq!(
            (out.meta.as_ref().unwrap().status, last_text(&items)),
            ("degraded", "停止")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn credentials_alone_do_not_opt_in_and_disabling_restores_passthrough() {
        // #4058 "fresh install, upgrade and configured key do not opt in; disabling restores
        // exact passthrough".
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
        // #4058 "script conversion uses the pinned IT vocabulary in both directions, without
        // credentials or network".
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
        // #4058 "exhausted budget uses the original, caller cancellation never forwards".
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
        // #4058 "out-of-order chunks are atomic, preserve literal spacing and never leak a partial
        // result".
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
        // #4058 "unsplittable text and hard limit never reach translator".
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
        // "connect" checks the key against DeepSeek without changing any setting.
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
        // The panel sees where the key comes from, never the key.
        let public = s.engine.public_config();
        assert_eq!(
            (public["has_key"].clone(), public["key_source"].clone()),
            (json!(false), json!("none"))
        );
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
