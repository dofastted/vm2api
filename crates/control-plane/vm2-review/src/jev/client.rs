//! The judge client: jev-intercept.mjs:1357 `classifyJev` with its targets and key rotation
//! (:1280-1314 `jevKeyId`, `splitKeyLine`, `jevTargets`, `rearmJevKeys`, `keyCursor` /
//! `shadowKeyCursor`), pauses on 401 (until resumed) and 429/529 (timed cooldown, Node 2.0.205),
//! host-level errors (`skipUrl`, key kept), the unavailable verdict, usage records per attempt
//! (jev-usage.mjs) and the failure watch (jev-failure-alert.mjs).
//!
//! Built on [`super::cache`] (single flight + pass/block TTLs, DIFFERENCES D2) and
//! [`super::health`] (per-key statistics and the paused-key map, D3). The paused-key map is Node's:
//! process-wide, shared by both lanes, written only by the authoritative lane, kept across config
//! changes. A 429/529 cooldown expires or ends on success. A 401 pause requires a panel resume,
//! a passing probe, or re-adding the target in a key edit.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;
use vm2_jscompat::json::{self, Object, Value};
use vm2_jscompat::number::number_to_string;
use vm2_jscompat::string::{JsString, lossy, utf8, w};

use super::alert::FailureWatch;
use super::builtins::JevBuiltins;
use super::cache::{CacheConfig, KeyDigest, LaneCaches, Source, Storage, VerdictCache};
pub use super::config::split_key_line;
use super::config::{
    JevConfig, POLICY_NOUL_BAND, SAFE_JEV_DEFAULT_BASE_URL, SAFE_JEV_DEFAULT_MODEL,
    SAFE_JEV_MAX_QUESTIONS, SAFE_JEV_PROVIDER, decision_url, is_safe_jev_url,
    is_safe_jev_verdict_url, provider_profiles_from_normalized, questions_for, questions_value,
    target_matches_provider,
};
use super::fallback::{JevFallbackConfig, run_openai_fallback};
use super::health::{ErrorClass, JudgeHealth, JudgeTarget};
use super::safe_jev_feedback::SafeJevFeedbackService;
use super::usage::{
    AttemptUsage, JevUsageSink, UsageRecorder, is_official_typesafe_url, jev_key_fingerprint,
};
use super::verdict::{Verdict, hits_of, policy_scores, scores_value};
use super::verdict_cache_key;
use crate::document::{
    ACTIVE_REVIEW_MAX_CHARS, ToolIndex, bounded_policy_document, read_policy_document,
    select_active_review,
};
use crate::js::is_true;
use crate::prepare::{PrepareOptions, PreparedText, prepare_intercept_text};
use crate::sensitive::population::{ScanSource, population_egress_scan};

mod recovery;

// ------------------------------------------------------------------------------------- abort

/// A parent `AbortSignal` (`cfg.policy_signal`): once aborted, the call stops at the next check
/// and an in-flight request is dropped.
#[derive(Clone, Default)]
pub struct AbortSignal(Arc<(AtomicBool, Notify)>);

impl AbortSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn abort(&self) {
        self.0.0.store(true, Ordering::SeqCst);
        self.0.1.notify_waiters();
    }

    pub fn is_aborted(&self) -> bool {
        self.0.0.load(Ordering::SeqCst)
    }

    /// Resolves once aborted.
    pub async fn aborted(&self) {
        loop {
            let wait = self.0.1.notified();
            if self.is_aborted() {
                return;
            }
            wait.await;
        }
    }
}

impl std::fmt::Debug for AbortSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AbortSignal({})", self.is_aborted())
    }
}

// ----------------------------------------------------------------------------------- options

/// `cfg.policy_required_tool_indices`.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum RequiredTools {
    /// Absent or falsy.
    #[default]
    Absent,
    List(Vec<ToolIndex>),
    /// A truthy non-array (never sent by the gate; treated as one invalid index).
    Other,
}

/// The `policy_*` fields the gate adds to the config for one call.
#[derive(Clone, Debug, Default)]
pub struct PolicyOptions {
    pub require_tool_evidence: bool,
    pub observation_only: bool,
    pub shadow_fragment: bool,
    pub bounded_review: bool,
    pub require_complete_document: bool,
    pub audit_enabled: bool,
    /// `policy_cache_namespace` (≤ 40 units).
    pub namespace: JsString,
    pub required_tool_indices: RequiredTools,
    /// `policy_full_source_hash` (`None` = undefined).
    pub full_source_hash: Option<Value>,
    /// `policy_max_attempts === 1`.
    pub max_attempts_one: bool,
    pub observation_cache_only: bool,
    pub keep_document: bool,
    /// `policy_request_id` (any value; the usage row keeps it only when label-shaped).
    pub request_id: Option<Value>,
    pub signal: Option<AbortSignal>,
}

impl PolicyOptions {
    /// Read the options from the call's config object exactly like `classifyJev` (:1363-1379).
    pub fn from_cfg(cfg: Option<&Value>) -> Self {
        let get = |k: &str| cfg.and_then(|c| c.get(k));
        let require_tool_evidence = is_true(get("policy_require_tool_evidence"));
        let namespace = match get("policy_cache_namespace") {
            Some(Value::String(s)) => vm2_jscompat::string::slice_head(s, 40).to_vec(),
            _ => Vec::new(),
        };
        let observation_only = match get("policy_observation_only") {
            None | Some(Value::Null) => !namespace.is_empty(),
            Some(v) => v.truthy(),
        };
        let shadow_fragment =
            is_true(get("policy_observation_only")) && is_true(get("policy_shadow_fragment"));
        let require_complete = is_true(get("policy_require_complete_document"));
        let bounded_review = get("policy_review_scope")
            .and_then(Value::as_str)
            .is_some_and(|s| vm2_jscompat::string::eq_str(s, "bounded_context"))
            && !require_complete;
        let required_tool_indices = match get("policy_required_tool_indices") {
            Some(Value::Array(items)) => RequiredTools::List(
                items
                    .iter()
                    .map(|v| match v {
                        Value::Number(n) if n.is_finite() && n.trunc() == *n => {
                            ToolIndex::Int(*n as i64)
                        }
                        _ => ToolIndex::Invalid,
                    })
                    .collect(),
            ),
            Some(v) if v.truthy() => RequiredTools::Other,
            _ => RequiredTools::Absent,
        };
        PolicyOptions {
            require_tool_evidence,
            observation_only,
            shadow_fragment,
            bounded_review,
            require_complete_document: require_complete
                || (require_tool_evidence && !bounded_review),
            audit_enabled: is_true(get("policy_audit_enabled")),
            namespace,
            required_tool_indices,
            full_source_hash: get("policy_full_source_hash").cloned(),
            max_attempts_one: matches!(get("policy_max_attempts"), Some(Value::Number(n)) if *n == 1.0),
            observation_cache_only: is_true(get("policy_observation_cache_only")),
            keep_document: is_true(get("policy_keep_document")),
            request_id: get("policy_request_id").cloned(),
            signal: None,
        }
    }

    fn aborted(&self) -> bool {
        self.signal.as_ref().is_some_and(AbortSignal::is_aborted)
    }

    fn review_scope(&self) -> &'static str {
        if self.bounded_review {
            "bounded_context"
        } else if self.shadow_fragment {
            "shadow_fragment"
        } else if self.require_complete_document {
            "full_context"
        } else {
            "legacy"
        }
    }
}

// ------------------------------------------------------------------------------------ targets

/// One judge target (`{ url, apiKey, id }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub url: JsString,
    pub api_key: JsString,
}

impl Target {
    /// `jevKeyId(url, apiKey)`.
    pub fn id(&self) -> JsString {
        let mut id = self.url.clone();
        id.push(0);
        id.extend_from_slice(&self.api_key);
        id
    }

    pub fn health_target(&self) -> JudgeTarget {
        JudgeTarget {
            url: lossy(&self.url),
            api_key: lossy(&self.api_key),
        }
    }
}

/// `jevTargets(config)`.
pub fn jev_targets(api_keys: &[JsString], base_url: &[u16]) -> Vec<Target> {
    let empty = [JsString::new()];
    let lines: &[JsString] = if api_keys.is_empty() {
        &empty
    } else {
        api_keys
    };
    let mut out = Vec::new();
    for line in lines {
        let (base, key) = split_key_line(line);
        let url = decision_url(if base.is_empty() { base_url } else { &base });
        if url.is_empty() {
            continue;
        }
        out.push(Target { url, api_key: key });
    }
    out
}

pub fn jev_targets_for_provider(
    provider: &str,
    api_keys: &[JsString],
    base_url: &[u16],
) -> Vec<Target> {
    if provider == SAFE_JEV_PROVIDER {
        return Vec::new();
    }
    jev_targets(api_keys, base_url)
        .into_iter()
        .filter(|t| target_matches_provider(provider, &lossy(&t.url)))
        .collect()
}

pub fn jev_targets_for_config(
    config: &JevConfig,
    builtin_safe_jev_key: Option<&str>,
) -> Vec<Target> {
    if config.provider == SAFE_JEV_PROVIDER {
        if !config.safe_jev.has_valid_consent() {
            return Vec::new();
        }
        let Some(key) = builtin_safe_jev_key
            .map(str::trim)
            .filter(|k| !k.is_empty())
        else {
            return Vec::new();
        };
        let url = decision_url(&w(SAFE_JEV_DEFAULT_BASE_URL));
        if url.is_empty() {
            return Vec::new();
        }
        return vec![Target {
            url,
            api_key: w(key),
        }];
    }
    jev_targets_for_provider(config.provider, &config.api_keys, &config.base_url)
}

/// Resolve saved API keys whose target `decision_url` exactly matches `base_url`.
/// When `provider` is `Some(p)` (non-empty), only searches that provider's active config or saved
/// `provider_profiles[p]` entry so providers sharing a default URL (e.g. `laya` and `modernbert`
/// on `http://127.0.0.1:8000`) never cross-read each other's keys. Never returns keys belonging
/// to another host.
pub fn saved_keys_for_base_url(
    normalized: &Value,
    provider: Option<&str>,
    base_url: &str,
) -> Vec<String> {
    let req_provider = provider.map(str::trim).filter(|p| !p.is_empty());
    if req_provider == Some(SAFE_JEV_PROVIDER) || is_safe_jev_url(base_url) {
        return Vec::new();
    }
    let want_decision = decision_url(&w(base_url));
    if want_decision.is_empty() {
        return Vec::new();
    }
    let cfg = JevConfig::from_normalized(normalized);
    let mut keys: Vec<String> = Vec::new();
    let mut collect = |targets: Vec<Target>| {
        for t in targets {
            if t.url == want_decision && !t.api_key.is_empty() {
                let k = lossy(&t.api_key);
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
        }
    };
    if let Some(pid) = req_provider {
        if cfg.provider == pid {
            collect(jev_targets_for_provider(
                cfg.provider,
                &cfg.api_keys,
                &cfg.base_url,
            ));
        } else {
            for (saved_pid, prof) in provider_profiles_from_normalized(normalized) {
                if saved_pid == pid {
                    collect(jev_targets_for_provider(
                        saved_pid,
                        &prof.api_keys,
                        &prof.base_url,
                    ));
                }
            }
        }
        return keys;
    }
    collect(jev_targets_for_provider(
        cfg.provider,
        &cfg.api_keys,
        &cfg.base_url,
    ));
    for (pid, prof) in provider_profiles_from_normalized(normalized) {
        collect(jev_targets_for_provider(
            pid,
            &prof.api_keys,
            &prof.base_url,
        ));
    }
    keys
}

// ------------------------------------------------------------------------------------- clock

/// Wall clock in ms (`Date.now()`); tests inject a manual one.
pub trait MsClock: Send + Sync {
    fn now_ms(&self) -> i64;
}

pub struct SystemClock;

impl MsClock for SystemClock {
    fn now_ms(&self) -> i64 {
        vm2_jscompat::time::now_millis() as i64
    }
}

// ------------------------------------------------------------------------------------ client

/// What one judge call (possibly shared by merged callers) produced.
#[derive(Clone, Debug)]
pub enum Shared {
    /// The judge decided (`Verdict::decided`); cacheable.
    Decided(Verdict),
    /// Deterministic input failure. Never replay it as a safety decision or fail open.
    ReviewIncomplete,
    /// No usable decision: each caller builds `unavailable(its config, detail)`.
    Unavailable { detail: JsString, aborted: bool },
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ClientOptions {
    pub cache: CacheConfig,
    /// population-egress.mjs guard (off since 2026-10-22).
    pub population_guard: bool,
}

struct State {
    key_cursor: AtomicU64,
    shadow_cursor: AtomicU64,
    health: JudgeHealth,
    usage: UsageRecorder,
    clock: Arc<dyn MsClock>,
    transport: Arc<dyn super::http::JudgeTransport>,
}

/// The process-wide judge client (one per vm2d).
pub struct JevClient {
    builtins: Arc<JevBuiltins>,
    caches: LaneCaches<Shared>,
    state: Arc<State>,
    feedback: Arc<SafeJevFeedbackService>,
    recovery: parking_lot::Mutex<Option<recovery::Worker>>,
    opts: ClientOptions,
}

/// Everything the attempt loop needs, owned (it runs in the shared flight's task).
struct Plan {
    targets: Vec<Target>,
    observation_only: bool,
    attempt_limit: usize,
    body: bytes::Bytes,
    timeout: Duration,
    provider: &'static str,
    typesafe_long_context: bool,
    model: JsString,
    request_id: Option<Value>,
    ids: Vec<JsString>,
    threshold: f64,
    block_if_below: bool,
    require_tool_evidence: bool,
    signal: Option<AbortSignal>,
    document: JsString,
    fallback: Option<JevFallbackConfig>,
}

fn sha256_units(text: &[u16]) -> String {
    vm2_jscompat::string::sha256_hex(text)
}

fn hash_value(v: &Value) -> String {
    match v {
        Value::String(s) => sha256_units(s),
        other => sha256_units(&json::stringify(other)),
    }
}

impl JevClient {
    pub fn new(
        builtins: Arc<JevBuiltins>,
        transport: Arc<dyn super::http::JudgeTransport>,
        usage: Arc<dyn JevUsageSink>,
        alerts: Arc<FailureWatch>,
        clock: Arc<dyn MsClock>,
        opts: ClientOptions,
    ) -> Self {
        Self {
            builtins,
            caches: LaneCaches::new(opts.cache),
            state: Arc::new(State {
                key_cursor: AtomicU64::new(0),
                shadow_cursor: AtomicU64::new(0),
                health: JudgeHealth::new(),
                usage: UsageRecorder::new(usage, alerts),
                clock,
                transport,
            }),
            feedback: Arc::new(SafeJevFeedbackService::new()),
            recovery: parking_lot::Mutex::default(),
            opts,
        }
    }

    pub fn feedback(&self) -> &Arc<SafeJevFeedbackService> {
        &self.feedback
    }

    pub fn builtins(&self) -> &Arc<JevBuiltins> {
        &self.builtins
    }

    pub fn health(&self) -> &JudgeHealth {
        &self.state.health
    }

    pub fn usage(&self) -> &UsageRecorder {
        &self.state.usage
    }

    pub fn caches(&self) -> &LaneCaches<Shared> {
        &self.caches
    }

    pub fn configure(&self, config: &JevConfig, api_keys_changed: bool) {
        let builtin_key = self.builtins.safe_jev_builtin_api_key.as_deref();
        let health: Vec<JudgeTarget> = jev_targets_for_config(config, builtin_key)
            .iter()
            .map(Target::health_target)
            .collect();
        self.configure_recovery(config, &health, api_keys_changed);
        let has_builtin = builtin_key.is_some_and(|k| !k.trim().is_empty());
        self.feedback
            .configure_with_builtin_key(config, has_builtin);
    }

    /// `resumeJevKeys(config, fingerprint)`: clear the pauses of `config`'s targets (all, or those
    /// whose key fingerprint is `fingerprint`); returns the fingerprints that were paused.
    pub fn resume(&self, config: &JevConfig, fingerprint: &str) -> Vec<String> {
        self.configure(config, false);
        self.state
            .health
            .resume_by_fingerprint_at(fingerprint, self.state.clock.now_ms())
    }

    /// Whether `target` is paused (401) or cooling down (429/529) now.
    pub fn is_retired(&self, target: &Target) -> bool {
        self.state
            .health
            .is_retired_at(&target.health_target(), self.state.clock.now_ms())
    }

    /// `(keyCursor, shadowKeyCursor)`.
    pub fn cursors(&self) -> (u64, u64) {
        (
            self.state.key_cursor.load(Ordering::Relaxed),
            self.state.shadow_cursor.load(Ordering::Relaxed),
        )
    }

    /// `classifyJev(text, cfg)`: normalize `cfg` (the gate's jev object with its `policy_*`
    /// fields), then [`Self::classify`].
    pub async fn classify_raw(
        &self,
        text: &[u16],
        cfg: Option<&Value>,
        signal: Option<AbortSignal>,
    ) -> Verdict {
        self.classify_raw_prepared(text, None, cfg, signal).await
    }

    /// [`Self::classify_raw`] with `prepareInterceptText(text, …)` already computed by the caller
    /// ([`PreparedText`]; used only when its options are this call's).
    pub async fn classify_raw_prepared(
        &self,
        text: &[u16],
        prepared: Option<&PreparedText>,
        cfg: Option<&Value>,
        signal: Option<AbortSignal>,
    ) -> Verdict {
        let mut opts = PolicyOptions::from_cfg(cfg);
        opts.signal = signal;
        let config = JevConfig::from_raw(&self.builtins, cfg);
        let guard_questions = cfg.and_then(|c| c.get("questions")).cloned();
        self.classify_with(text, prepared, config, &opts, guard_questions.as_ref())
            .await
    }

    /// Classify `text` with an already normalized config.
    pub async fn classify(
        &self,
        text: &[u16],
        config: &JevConfig,
        opts: &PolicyOptions,
    ) -> Verdict {
        let questions = Value::Array(config.questions.iter().map(|q| q.to_value()).collect());
        self.classify_with(text, None, config.clone(), opts, Some(&questions))
            .await
    }

    async fn classify_with(
        &self,
        text: &[u16],
        hint: Option<&PreparedText>,
        mut config: JevConfig,
        opts: &PolicyOptions,
        guard_questions: Option<&Value>,
    ) -> Verdict {
        let b = &self.builtins;
        if self.opts.population_guard {
            let body = Value::String(text.to_vec());
            let sources = [
                None,
                Some(ScanSource::One(&body)),
                guard_questions.map(ScanSource::One),
            ];
            if let Some(scan) = population_egress_scan(true, &sources) {
                return Verdict::population_block(scan);
            }
        }
        if opts.bounded_review || opts.require_complete_document {
            config.fail_open = false;
        }
        if opts.require_tool_evidence {
            config.questions.push(super::config::Question {
                id: w("tool_evidence"),
                label: Vec::new(),
                summary: Vec::new(),
                instructions: b.tool_evidence_instruction.clone(),
                enabled: true,
                builtin: false,
            });
        }
        let prep = PrepareOptions {
            strip_reminders: config.strip_reminders,
            expand_base64: config.expand_base64,
        };
        // The gate prepared this very document for its hard-rule stage; reuse it when the options
        // agree (V2a profile: parsing + preparing the ~1 MB document again was ~8% of the busy CPU).
        let prepared = match hint {
            Some(h) if h.opts == prep => h.text.clone(),
            _ => prepare_intercept_text(text, prep),
        };
        let max_state = config.max_state_chars.max(0) as usize;
        let state_budget = if config.typesafe_long_context {
            max_state
        } else if opts.bounded_review {
            ACTIVE_REVIEW_MAX_CHARS
        } else if opts.require_complete_document {
            max_state.max(ACTIVE_REVIEW_MAX_CHARS.min(prepared.len()))
        } else {
            max_state
        };
        let required: Vec<ToolIndex> = {
            let all_tools = || {
                let n = read_policy_document(&prepared)
                    .and_then(|d| {
                        d.get("tool_evidence")
                            .and_then(Value::as_array)
                            .map(Vec::len)
                    })
                    .unwrap_or(0);
                (0..n).map(|i| ToolIndex::Int(i as i64)).collect::<Vec<_>>()
            };
            match &opts.required_tool_indices {
                RequiredTools::List(l) if !l.is_empty() => l.clone(),
                RequiredTools::Other if !opts.require_tool_evidence => vec![ToolIndex::Invalid],
                _ if opts.require_tool_evidence => all_tools(),
                _ => Vec::new(),
            }
        };
        let selection = opts
            .bounded_review
            .then(|| select_active_review(&prepared, &required, state_budget));
        let document = match &selection {
            Some(s) => s.document.clone(),
            None => bounded_policy_document(&prepared, state_budget),
        };
        let source_doc = read_policy_document(&document);
        let truthy = |d: &Object, k: &str| d.get(k).is_some_and(Value::truthy);
        let document_incomplete = match &source_doc {
            Some(d) => truthy(d, "source_text_truncated") || truthy(d, "tool_evidence_truncated"),
            None => document.len() < prepared.len(),
        };
        let model = if config.provider == SAFE_JEV_PROVIDER {
            w(SAFE_JEV_DEFAULT_MODEL)
        } else {
            config.resolved_model()
        };
        let mut asked = questions_for(
            b,
            &config.questions,
            Some(&Value::String(config.safety_instruction.clone())),
        );
        if config.provider == SAFE_JEV_PROVIDER && asked.len() > SAFE_JEV_MAX_QUESTIONS {
            let tool_ev = asked
                .iter()
                .position(|(id, _)| vm2_jscompat::string::eq_str(id, "tool_evidence"))
                .map(|idx| asked.remove(idx));
            let limit = if tool_ev.is_some() {
                SAFE_JEV_MAX_QUESTIONS - 1
            } else {
                SAFE_JEV_MAX_QUESTIONS
            };
            asked.truncate(limit);
            if let Some(ev) = tool_ev {
                asked.push(ev);
            }
        }
        let unprefixed = asked.clone();
        if source_doc.is_some() {
            for (_, text) in asked.iter_mut() {
                let mut t = b.source_instruction.clone();
                t.push(0x0A);
                if opts.bounded_review || opts.shadow_fragment {
                    t.extend_from_slice(&b.window_notice);
                }
                t.extend_from_slice(text);
                *text = t;
            }
        }
        let questions = questions_value(&asked);
        if self.opts.population_guard {
            let body = Value::String(prepared.clone());
            if let Some(scan) = population_egress_scan(
                true,
                &[
                    None,
                    Some(ScanSource::One(&body)),
                    Some(ScanSource::One(&questions)),
                ],
            ) {
                return Verdict::population_block(scan);
            }
        }
        let scope = opts.review_scope();
        let audit_base = opts.audit_enabled.then(|| {
            let mut cfg_hash = Object::new();
            cfg_hash.set("provider", Value::str(config.provider));
            cfg_hash.set("model", Value::String(model.clone()));
            if config.typesafe_long_context {
                cfg_hash.set("typesafe_long_context", Value::Bool(true));
            }
            cfg_hash.set("threshold", Value::Number(config.safety_threshold));
            cfg_hash.set("block_if_below", Value::Bool(config.block_if_below));
            cfg_hash.set("questions", questions.clone());
            cfg_hash.set(
                "max_state_chars",
                Value::Number(config.max_state_chars as f64),
            );
            cfg_hash.set(
                "require_complete_document",
                Value::Bool(opts.require_complete_document),
            );
            cfg_hash.set("review_scope", Value::str(scope));
            cfg_hash.set("strip_reminders", Value::Bool(config.strip_reminders));
            cfg_hash.set("expand_base64", Value::Bool(config.expand_base64));
            let mut a = Object::new();
            a.set("provider", Value::str(config.provider));
            a.set("model", Value::String(model.clone()));
            a.set("score_semantics", Value::str("safe_score"));
            a.set("threshold", Value::Number(config.policy_line()));
            a.set("noise_band", Value::Number(POLICY_NOUL_BAND));
            a.set("document_hash", Value::str(&sha256_units(&document)));
            a.set("question_hash", Value::str(&hash_value(&questions)));
            a.set(
                "config_hash",
                Value::str(&hash_value(&Value::Object(cfg_hash))),
            );
            a.set("max_state_chars", Value::Number(state_budget as f64));
            a.set("original_chars", Value::Number(text.len() as f64));
            a.set("prepared_chars", Value::Number(prepared.len() as f64));
            a.set("document_chars", Value::Number(document.len() as f64));
            a.set("truncated", Value::Bool(document_incomplete));
            a.set("review_scope", Value::str(scope));
            a.set(
                "coverage_complete",
                Value::Bool(if opts.shadow_fragment {
                    false
                } else {
                    selection
                        .as_ref()
                        .map_or(!document_incomplete, |s| s.coverage_complete)
                }),
            );
            a.set(
                "required_context_complete",
                Value::Bool(
                    selection
                        .as_ref()
                        .map_or(!document_incomplete, |s| s.required_complete),
                ),
            );
            a.set(
                "tool_evidence_required",
                Value::Bool(opts.require_tool_evidence),
            );
            a.set("source_hash", Value::str(&sha256_units(&prepared)));
            a
        });
        let finish = |raw: Verdict,
                      scores: &[(JsString, f64)],
                      cache_hit: bool,
                      reason: Option<&str>,
                      unavailable: bool| {
            let mut v = raw;
            if let Some(base) = &audit_base {
                let mut a = base.clone();
                a.set("scores", scores_value(scores));
                a.set("cache_hit", Value::Bool(cache_hit));
                a.set(
                    "reason",
                    Value::String(reason.map_or_else(|| v.finish_reason(), w)),
                );
                a.set("unavailable", Value::Bool(unavailable));
                v.fields.set("policyAudit", Value::Object(a));
            }
            if opts.keep_document {
                v.fields
                    .set("reviewedDocument", Value::String(document.clone()));
            }
            v
        };
        let unavailable_verdict = |detail: &[u16], aborted: bool| {
            if config.fail_open && !aborted && !opts.observation_only {
                self.state
                    .health
                    .fail_open_count
                    .fetch_add(1, Ordering::Relaxed);
            }
            finish(
                Verdict::unavailable(config.fail_open, detail),
                &[],
                false,
                Some(if aborted { "aborted" } else { "unavailable" }),
                true,
            )
        };
        if !config.enabled {
            return finish(Verdict::pass("skip"), &[], false, None, false);
        }
        if config.provider == SAFE_JEV_PROVIDER {
            if !config.safe_jev.has_valid_consent() {
                return unavailable_verdict(&w("Safe-JEV 条款已更新，请重新确认"), opts.aborted());
            }
            if b.safe_jev_builtin_api_key
                .as_deref()
                .is_none_or(|k| k.trim().is_empty())
            {
                return unavailable_verdict(&w("当前版本未内置 Safe-JEV 密钥"), opts.aborted());
            }
        } else if config.base_url.is_empty() {
            return finish(Verdict::pass("skip"), &[], false, None, false);
        }
        let tool_evidence_len = source_doc
            .as_ref()
            .and_then(|d| d.get("tool_evidence"))
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if selection.as_ref().is_some_and(|s| !s.required_complete)
            || ((opts.require_complete_document || config.typesafe_long_context)
                && document_incomplete)
            || (config.typesafe_long_context
                && selection.as_ref().is_some_and(|s| !s.coverage_complete))
            || (opts.require_tool_evidence && tool_evidence_len == 0)
        {
            return finish(
                Verdict::review_incomplete(opts.require_tool_evidence),
                &[],
                false,
                Some("review_incomplete"),
                true,
            );
        }
        if document.is_empty() {
            return finish(Verdict::pass("skip"), &[], false, None, false);
        }
        let url = if config.provider == SAFE_JEV_PROVIDER {
            decision_url(&w(SAFE_JEV_DEFAULT_BASE_URL))
        } else {
            decision_url(&config.base_url)
        };
        if url.is_empty() {
            return finish(Verdict::pass("skip"), &[], false, None, false);
        }
        if opts.aborted() {
            return unavailable_verdict(&[], true);
        }
        let dedup = Duration::from_secs(config.dedup_sec.max(0) as u64);
        // sourceBinding = hash({ source, scope, full_source_hash?, questions })
        // `JSON.stringify({ source, scope, full_source_hash?, questions })` written directly: the
        // `source` entry first, then the rest of the object's entries (same key order, same text
        // as stringifying the whole object) — without copying `prepared` into a value first.
        let mut rest = Object::new();
        rest.set("scope", Value::str(scope));
        if config.typesafe_long_context {
            rest.set("typesafe_long_context", Value::Bool(true));
        }
        if opts.shadow_fragment {
            if let Some(h) = &opts.full_source_hash {
                rest.set("full_source_hash", h.clone());
            }
        }
        rest.set("questions", questions.clone());
        let rest = json::stringify(&Value::Object(rest));
        let mut binding: JsString = Vec::with_capacity(prepared.len() + rest.len() + 16);
        binding.extend(w("{\"source\":"));
        json::quote_into(&mut binding, &prepared);
        binding.push(b',' as u16);
        binding.extend_from_slice(&rest[1..]);
        let source_binding = w(&sha256_units(&binding));
        drop(binding);
        let key = KeyDigest::of(&verdict_cache_key(
            &opts.namespace,
            &url,
            &model,
            &w(&number_to_string(config.safety_threshold)),
            &w(if config.block_if_below {
                "true"
            } else {
                "false"
            }),
            &unprefixed,
            &document,
            &source_binding,
        ));
        let cache = self.caches.lane(opts.observation_only);
        let replay = |v: Verdict| {
            let scores = v.scores.clone();
            finish(v.replay(), &scores, true, Some("replay"), false)
        };
        if opts.observation_only && opts.observation_cache_only {
            return match cache.lookup(&key, Instant::now(), dedup) {
                Some(Shared::Decided(v)) => replay(v),
                _ => finish(
                    Verdict::skipped("shared_classifier_budget"),
                    &[],
                    false,
                    None,
                    false,
                ),
            };
        }
        let all = jev_targets_for_config(&config, b.safe_jev_builtin_api_key.as_deref());
        if all.is_empty() {
            return finish(Verdict::pass("skip"), &[], false, None, false);
        }
        let now_ms = self.state.clock.now_ms();
        let targets: Vec<Target> = all
            .iter()
            .filter(|t| !self.state.health.is_retired_at(&t.health_target(), now_ms))
            .cloned()
            .collect();
        if targets.is_empty() {
            let detail = paused_detail(&self.state, &all);
            // A replay still wins over "no keys" (Node checks the cache first).
            if let Some(Shared::Decided(v)) = cache.lookup(&key, Instant::now(), dedup) {
                return replay(v);
            }
            return unavailable_verdict(&detail, opts.aborted());
        }
        let mut payload = Object::new();
        payload.set("state", Value::String(document.clone()));
        payload.set("questions", questions.clone());
        if !model.is_empty() {
            payload.set("model", Value::String(model.clone()));
        }
        let attempt_limit = if opts.observation_only && opts.max_attempts_one {
            1
        } else {
            targets.len()
        };
        let plan = Plan {
            targets,
            observation_only: opts.observation_only,
            attempt_limit,
            body: bytes::Bytes::from(utf8(&json::stringify(&Value::Object(payload)))),
            timeout: Duration::from_millis(config.timeout_ms.max(0) as u64),
            provider: config.provider,
            typesafe_long_context: config.typesafe_long_context,
            model: model.clone(),
            request_id: opts.request_id.clone(),
            ids: asked.iter().map(|(id, _)| id.clone()).collect(),
            threshold: config.safety_threshold,
            block_if_below: config.block_if_below,
            require_tool_evidence: opts.require_tool_evidence,
            signal: opts.signal.clone(),
            document: document.clone(),
            // Safe-JEV never silently falls back to another provider: unavailability honors
            // `fail_open`. Also never route a non-Safe-JEV provider's fallback to Safe-JEV.
            fallback: (config.provider != SAFE_JEV_PROVIDER)
                .then(|| {
                    config
                        .fallback
                        .clone()
                        .filter(|fb| fb.is_active() && !is_safe_jev_url(&lossy(&fb.url)))
                })
                .flatten(),
        };
        let state = Arc::clone(&self.state);
        let outcome = if opts.signal.is_some() {
            // A cancellable call never joins or leads a shared flight: its abort must not end
            // another caller's review (Node: every call is its own).
            if let Some(v) = cache.lookup(&key, Instant::now(), dedup) {
                Ok((v, Source::Replay))
            } else {
                let started = Instant::now();
                let shared = run(state, plan).await;
                cache.store(key, shared.clone(), storage_of(&shared), started, dedup);
                Ok((shared, Source::Fetched))
            }
        } else {
            get_or_fetch(cache, key, dedup, state, plan).await
        };
        match outcome {
            Ok((Shared::Decided(v), Source::Replay)) => replay(v),
            Ok((Shared::Decided(v), _)) => {
                let scores = v.scores.clone();
                let empty = scores.is_empty();
                finish(v, &scores, false, None, empty)
            }
            Ok((Shared::ReviewIncomplete, _)) => finish(
                Verdict::review_incomplete(opts.require_tool_evidence),
                &[],
                false,
                Some("review_incomplete"),
                true,
            ),
            Ok((Shared::Unavailable { detail, aborted }, _)) => {
                unavailable_verdict(&detail, aborted || opts.aborted())
            }
            Err(_) => unavailable_verdict(&[], opts.aborted()),
        }
    }
}

fn storage_of(shared: &Shared) -> Storage {
    match shared {
        Shared::Decided(v) if v.is_block() => Storage::Block,
        Shared::Decided(_) => Storage::Pass,
        Shared::Unavailable { .. } | Shared::ReviewIncomplete => Storage::NoStore,
    }
}

async fn get_or_fetch(
    cache: &Arc<VerdictCache<Shared>>,
    key: KeyDigest,
    dedup: Duration,
    state: Arc<State>,
    plan: Plan,
) -> Result<(Shared, Source), super::cache::FetchError<()>> {
    cache
        .get_or_fetch(key, dedup, move || async move {
            let shared = run(state, plan).await;
            let storage = storage_of(&shared);
            Ok((shared, storage))
        })
        .await
}

/// The attempt loop (jev-intercept.mjs:1471-1538).
async fn run(state: Arc<State>, plan: Plan) -> Shared {
    let cursor = if plan.observation_only {
        &state.shadow_cursor
    } else {
        &state.key_cursor
    };
    let start = cursor.fetch_add(1, Ordering::Relaxed) as usize;
    let aborted = || plan.signal.as_ref().is_some_and(AbortSignal::is_aborted);
    let unavailable = |detail: JsString| Shared::Unavailable {
        detail,
        aborted: aborted(),
    };
    let mut network = false;
    let mut http: JsString = Vec::new();
    let mut skip_url: Vec<JsString> = Vec::new();
    let n = plan.targets.len();
    // Rotating a key or host must not restart the long-context timeout.
    let deadline = plan
        .typesafe_long_context
        .then(|| Instant::now() + plan.timeout);
    for i in 0..plan.attempt_limit {
        if aborted() {
            return unavailable(Vec::new());
        }
        let target = &plan.targets[(start + i) % n];
        if skip_url.contains(&target.url) {
            continue;
        }
        let started_ms = state.clock.now_ms();
        let started = Instant::now();
        let attempt_deadline = deadline.unwrap_or(started + plan.timeout);
        if started >= attempt_deadline {
            return unavailable(w("审核超时"));
        }
        let url_text = lossy(&target.url);
        let usage = AttemptUsage {
            created_at: vm2_jscompat::time::iso_millis(started_ms as f64).unwrap_or_default(),
            request_id: plan.request_id.clone(),
            provider: plan.provider.to_string(),
            model: plan.model.clone(),
            key_fingerprint: jev_key_fingerprint(&target.api_key),
            phase: if plan.observation_only {
                "shadow"
            } else {
                "primary"
            },
            official_typesafe: is_official_typesafe_url(&url_text),
            http_status: None,
            outcome: "network_error",
            duration_ms: 0.0,
            usage: None,
            response_model: None,
        };
        // Recorded once: normally below; as `aborted` if this future is dropped mid-attempt (every
        // caller of a shared call left; DIFFERENCES D8).
        let mut pending = PendingAttempt {
            state: &state,
            usage,
            started_ms,
            done: false,
        };
        let usage = &mut pending.usage;
        let health_target = target.health_target();
        let _inflight = state.health.begin(&health_target);
        let req = super::http::JudgeRequest {
            url: url_text,
            api_key: lossy(&target.api_key),
            body: plan.body.clone(),
            typesafe_long_context: plan.typesafe_long_context,
            deadline: attempt_deadline,
        };
        let sent = match &plan.signal {
            Some(sig) => {
                tokio::select! {
                    r = state.transport.send(req) => Some(r),
                    () = sig.aborted() => None,
                }
            }
            None => Some(state.transport.send(req).await),
        };
        let mut result: Option<Shared> = None;
        let mut health: Option<Result<(), ErrorClass>> = None;
        let mut retry_after = None;
        match sent {
            None => result = Some(unavailable(Vec::new())),
            Some(Err(failure)) => {
                if aborted() {
                    result = Some(unavailable(Vec::new()));
                } else {
                    skip_url.push(target.url.clone());
                    network = true;
                    health = Some(Err(match failure {
                        super::http::JudgeFailure::Timeout => ErrorClass::Timeout,
                        super::http::JudgeFailure::Network => ErrorClass::Network,
                    }));
                }
            }
            Some(Ok(reply)) => {
                let status = match &reply {
                    super::http::JudgeReply::Ok { status, .. }
                    | super::http::JudgeReply::BodyFailed { status, .. }
                    | super::http::JudgeReply::Status { status, .. } => *status,
                };
                usage.http_status = (status != 0).then_some(f64::from(status));
                usage.outcome = match &reply {
                    super::http::JudgeReply::Status { outcome, .. } => *outcome,
                    _ => "invalid_response",
                };
                if aborted() {
                    result = Some(unavailable(Vec::new()));
                } else {
                    match reply {
                        super::http::JudgeReply::BodyFailed { failure, .. } => {
                            // `response.json()` rejected: host-level, the key is kept.
                            skip_url.push(target.url.clone());
                            network = true;
                            health = Some(Err(match failure {
                                super::http::JudgeFailure::Timeout => ErrorClass::Timeout,
                                super::http::JudgeFailure::Network => ErrorClass::Network,
                            }));
                        }
                        super::http::JudgeReply::Status {
                            status: 400,
                            outcome,
                            ..
                        } if outcome == super::http::MAX_TOKENS_EXCEEDED
                            || plan.typesafe_long_context =>
                        {
                            // Record the attempt, but do not try another target with the same input.
                            result = Some(Shared::ReviewIncomplete);
                        }
                        super::http::JudgeReply::Status {
                            status,
                            retry_after_ms,
                            ..
                        } => {
                            retry_after = retry_after_ms;
                            health = Some(Err(ErrorClass::Http(status)));
                            let safe_jev_auth =
                                plan.provider == SAFE_JEV_PROVIDER && matches!(status, 401 | 403);
                            if safe_jev_auth {
                                skip_url.push(target.url.clone());
                                if http.is_empty() {
                                    http = w("Safe-JEV 内置密钥已失效，请升级版本");
                                }
                            } else if !ErrorClass::Http(status).retires() {
                                skip_url.push(target.url.clone());
                                if http.is_empty() {
                                    http = match status {
                                        0 => w("上游 失败"),
                                        _ => w(&format!("上游 {status}")),
                                    };
                                }
                            }
                        }
                        super::http::JudgeReply::Ok {
                            body, request_id, ..
                        } => match parse_body(&body) {
                            None => {
                                // `response.json()` threw: host-level, like a network error.
                                skip_url.push(target.url.clone());
                                network = true;
                                health = Some(Err(ErrorClass::Parse));
                            }
                            Some(payload) => {
                                usage.usage = payload.get("usage").cloned();
                                usage.response_model = payload.get("model").cloned();
                                let decided = policy_scores(&payload, &plan.ids);
                                result = Some(match decided {
                                    None => {
                                        health = Some(Err(ErrorClass::Parse));
                                        unavailable(Vec::new())
                                    }
                                    Some(scores)
                                        if plan.require_tool_evidence
                                            && !scores.iter().any(|(k, _)| {
                                                vm2_jscompat::string::eq_str(k, "tool_evidence")
                                            }) =>
                                    {
                                        health = Some(Err(ErrorClass::Parse));
                                        unavailable(w("缺少工具证据判定"))
                                    }
                                    Some(scores) => {
                                        usage.outcome = "success";
                                        health = Some(Ok(()));
                                        let hits =
                                            hits_of(&scores, plan.threshold, plan.block_if_below);
                                        let mut v = Verdict::decided(&hits, scores);
                                        v.judge_request_id = request_id;
                                        v.judge_provider =
                                            Some(if is_safe_jev_verdict_url(&lossy(&target.url)) {
                                                SAFE_JEV_PROVIDER
                                            } else if plan.provider == SAFE_JEV_PROVIDER {
                                                "jev"
                                            } else {
                                                plan.provider
                                            });
                                        Shared::Decided(v)
                                    }
                                });
                            }
                        },
                    }
                }
            }
        }
        if aborted() {
            usage.outcome = "aborted";
        }
        pending.finish();
        // Pauses are written here (401 / 429 / 529 on the authoritative lane) and cleared by a
        // success, on the client's clock.
        let now_ms = state.clock.now_ms();
        match health {
            Some(Ok(())) => state.health.record_decision(
                &health_target,
                started.elapsed(),
                now_ms,
                plan.observation_only,
            ),
            Some(Err(class)) => state.health.record_error(
                &health_target,
                class,
                started.elapsed(),
                plan.observation_only,
                now_ms,
                retry_after,
            ),
            None => {}
        }
        if let Some(r) = result {
            if matches!(r, Shared::Unavailable { aborted: false, .. }) {
                if let Some(fb) = plan.fallback.as_ref() {
                    if let Some(v) = run_openai_fallback(
                        state.transport.as_ref(),
                        &state.usage,
                        state.clock.as_ref(),
                        fb,
                        &plan.document,
                        plan.request_id.as_ref(),
                        plan.observation_only,
                        plan.signal.as_ref(),
                    )
                    .await
                    {
                        return Shared::Decided(v);
                    }
                }
            }
            return r;
        }
    }
    if !aborted() {
        if let Some(fb) = plan.fallback.as_ref() {
            if let Some(v) = run_openai_fallback(
                state.transport.as_ref(),
                &state.usage,
                state.clock.as_ref(),
                fb,
                &plan.document,
                plan.request_id.as_ref(),
                plan.observation_only,
                plan.signal.as_ref(),
            )
            .await
            {
                return Shared::Decided(v);
            }
        }
    }
    unavailable(if network {
        w("网络异常")
    } else if !http.is_empty() {
        http
    } else {
        paused_detail(&state, &plan.targets)
    })
}

/// `pausedUnavailableDetail(all, now)`: why every key-bearing target is unusable.
fn paused_detail(state: &State, all: &[Target]) -> JsString {
    if !all.iter().any(|t| !t.api_key.is_empty()) {
        return Vec::new();
    }
    let now_ms = state.clock.now_ms();
    let is_safe_jev = all.iter().any(|t| is_safe_jev_verdict_url(&lossy(&t.url)));
    let statuses: Vec<u16> = all
        .iter()
        .filter_map(|t| state.health.retired_status_at(&t.health_target(), now_ms))
        .collect();
    if statuses.iter().any(|s| !matches!(*s, 401 | 403)) {
        w("上游限流，冷却中")
    } else if !statuses.is_empty() {
        if is_safe_jev {
            w("Safe-JEV 内置密钥已失效，请升级版本")
        } else {
            w("密钥失效")
        }
    } else {
        w("服务暂不可用")
    }
}

/// One attempt's usage row, recorded exactly once (see [`run`]).
struct PendingAttempt<'a> {
    state: &'a State,
    usage: AttemptUsage,
    started_ms: i64,
    done: bool,
}

impl PendingAttempt<'_> {
    fn finish(&mut self) {
        let now_ms = self.state.clock.now_ms();
        self.usage.duration_ms = (now_ms - self.started_ms) as f64;
        self.state.usage.record(&self.usage, now_ms);
        self.done = true;
    }
}

impl Drop for PendingAttempt<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.usage.outcome = "aborted";
            self.finish();
        }
    }
}

/// `await response.json()`: UTF-8 decode (BOM stripped, invalid bytes → U+FFFD) then `JSON.parse`.
fn parse_body(body: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(body);
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    json::parse(text).ok()
}
