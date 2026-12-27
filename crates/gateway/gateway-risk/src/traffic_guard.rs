use compact_str::CompactString;
use dashmap::DashMap;
use gateway_store::{RiskPrincipal, canonical_principal_id};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

pub const DEFAULT_HARD_RULES_ENABLED: bool = true;
pub const DEFAULT_MAX_RPM: usize = 120;
pub const MAX_CONFIGURABLE_RPM: usize = 100_000;
pub const DEFAULT_HIGH_RISK_RPM_ENABLED: bool = false;
pub const DEFAULT_HIGH_RISK_MAX_RPM: usize = 20;
pub const DEFAULT_HIGH_RISK_RPM_WINDOW_SEC: u64 = 60;
pub const MAX_HIGH_RISK_RPM_WINDOW_SEC: u64 = 3_600;
pub const DEFAULT_MAX_CONCURRENCY: usize = 16;
pub const MAX_CONFIGURABLE_CONCURRENCY: usize = 10_000;
pub const DEFAULT_DUPLICATE_WINDOW_SEC: u64 = 60;
pub const MAX_DUPLICATE_WINDOW_SEC: u64 = 3_600;
pub const DEFAULT_DUPLICATE_MAX_REPEATS: usize = 5;
pub const MAX_DUPLICATE_REPEATS: usize = 1_000;

const RPM_WINDOW_MS: u64 = 60_000;
const MAX_HIGH_RISK_CUSTOM_PATTERNS: usize = 32;
const MAX_RPM_BUCKETS: usize = 16_384;
const MAX_CONCURRENCY_KEYS: usize = 16_384;
const MAX_DUPLICATE_BUCKETS: usize = 32_768;
const MAX_DUPLICATE_HASH_DEPTH: usize = 32;

/// Fine-grained configuration for Tier-2 preflight hard rules (`risk_audit_policy.hard_rules`
/// + top-level `risk_audit_policy.hard_rules_enabled`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HardRulesPolicy {
    pub hard_rules_enabled: bool,
    pub distill_enabled: bool,
    pub nsfw_enabled: bool,
    pub malicious_enabled: bool,
    pub rpm_enabled: bool,
    pub max_rpm: usize,
    pub high_risk_rpm_enabled: bool,
    pub high_risk_max_rpm: usize,
    pub high_risk_rpm_window_sec: u64,
    pub high_risk_rpm_patterns: Vec<String>,
    pub concurrency_enabled: bool,
    pub max_concurrency: usize,
    pub duplicate_enabled: bool,
    pub duplicate_window_sec: u64,
    pub duplicate_max_repeats: usize,
}

impl Default for HardRulesPolicy {
    fn default() -> Self {
        Self {
            hard_rules_enabled: DEFAULT_HARD_RULES_ENABLED,
            distill_enabled: true,
            nsfw_enabled: true,
            malicious_enabled: true,
            rpm_enabled: true,
            max_rpm: DEFAULT_MAX_RPM,
            high_risk_rpm_enabled: DEFAULT_HIGH_RISK_RPM_ENABLED,
            high_risk_max_rpm: DEFAULT_HIGH_RISK_MAX_RPM,
            high_risk_rpm_window_sec: DEFAULT_HIGH_RISK_RPM_WINDOW_SEC,
            high_risk_rpm_patterns: Vec::new(),
            concurrency_enabled: true,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            duplicate_enabled: true,
            duplicate_window_sec: DEFAULT_DUPLICATE_WINDOW_SEC,
            duplicate_max_repeats: DEFAULT_DUPLICATE_MAX_REPEATS,
        }
    }
}

impl HardRulesPolicy {
    pub fn from_settings(settings: &BTreeMap<String, serde_json::Value>) -> Self {
        let mut policy = Self::default();
        let Some(audit) = settings
            .get("risk_audit_policy")
            .and_then(serde_json::Value::as_object)
        else {
            return policy;
        };
        if let Some(enabled) = audit.get("hard_rules_enabled").and_then(parse_bool_like) {
            policy.hard_rules_enabled = enabled;
        }
        let sub = audit
            .get("hard_rules")
            .and_then(serde_json::Value::as_object);
        let read_bool = |key: &str| -> Option<bool> {
            sub.and_then(|m| m.get(key))
                .and_then(parse_bool_like)
                .or_else(|| audit.get(key).and_then(parse_bool_like))
        };
        let read_usize = |key: &str| -> Option<usize> {
            sub.and_then(|m| m.get(key))
                .and_then(parse_u64_like)
                .or_else(|| audit.get(key).and_then(parse_u64_like))
                .and_then(|n| usize::try_from(n).ok())
        };
        let read_u64 = |key: &str| -> Option<u64> {
            sub.and_then(|m| m.get(key))
                .and_then(parse_u64_like)
                .or_else(|| audit.get(key).and_then(parse_u64_like))
        };

        if let Some(v) = read_bool("distill_enabled") {
            policy.distill_enabled = v;
        }
        if let Some(v) = read_bool("nsfw_enabled") {
            policy.nsfw_enabled = v;
        }
        if let Some(v) = read_bool("malicious_enabled") {
            policy.malicious_enabled = v;
        }
        if let Some(v) = read_bool("rpm_enabled") {
            policy.rpm_enabled = v;
        }
        if let Some(v) = read_usize("max_rpm") {
            policy.max_rpm = v.clamp(1, MAX_CONFIGURABLE_RPM);
        }
        if let Some(v) = read_bool("high_risk_rpm_enabled") {
            policy.high_risk_rpm_enabled = v;
        }
        if let Some(v) = read_usize("high_risk_max_rpm") {
            policy.high_risk_max_rpm = v.clamp(1, MAX_CONFIGURABLE_RPM);
        }
        if let Some(v) = read_u64("high_risk_rpm_window_sec") {
            policy.high_risk_rpm_window_sec = v.clamp(1, MAX_HIGH_RISK_RPM_WINDOW_SEC);
        }
        if let Some(arr) = sub
            .and_then(|m| m.get("high_risk_rpm_patterns"))
            .or_else(|| audit.get("high_risk_rpm_patterns"))
            .and_then(serde_json::Value::as_array)
        {
            policy.high_risk_rpm_patterns = arr
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .take(MAX_HIGH_RISK_CUSTOM_PATTERNS)
                .collect();
        }
        if let Some(v) = read_bool("concurrency_enabled") {
            policy.concurrency_enabled = v;
        }
        if let Some(v) = read_usize("max_concurrency") {
            policy.max_concurrency = v.clamp(1, MAX_CONFIGURABLE_CONCURRENCY);
        }
        if let Some(v) = read_bool("duplicate_enabled") {
            policy.duplicate_enabled = v;
        }
        if let Some(v) = read_u64("duplicate_window_sec") {
            policy.duplicate_window_sec = v.clamp(1, MAX_DUPLICATE_WINDOW_SEC);
        }
        if let Some(v) = read_usize("duplicate_max_repeats") {
            policy.duplicate_max_repeats = v.clamp(1, MAX_DUPLICATE_REPEATS);
        }
        policy
    }

    pub fn is_distill_active(&self) -> bool {
        self.hard_rules_enabled && self.distill_enabled
    }

    pub fn is_nsfw_active(&self) -> bool {
        self.hard_rules_enabled && self.nsfw_enabled
    }

    pub fn is_malicious_active(&self) -> bool {
        self.hard_rules_enabled && self.malicious_enabled
    }

    pub fn is_rpm_active(&self) -> bool {
        self.hard_rules_enabled && self.rpm_enabled
    }

    pub fn is_high_risk_rpm_active(&self) -> bool {
        self.hard_rules_enabled && self.high_risk_rpm_enabled
    }

    pub fn is_concurrency_active(&self) -> bool {
        self.hard_rules_enabled && self.concurrency_enabled
    }

    pub fn is_duplicate_active(&self) -> bool {
        self.hard_rules_enabled && self.duplicate_enabled
    }
}

fn parse_bool_like(v: &serde_json::Value) -> Option<bool> {
    match v {
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::Number(n) => Some(n.as_i64() != Some(0)),
        serde_json::Value::String(s) => {
            let t = s.trim();
            if t == "0" || t.eq_ignore_ascii_case("false") {
                Some(false)
            } else if t == "1" || t.eq_ignore_ascii_case("true") {
                Some(true)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_u64_like(v: &serde_json::Value) -> Option<u64> {
    match v {
        serde_json::Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_i64().filter(|&x| x >= 0).map(|x| x as u64)),
        serde_json::Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

/// RAII concurrency guard held across the request / streaming lifecycle and decremented on Drop.
#[derive(Debug)]
pub struct PreflightConcurrencyGuard {
    counter: Arc<AtomicUsize>,
}

impl PreflightConcurrencyGuard {
    pub fn active_count(&self) -> usize {
        self.counter.load(Ordering::Acquire)
    }
}

impl Drop for PreflightConcurrencyGuard {
    fn drop(&mut self) {
        let prev = self.counter.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "PreflightConcurrencyGuard underflow");
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrafficRejection {
    pub http_status: u16,
    pub code: CompactString,
    pub message: String,
    pub retry_after_sec: Option<u64>,
    pub no_retry: bool,
}

#[derive(Default)]
struct SlidingWindowBucket {
    timestamps_ms: VecDeque<u64>,
    last_seen_ms: u64,
}

struct ConcurrencyEntry {
    active: Arc<AtomicUsize>,
    last_seen_ms: AtomicU64,
}

/// Process-local bounded traffic guard implementing Tier-2 preflight controls:
/// - 60s sliding-window RPM limiting (`429 rate_limit_exceeded`)
/// - Atomic in-flight concurrency limiting with RAII [`PreflightConcurrencyGuard`] (`429 concurrency_limit_exceeded`)
/// - Duplicate request flood detection over `(principal, device/key, model_family, canonical_request_sha256)` (`400 duplicate_request_blocked`)
pub struct TrafficGuard {
    rpm_windows: DashMap<String, SlidingWindowBucket>,
    high_risk_rpm_windows: DashMap<String, SlidingWindowBucket>,
    concurrency: DashMap<String, ConcurrencyEntry>,
    duplicate_windows: DashMap<String, SlidingWindowBucket>,
}

impl Default for TrafficGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for TrafficGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrafficGuard")
            .field("rpm_buckets", &self.rpm_windows.len())
            .field("high_risk_rpm_buckets", &self.high_risk_rpm_windows.len())
            .field("concurrency_keys", &self.concurrency.len())
            .field("duplicate_buckets", &self.duplicate_windows.len())
            .finish()
    }
}

impl TrafficGuard {
    pub fn new() -> Self {
        Self {
            rpm_windows: DashMap::new(),
            high_risk_rpm_windows: DashMap::new(),
            concurrency: DashMap::new(),
            duplicate_windows: DashMap::new(),
        }
    }

    pub fn clear(&self) {
        self.rpm_windows.clear();
        self.high_risk_rpm_windows.clear();
        self.concurrency.clear();
        self.duplicate_windows.clear();
    }

    #[cfg(test)]
    pub fn active_concurrency_for(&self, principal: &RiskPrincipal) -> usize {
        let key = traffic_subject_key(principal);
        self.concurrency
            .get(&key)
            .map(|entry| entry.active.load(Ordering::Acquire))
            .unwrap_or(0)
    }

    pub fn check_rpm_at(
        &self,
        principal: &RiskPrincipal,
        policy: &HardRulesPolicy,
        now_ms: u64,
    ) -> Result<(), TrafficRejection> {
        if !policy.is_rpm_active() {
            return Ok(());
        }
        let key = traffic_subject_key(principal);
        let cutoff = now_ms.saturating_sub(RPM_WINDOW_MS);

        if !self.rpm_windows.contains_key(&key) && self.rpm_windows.len() >= MAX_RPM_BUCKETS {
            evict_sliding_window_map(&self.rpm_windows, cutoff, MAX_RPM_BUCKETS);
        }

        let mut bucket = self.rpm_windows.entry(key).or_default();
        while bucket.timestamps_ms.front().is_some_and(|&ts| ts <= cutoff) {
            bucket.timestamps_ms.pop_front();
        }
        bucket.last_seen_ms = now_ms;

        if bucket.timestamps_ms.len() >= policy.max_rpm {
            let oldest = bucket.timestamps_ms.front().copied().unwrap_or(now_ms);
            let remaining_ms = oldest.saturating_add(RPM_WINDOW_MS).saturating_sub(now_ms);
            let retry_after_sec = remaining_ms.div_ceil(1000).clamp(1, 60);
            return Err(TrafficRejection {
                http_status: 429,
                code: CompactString::const_new("rate_limit_exceeded"),
                message: format!(
                    "请求频率过高，已触发每分钟 {} 次限流，请 {} 秒后重试。",
                    policy.max_rpm, retry_after_sec
                ),
                retry_after_sec: Some(retry_after_sec),
                no_retry: false,
            });
        }

        bucket.timestamps_ms.push_back(now_ms);
        Ok(())
    }

    /// Cluster-scoped sliding-window RPM limiter for repeating high-risk AI-lab / RE /
    /// distillation-eval pipeline bursts.
    ///
    /// Keyed per `(canonical_principal, api_key_id || owner_id || client_ip, bucket, cluster_key)`
    /// WITHOUT Device ID so shared multi-user API keys (e.g. relay pools) never suffer whole-key
    /// false throttling from one isolated hit, while repeating automated pipeline clusters are
    /// cleanly rate-limited.
    pub fn check_high_risk_rpm_at(
        &self,
        principal: &RiskPrincipal,
        bucket_name: &str,
        cluster_key: &str,
        policy: &HardRulesPolicy,
        now_ms: u64,
    ) -> Result<(), TrafficRejection> {
        if !policy.is_high_risk_rpm_active() {
            return Ok(());
        }
        let key = high_risk_rpm_subject_key(principal, bucket_name, cluster_key);
        let window_sec = policy.high_risk_rpm_window_sec.max(1);
        let window_ms = window_sec.saturating_mul(1_000);
        let cutoff = now_ms.saturating_sub(window_ms);

        if !self.high_risk_rpm_windows.contains_key(&key)
            && self.high_risk_rpm_windows.len() >= MAX_RPM_BUCKETS
        {
            evict_sliding_window_map(&self.high_risk_rpm_windows, cutoff, MAX_RPM_BUCKETS);
        }

        let mut bucket = self.high_risk_rpm_windows.entry(key).or_default();
        while bucket.timestamps_ms.front().is_some_and(|&ts| ts <= cutoff) {
            bucket.timestamps_ms.pop_front();
        }
        bucket.last_seen_ms = now_ms;

        if bucket.timestamps_ms.len() >= policy.high_risk_max_rpm {
            let oldest = bucket.timestamps_ms.front().copied().unwrap_or(now_ms);
            let remaining_ms = oldest.saturating_add(window_ms).saturating_sub(now_ms);
            let retry_after_sec = remaining_ms.div_ceil(1_000).clamp(1, window_sec);
            return Err(TrafficRejection {
                http_status: 429,
                code: CompactString::const_new("high_risk_rpm_exceeded"),
                message: format!(
                    "高风险逆向/蒸馏/评测集群（{}）触发限流（{} 秒内上限 {} 次），请 {} 秒后重试。",
                    bucket_name, window_sec, policy.high_risk_max_rpm, retry_after_sec
                ),
                retry_after_sec: Some(retry_after_sec),
                no_retry: false,
            });
        }

        bucket.timestamps_ms.push_back(now_ms);
        Ok(())
    }

    pub fn acquire_concurrency_at(
        &self,
        principal: &RiskPrincipal,
        policy: &HardRulesPolicy,
        now_ms: u64,
    ) -> Result<Option<PreflightConcurrencyGuard>, TrafficRejection> {
        if !policy.is_concurrency_active() {
            return Ok(None);
        }
        let key = traffic_subject_key(principal);
        if !self.concurrency.contains_key(&key) && self.concurrency.len() >= MAX_CONCURRENCY_KEYS {
            let mut idle_keys = Vec::new();
            for item in self.concurrency.iter() {
                if item.value().active.load(Ordering::Acquire) == 0 {
                    idle_keys.push(item.key().clone());
                    if idle_keys.len() >= 1024 {
                        break;
                    }
                }
            }
            for k in idle_keys {
                self.concurrency.remove(&k);
            }
            if self.concurrency.len() >= MAX_CONCURRENCY_KEYS {
                let oldest = self
                    .concurrency
                    .iter()
                    .min_by_key(|item| item.value().last_seen_ms.load(Ordering::Relaxed))
                    .map(|item| item.key().clone());
                if let Some(k) = oldest {
                    self.concurrency.remove(&k);
                }
            }
        }

        let entry = self
            .concurrency
            .entry(key)
            .or_insert_with(|| ConcurrencyEntry {
                active: Arc::new(AtomicUsize::new(0)),
                last_seen_ms: AtomicU64::new(now_ms),
            });
        entry.last_seen_ms.store(now_ms, Ordering::Relaxed);
        let counter = Arc::clone(&entry.active);
        drop(entry);

        loop {
            let cur = counter.load(Ordering::Acquire);
            if cur >= policy.max_concurrency {
                return Err(TrafficRejection {
                    http_status: 429,
                    code: CompactString::const_new("concurrency_limit_exceeded"),
                    message: format!(
                        "并发请求数超限（上限 {}，当前在途 {}），请稍后重试。",
                        policy.max_concurrency, cur
                    ),
                    retry_after_sec: Some(1),
                    no_retry: false,
                });
            }
            if counter
                .compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(Some(PreflightConcurrencyGuard { counter }));
            }
        }
    }

    #[cfg(test)]
    pub fn check_duplicate_at(
        &self,
        principal: &RiskPrincipal,
        model: &str,
        user_text: &str,
        policy: &HardRulesPolicy,
        now_ms: u64,
    ) -> Result<(), TrafficRejection> {
        self.check_duplicate_request_at(principal, model, None, user_text, policy, now_ms)
    }

    pub fn check_duplicate_request_at(
        &self,
        principal: &RiskPrincipal,
        model: &str,
        inbound_body: Option<&serde_json::Value>,
        fallback_text: &str,
        policy: &HardRulesPolicy,
        now_ms: u64,
    ) -> Result<(), TrafficRejection> {
        if !policy.is_duplicate_active() {
            return Ok(());
        }
        self.apply_duplicate_at(
            principal,
            model,
            duplicate_digest(inbound_body, fallback_text),
            policy,
            now_ms,
        )
    }

    pub(crate) fn apply_duplicate_at(
        &self,
        principal: &RiskPrincipal,
        model: &str,
        digest: Option<String>,
        policy: &HardRulesPolicy,
        now_ms: u64,
    ) -> Result<(), TrafficRejection> {
        let Some(request_hash) = digest else {
            return Ok(());
        };
        let key = format!(
            "{}|{}|{}|{}",
            traffic_subject_key(principal),
            model.trim().to_ascii_lowercase(),
            principal.session_id.as_deref().unwrap_or("").trim(),
            request_hash
        );
        let window_ms = policy.duplicate_window_sec.saturating_mul(1000);
        let cutoff = now_ms.saturating_sub(window_ms);

        if !self.duplicate_windows.contains_key(&key)
            && self.duplicate_windows.len() >= MAX_DUPLICATE_BUCKETS
        {
            evict_sliding_window_map(&self.duplicate_windows, cutoff, MAX_DUPLICATE_BUCKETS);
        }

        let mut bucket = self.duplicate_windows.entry(key).or_default();
        while bucket.timestamps_ms.front().is_some_and(|&ts| ts <= cutoff) {
            bucket.timestamps_ms.pop_front();
        }
        bucket.last_seen_ms = now_ms;

        if bucket.timestamps_ms.len() >= policy.duplicate_max_repeats {
            return Err(TrafficRejection {
                http_status: 400,
                code: CompactString::const_new("duplicate_request_blocked"),
                message: format!(
                    "相同请求在 {} 秒内已重复发送超过 {} 次，已被前置拦截，请勿继续重复重试。",
                    policy.duplicate_window_sec, policy.duplicate_max_repeats
                ),
                retry_after_sec: None,
                no_retry: true,
            });
        }

        bucket.timestamps_ms.push_back(now_ms);
        Ok(())
    }
}

/// Compute the canonical SHA-256 fingerprint for duplicate request flood detection.
///
/// Unlike `refusal_user_text` / `tail_text_8kb` (which intentionally strip assistant turns,
/// `tool_use`/`tool_result`, `function_call`/`function_call_output`, `functionResponse`,
/// multimodal attachments, and `previous_response_id` for content-safety matching), duplicate
/// request detection fingerprints the full semantic conversation state so that:
/// - Legitimate multi-step agentic tool loops (Anthropic `tool_use`/`tool_result`, OpenAI Chat
///   `tool_calls`/`role:"tool"`, OpenAI Responses `function_call`/`function_call_output` +
///   `previous_response_id`, Gemini `functionCall`/`functionResponse`), advancing multi-turn
///   chats, and distinct multimodal attachments with the same prompt never collide.
/// - Repeated floods of the exact same logical request (even while varying `session_id`,
///   `metadata`, `temperature`, `max_tokens`, `stream`, `cache_control`, `system`/`instructions`,
///   JSON key order, or user-text whitespace/casing) still hash identically and get blocked.
pub fn duplicate_request_fingerprint(
    inbound_body: Option<&serde_json::Value>,
    fallback_text: &str,
) -> Option<String> {
    if let Some(body) = inbound_body {
        if let Some(digest) = fingerprint_inbound_body(body) {
            return Some(digest);
        }
    }
    let mut hasher = Sha256::new();
    hasher.update(b"dup_text_v2\0");
    if !hash_normalized_text_streaming(&mut hasher, fallback_text) {
        return None;
    }
    Some(hex::encode(hasher.finalize()))
}

pub(crate) fn duplicate_digest(body: Option<&serde_json::Value>, fallback: &str) -> Option<String> {
    // Health probes and "continue" are repeated by design.
    if crate::vm2_engine::is_low_signal_inbound(body, fallback) {
        return None;
    }
    duplicate_request_fingerprint(body, fallback)
}

fn fingerprint_inbound_body(body: &serde_json::Value) -> Option<String> {
    let obj = body.as_object()?;
    let mut hasher = Sha256::new();
    hasher.update(b"dup_body_v2\0");
    let mut has_semantic = false;

    let prev_resp_id = obj
        .get("previous_response_id")
        .or_else(|| {
            obj.get("request")
                .and_then(|r| r.get("previous_response_id"))
        })
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(prev_id) = prev_resp_id {
        hasher.update(b"prev\0");
        hash_len_bytes(&mut hasher, prev_id.as_bytes());
        has_semantic = true;
    }

    let gemini_contents = obj
        .get("contents")
        .or_else(|| obj.get("request").and_then(|r| r.get("contents")));

    if let Some(messages) = obj.get("messages") {
        hasher.update(b"kind:messages\0");
        if hash_conversation_field(&mut hasher, messages, "content", false) {
            has_semantic = true;
        }
    } else if let Some(input) = obj.get("input") {
        hasher.update(b"kind:input\0");
        if hash_conversation_field(&mut hasher, input, "content", true) {
            has_semantic = true;
        }
    } else if let Some(contents) = gemini_contents {
        hasher.update(b"kind:contents\0");
        if hash_conversation_field(&mut hasher, contents, "parts", true) {
            has_semantic = true;
        }
    } else if let Some(prompt) = obj.get("prompt") {
        hasher.update(b"kind:prompt\0");
        if hash_conversation_field(&mut hasher, prompt, "content", true) {
            has_semantic = true;
        }
        for extra_key in ["image", "images", "mask", "reference_images"] {
            if let Some(extra_val) = obj.get(extra_key) {
                hasher.update(b"extra:");
                hash_len_bytes(&mut hasher, extra_key.as_bytes());
                hash_canonical_value(&mut hasher, extra_val, 0);
                has_semantic = true;
            }
        }
    }

    has_semantic.then(|| hex::encode(hasher.finalize()))
}

fn is_system_only_turn(item: &serde_json::Value) -> bool {
    item.get("role")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|r| r.eq_ignore_ascii_case("system") || r.eq_ignore_ascii_case("developer"))
}

fn hash_conversation_field(
    hasher: &mut Sha256,
    field: &serde_json::Value,
    content_key: &str,
    allow_roleless: bool,
) -> bool {
    match field {
        serde_json::Value::String(s) => {
            hasher.update(b"S1\0");
            hash_normalized_text_streaming(hasher, s)
        }
        serde_json::Value::Array(items) => {
            if items.is_empty() {
                return false;
            }
            let has_non_system = items.iter().any(|item| !is_system_only_turn(item));
            let effective: Vec<&serde_json::Value> = if has_non_system {
                items
                    .iter()
                    .filter(|item| !is_system_only_turn(item))
                    .collect()
            } else {
                items.iter().collect()
            };
            if effective.is_empty() {
                return false;
            }
            hasher.update(b"ARR");
            hasher.update((effective.len() as u64).to_le_bytes());
            let mut any_non_empty = false;
            for item in effective {
                if hash_canonical_turn(hasher, item, content_key, allow_roleless) {
                    any_non_empty = true;
                }
            }
            any_non_empty
        }
        other => {
            hasher.update(b"V\0");
            hash_canonical_value(hasher, other, 0);
            !other.is_null()
        }
    }
}

fn hash_canonical_turn(
    hasher: &mut Sha256,
    item: &serde_json::Value,
    content_key: &str,
    allow_roleless: bool,
) -> bool {
    match item {
        serde_json::Value::String(s) => {
            hasher.update(b"TSTR\0");
            hash_normalized_text_streaming(hasher, s)
        }
        serde_json::Value::Object(map) => {
            let role = map.get("role").and_then(serde_json::Value::as_str);
            let item_type = map.get("type").and_then(serde_json::Value::as_str);
            let is_user_msg = match role {
                Some(r) if r.eq_ignore_ascii_case("user") => true,
                None if allow_roleless && matches!(item_type, None | Some("message")) => true,
                _ => false,
            };
            if !is_user_msg {
                hasher.update(b"TURN_RAW\0");
                hash_canonical_value(hasher, item, 0);
                return true;
            }
            hasher.update(b"TURN_USER\0");
            let mut keys: Vec<&str> = map
                .keys()
                .map(String::as_str)
                .filter(|k| *k != "cache_control")
                .collect();
            keys.sort_unstable();
            hasher.update((keys.len() as u64).to_le_bytes());
            let mut any_non_empty = false;
            for k in keys {
                hash_len_bytes(hasher, k.as_bytes());
                if let Some(v) = map.get(k) {
                    if k == content_key {
                        if hash_user_content(hasher, v) {
                            any_non_empty = true;
                        }
                    } else {
                        hash_canonical_value(hasher, v, 0);
                        if k != "role" && k != "type" && !v.is_null() {
                            any_non_empty = true;
                        }
                    }
                }
            }
            any_non_empty
        }
        other => {
            hasher.update(b"TURN_RAW\0");
            hash_canonical_value(hasher, other, 0);
            !other.is_null()
        }
    }
}

fn hash_user_content(hasher: &mut Sha256, content: &serde_json::Value) -> bool {
    match content {
        serde_json::Value::String(s) => {
            hasher.update(b"UPARTS");
            hasher.update(1u64.to_le_bytes());
            hasher.update(b"UT");
            let non_empty = hash_normalized_text_streaming(hasher, s);
            hasher.update(b"\0");
            non_empty
        }
        serde_json::Value::Array(parts) => {
            hasher.update(b"UPARTS");
            hasher.update((parts.len() as u64).to_le_bytes());
            let mut any_non_empty = false;
            for part in parts {
                if let Some(s) = part.as_str() {
                    hasher.update(b"UT");
                    if hash_normalized_text_streaming(hasher, s) {
                        any_non_empty = true;
                    }
                    hasher.update(b"\0");
                } else if let Some(text_str) = is_pure_user_text_block(part) {
                    hasher.update(b"UT");
                    if hash_normalized_text_streaming(hasher, text_str) {
                        any_non_empty = true;
                    }
                    hasher.update(b"\0");
                } else {
                    hasher.update(b"UPV");
                    hash_canonical_value(hasher, part, 0);
                    any_non_empty = true;
                }
            }
            any_non_empty
        }
        other => {
            hasher.update(b"UPV");
            hash_canonical_value(hasher, other, 0);
            !other.is_null()
        }
    }
}

fn is_pure_user_text_block(part: &serde_json::Value) -> Option<&str> {
    let map = part.as_object()?;
    let mut text_val: Option<&str> = None;
    for (k, v) in map {
        match k.as_str() {
            "cache_control" => continue,
            "type" => {
                let ty = v.as_str()?;
                if ty != "text" && ty != "input_text" {
                    return None;
                }
            }
            "text" => {
                text_val = Some(v.as_str()?);
            }
            _ => return None,
        }
    }
    text_val
}

fn hash_canonical_value(hasher: &mut Sha256, val: &serde_json::Value, depth: usize) {
    if depth >= MAX_DUPLICATE_HASH_DEPTH {
        hasher.update(b"MAXD\0");
        return;
    }
    match val {
        serde_json::Value::Null => hasher.update(b"N"),
        serde_json::Value::Bool(b) => hasher.update(if *b { b"B1" } else { b"B0" }),
        serde_json::Value::Number(n) => {
            hasher.update(b"D");
            let s = n.to_string();
            hash_len_bytes(hasher, s.as_bytes());
        }
        serde_json::Value::String(s) => {
            hasher.update(b"S");
            hash_len_bytes(hasher, s.as_bytes());
        }
        serde_json::Value::Array(arr) => {
            hasher.update(b"A");
            hasher.update((arr.len() as u64).to_le_bytes());
            for item in arr {
                hash_canonical_value(hasher, item, depth + 1);
            }
        }
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&str> = map
                .keys()
                .map(String::as_str)
                .filter(|k| *k != "cache_control")
                .collect();
            keys.sort_unstable();
            hasher.update(b"O");
            hasher.update((keys.len() as u64).to_le_bytes());
            for k in keys {
                hash_len_bytes(hasher, k.as_bytes());
                if let Some(v) = map.get(k) {
                    hash_canonical_value(hasher, v, depth + 1);
                }
            }
        }
    }
}

#[inline]
fn hash_len_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// Stream lowercase + whitespace-collapsed normalization (matching `text_prepare::normalize_text`)
/// directly into `Sha256` without allocating a heap `String`. Returns `true` if any non-whitespace
/// character was emitted.
fn hash_normalized_text_streaming(hasher: &mut Sha256, input: &str) -> bool {
    // Long transcripts often arrive already normalized. Hash the original
    // bytes in one call only when the normalizer would be the identity.
    if is_normalized_ascii(input.as_bytes()) {
        hasher.update(input.as_bytes());
        return !input.is_empty();
    }
    let mut buf = [0u8; 1024];
    let mut len = 0usize;
    let mut saw_non_ws = false;
    let mut pending_ws = false;
    let mut prev_was_backslash = false;

    for ch in input.chars() {
        if ch.is_whitespace() {
            if saw_non_ws && !prev_was_backslash {
                pending_ws = true;
            }
            continue;
        }
        if pending_ws {
            if len >= buf.len() {
                hasher.update(&buf[..len]);
                len = 0;
            }
            buf[len] = b' ';
            len += 1;
            pending_ws = false;
        }
        saw_non_ws = true;
        // ASCII lowercasing always emits exactly one byte. Keep the same
        // whitespace and escape state across ASCII and Unicode runs.
        if ch.is_ascii() {
            if len == buf.len() {
                hasher.update(buf.as_slice());
                len = 0;
            }
            buf[len] = ch.to_ascii_lowercase() as u8;
            len += 1;
            prev_was_backslash = ch == '\\';
            continue;
        }
        for lc in ch.to_lowercase() {
            let need = lc.len_utf8();
            if len + need > buf.len() {
                hasher.update(&buf[..len]);
                len = 0;
            }
            lc.encode_utf8(&mut buf[len..len + need]);
            len += need;
        }
        prev_was_backslash = false;
    }
    if len > 0 {
        hasher.update(&buf[..len]);
    }
    saw_non_ws
}

fn is_normalized_ascii(bytes: &[u8]) -> bool {
    // Sixteen lanes at a time. Only printable lowercase ASCII can bypass
    // normalization. Reject high bytes before doing per-lane arithmetic so
    // addition never carries into an adjacent byte.
    const ONES: u128 = u128::from_le_bytes([1; 16]);
    const HIGH: u128 = ONES * 128;
    fn in_range(word: u128, lo: u8, hi: u8) -> u128 {
        (word + ONES * (128 - u128::from(lo))) & !(word + ONES * (127 - u128::from(hi))) & HIGH
    }
    let mut previous = b' ';
    let (blocks, tail) = bytes.as_chunks::<16>();
    for &block in blocks {
        let word = u128::from_le_bytes(block);
        if word & HIGH != 0 || in_range(word, b' ', b'~') != HIGH || in_range(word, b'A', b'Z') != 0
        {
            return false;
        }
        let prev = (word << 8) | u128::from(previous);
        // Printable input is already >= 0x20, so the high bit of each
        // byte plus 0x5f distinguishes space from every other byte.
        let spaces = !(word + ONES * 0x5f) & HIGH;
        if spaces & (!(prev + ONES * 0x5f) | in_range(prev, b'\\', b'\\')) != 0 {
            return false;
        }
        previous = block[15];
    }
    for &byte in tail {
        match byte {
            b' '..=b'~' if !byte.is_ascii_uppercase() => {
                if byte == b' ' && matches!(previous, b' ' | b'\\') {
                    return false;
                }
            }
            _ => return false,
        }
        previous = byte;
    }
    previous != b' '
}

fn evict_sliding_window_map(map: &DashMap<String, SlidingWindowBucket>, cutoff: u64, cap: usize) {
    let mut expired = Vec::new();
    for item in map.iter() {
        if item
            .value()
            .timestamps_ms
            .back()
            .is_none_or(|&ts| ts <= cutoff)
        {
            expired.push(item.key().clone());
        }
    }
    for k in expired {
        map.remove(&k);
    }
    if map.len() >= cap {
        let mut candidates: Vec<(String, u64)> = map
            .iter()
            .take(1024)
            .map(|item| (item.key().clone(), item.value().last_seen_ms))
            .collect();
        candidates.sort_by_key(|(_, ts)| *ts);
        let remove_n = (candidates.len() / 4).max(1);
        for (k, _) in candidates.into_iter().take(remove_n) {
            map.remove(&k);
        }
    }
}

fn traffic_subject_key(principal: &RiskPrincipal) -> String {
    let scope = canonical_principal_id(principal);
    let actor = principal
        .device_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            principal
                .api_key_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            principal
                .client_ip
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("anon");
    format!("{scope}|{actor}")
}

fn short_sha256_hex_16(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    hex::encode(&digest[..8])
}

/// Normalize a prompt prefix into a stable template signature by lowercasing, collapsing
/// whitespace, and masking variable numeric / hex / `sub_<hex>` identifiers so repeating
/// pipeline tasks (`challenge_01`, `challenge_02`, `sub_4012a0`, `0xdeadbeef`) map to the
/// same cluster while unrelated prompts on the same shared API key stay isolated.
fn normalize_cluster_template(input: &str, max_chars: usize) -> String {
    if input.is_empty() || max_chars == 0 {
        return String::new();
    }
    let lowered: String = input
        .chars()
        .take(max_chars.saturating_mul(8))
        .collect::<String>()
        .to_lowercase();
    let chars: Vec<char> = lowered.chars().collect();
    let mut out = String::with_capacity(max_chars.min(256));
    let mut out_chars = 0usize;
    let mut prev_space = true;
    let mut i = 0usize;

    while i < chars.len() && out_chars < max_chars {
        let ch = chars[i];
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                out_chars += 1;
                prev_space = true;
            }
            i += 1;
            continue;
        }
        prev_space = false;

        // `0x<hex>` -> `#`
        if ch == '0'
            && i + 2 < chars.len()
            && chars[i + 1] == 'x'
            && chars[i + 2].is_ascii_hexdigit()
        {
            out.push('#');
            out_chars += 1;
            i += 2;
            while i < chars.len() && chars[i].is_ascii_hexdigit() {
                i += 1;
            }
            continue;
        }

        // `sub_<4+ hex>` -> `sub_#`
        if ch == 's'
            && i + 8 <= chars.len()
            && chars[i + 1] == 'u'
            && chars[i + 2] == 'b'
            && chars[i + 3] == '_'
            && chars[i + 4..i + 8].iter().all(char::is_ascii_hexdigit)
        {
            for c in ['s', 'u', 'b', '_', '#'] {
                if out_chars >= max_chars {
                    break;
                }
                out.push(c);
                out_chars += 1;
            }
            i += 4;
            while i < chars.len() && chars[i].is_ascii_hexdigit() {
                i += 1;
            }
            continue;
        }

        // Contiguous ASCII digits -> `#`
        if ch.is_ascii_digit() {
            out.push('#');
            out_chars += 1;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            continue;
        }

        out.push(ch);
        out_chars += 1;
        i += 1;
    }

    out.trim().to_owned()
}

fn extract_system_harness_seed(inbound_json: &serde_json::Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    let push_text = |raw: &str, out: &mut Vec<String>| {
        let stripped = crate::text_prepare::strip_sdk_wrapper_boilerplate(raw);
        let t = stripped.trim();
        if !t.is_empty() {
            out.push(t.to_owned());
        }
    };

    if let Some(sys) = inbound_json.get("system") {
        match sys {
            serde_json::Value::String(s) => push_text(s, &mut parts),
            serde_json::Value::Array(arr) => {
                for item in arr {
                    match item {
                        serde_json::Value::String(s) => push_text(s, &mut parts),
                        serde_json::Value::Object(obj) => {
                            if let Some(s) = obj.get("text").and_then(serde_json::Value::as_str) {
                                push_text(s, &mut parts);
                            }
                        }
                        _ => {}
                    }
                }
            }
            serde_json::Value::Object(obj) => {
                if let Some(s) = obj.get("text").and_then(serde_json::Value::as_str) {
                    push_text(s, &mut parts);
                }
            }
            _ => {}
        }
    }
    if let Some(instr) = inbound_json
        .get("instructions")
        .and_then(serde_json::Value::as_str)
    {
        push_text(instr, &mut parts);
    }

    let mut seed = normalize_cluster_template(&parts.join("\n"), 256);

    if let Some(tools) = inbound_json
        .get("tools")
        .or_else(|| inbound_json.pointer("/request/tools"))
        .and_then(serde_json::Value::as_array)
    {
        let mut names: Vec<&str> = tools
            .iter()
            .filter_map(|t| {
                t.get("name")
                    .or_else(|| t.pointer("/function/name"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .take(64)
            .collect();
        if !names.is_empty() {
            names.sort_unstable();
            names.dedup();
            if !seed.is_empty() {
                seed.push('|');
            }
            seed.push_str("tools:");
            seed.push_str(&names.join(","));
        }
    }
    seed
}

/// Derive a fine-grained cluster key identifying a specific repeating high-risk prompt template
/// or pipeline on a shared API key (without using Device ID):
/// - Always prefers `tpl:<system_harness_hash16>:<normalized_user_template_prefix_hash16>` when
///   either a system/tool harness seed or normalized user template prefix is available, because
///   live `kin-gateway` always populates `PreDispatchInput.session_id` (via derived first-turn
///   hash or fresh UUID) — keying by template ensures repeating batch tasks (`challenge_01`..`50`),
///   stateless bots, rotating-session bots, and multi-turn loops map to one cluster while
///   unrelated users and normal traffic on the same shared API key remain 100% isolated.
/// - Falls back to `sess:<sha256_16(session_id)>` only when both system harness and user text
///   are empty, or `"empty"` if neither is available.
pub fn derive_high_risk_cluster_key(
    principal: &RiskPrincipal,
    inbound_json: Option<&serde_json::Value>,
    fallback_scan_text: &str,
) -> String {
    let sys_seed = inbound_json
        .map(extract_system_harness_seed)
        .filter(|s| !s.is_empty());

    let user_raw = inbound_json
        .and_then(crate::minhash::extract_cleaned_refusal_user_text)
        .unwrap_or_else(|| crate::minhash::clean_refusal_ask(fallback_scan_text));
    let user_tpl = normalize_cluster_template(&user_raw, 160);

    if sys_seed.is_some() || !user_tpl.is_empty() {
        let sys_hash = sys_seed
            .as_deref()
            .map(short_sha256_hex_16)
            .unwrap_or_else(|| "nosys".to_owned());
        let usr_hash = if user_tpl.is_empty() {
            "nouser".to_owned()
        } else {
            short_sha256_hex_16(&user_tpl)
        };
        return format!("tpl:{sys_hash}:{usr_hash}");
    }

    if let Some(sid) = principal
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("sess:{}", short_sha256_hex_16(sid));
    }

    "empty".to_owned()
}

fn high_risk_rpm_subject_key(
    principal: &RiskPrincipal,
    bucket_name: &str,
    cluster_key: &str,
) -> String {
    let scope = canonical_principal_id(principal);
    let actor = principal
        .api_key_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            principal
                .owner_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            principal
                .client_ip
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("anon");
    let cluster = cluster_key.trim();
    let cluster = if cluster.is_empty() {
        "default"
    } else {
        cluster
    };
    format!("{scope}|{actor}|{bucket_name}|{cluster}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_principal(dev: &str, key: &str) -> RiskPrincipal {
        RiskPrincipal {
            api_key_id: (!key.is_empty()).then(|| CompactString::from(key)),
            owner_id: Some(CompactString::const_new("user-1")),
            session_id: Some(CompactString::const_new("sess-1")),
            device_id: (!dev.is_empty()).then(|| CompactString::from(dev)),
            client_ip: Some(CompactString::const_new("127.0.0.1")),
        }
    }

    #[test]
    fn hard_rules_policy_supports_single_toggle_and_subfields() {
        let default_p = HardRulesPolicy::from_settings(&BTreeMap::new());
        assert!(default_p.hard_rules_enabled);
        assert!(default_p.is_distill_active());
        assert!(default_p.is_nsfw_active());
        assert!(default_p.is_malicious_active());
        assert!(default_p.is_rpm_active());
        assert!(default_p.is_concurrency_active());
        assert!(default_p.is_duplicate_active());
        assert_eq!(default_p.max_rpm, 120);
        assert_eq!(default_p.max_concurrency, 16);
        assert_eq!(default_p.duplicate_window_sec, 60);
        assert_eq!(default_p.duplicate_max_repeats, 5);

        let mut settings = BTreeMap::new();
        settings.insert(
            "risk_audit_policy".to_owned(),
            serde_json::json!({
                "hard_rules_enabled": false,
                "hard_rules": {
                    "max_rpm": 30,
                    "max_concurrency": 4,
                    "duplicate_window_sec": 45,
                    "duplicate_max_repeats": 3,
                    "nsfw_enabled": true
                }
            }),
        );
        let disabled = HardRulesPolicy::from_settings(&settings);
        assert!(!disabled.hard_rules_enabled);
        assert!(!disabled.is_distill_active());
        assert!(!disabled.is_nsfw_active());
        assert!(!disabled.is_malicious_active());
        assert!(!disabled.is_rpm_active());
        assert!(!disabled.is_concurrency_active());
        assert!(!disabled.is_duplicate_active());
        assert_eq!(disabled.max_rpm, 30);
        assert_eq!(disabled.max_concurrency, 4);
        assert_eq!(disabled.duplicate_window_sec, 45);
        assert_eq!(disabled.duplicate_max_repeats, 3);
    }

    #[test]
    fn rpm_sliding_window_enforces_limit_and_recovers_after_60s() {
        let guard = TrafficGuard::new();
        let policy = HardRulesPolicy {
            max_rpm: 3,
            ..HardRulesPolicy::default()
        };
        let p = test_principal("dev-rpm", "ak-1");
        assert!(guard.check_rpm_at(&p, &policy, 10_000).is_ok());
        assert!(guard.check_rpm_at(&p, &policy, 20_000).is_ok());
        assert!(guard.check_rpm_at(&p, &policy, 30_000).is_ok());
        let rej = guard.check_rpm_at(&p, &policy, 40_000).unwrap_err();
        assert_eq!(rej.http_status, 429);
        assert_eq!(rej.code.as_str(), "rate_limit_exceeded");
        assert_eq!(rej.retry_after_sec, Some(30));

        // After oldest timestamp (10_000) ages past 60s window at 70_001, one slot frees up.
        assert!(guard.check_rpm_at(&p, &policy, 70_001).is_ok());
    }

    #[test]
    fn concurrency_guard_raii_releases_on_drop() {
        let guard = TrafficGuard::new();
        let policy = HardRulesPolicy {
            max_concurrency: 2,
            ..HardRulesPolicy::default()
        };
        let p = test_principal("dev-conc", "ak-1");
        let g1 = guard
            .acquire_concurrency_at(&p, &policy, 1_000)
            .unwrap()
            .unwrap();
        let g2 = guard
            .acquire_concurrency_at(&p, &policy, 1_000)
            .unwrap()
            .unwrap();
        assert_eq!(guard.active_concurrency_for(&p), 2);
        let rej = guard
            .acquire_concurrency_at(&p, &policy, 1_000)
            .unwrap_err();
        assert_eq!(rej.http_status, 429);
        assert_eq!(rej.code.as_str(), "concurrency_limit_exceeded");

        drop(g1);
        assert_eq!(guard.active_concurrency_for(&p), 1);
        let g3 = guard
            .acquire_concurrency_at(&p, &policy, 1_001)
            .unwrap()
            .unwrap();
        assert_eq!(guard.active_concurrency_for(&p), 2);
        drop(g2);
        drop(g3);
        assert_eq!(guard.active_concurrency_for(&p), 0);
    }

    #[test]
    fn duplicate_request_blocks_on_6th_to_100th_and_isolates_family_and_window() {
        let guard = TrafficGuard::new();
        let policy = HardRulesPolicy::default();
        let p = test_principal("dev-dup", "ak-1");

        for i in 0..5 {
            assert!(
                guard
                    .check_duplicate_at(&p, "claude", "Repeat   same prompt", &policy, 1_000 + i)
                    .is_ok(),
                "repeat {} within max_repeats=5 should be allowed",
                i + 1
            );
        }
        for i in 5..100 {
            let rej = guard
                .check_duplicate_at(&p, "claude", "repeat same prompt", &policy, 1_000 + i)
                .unwrap_err();
            assert_eq!(rej.http_status, 400);
            assert_eq!(rej.code.as_str(), "duplicate_request_blocked");
            assert!(rej.no_retry);
        }

        // Different model family or different prompt is unaffected.
        assert!(
            guard
                .check_duplicate_at(&p, "openai", "repeat same prompt", &policy, 2_000)
                .is_ok()
        );
        assert!(
            guard
                .check_duplicate_at(&p, "claude", "different prompt", &policy, 2_000)
                .is_ok()
        );

        // Window expires after 60s -> allowed again.
        assert!(
            guard
                .check_duplicate_at(&p, "claude", "repeat same prompt", &policy, 62_000)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn cpu_digest_and_inline_share_one_duplicate_window() {
        let cpu =
            crate::vm2_engine::DuplicateCpu::new(std::sync::Arc::new(vm2_gate::run::InlineCpu));
        let guard = TrafficGuard::new();
        let policy = HardRulesPolicy::default();
        let p = test_principal("dev-cpu", "key");
        let body =
            serde_json::json!({"messages":[{"role":"user","content":"mixed 中文 ".repeat(12000)}]});
        let digest = cpu.digest(&body, "fallback").await;
        assert!(digest.is_some());
        assert_eq!(digest, duplicate_digest(Some(&body), "fallback"));
        for _ in 0..policy.duplicate_max_repeats {
            guard
                .apply_duplicate_at(&p, "claude", digest.clone(), &policy, 1000)
                .unwrap();
        }
        assert!(
            guard
                .check_duplicate_request_at(&p, "claude", Some(&body), "fallback", &policy, 1001)
                .is_err()
        );
    }

    #[test]
    fn streaming_normalizer_matches_normalize_text_exactly() {
        let samples = [
            "",
            "   \t\n  ",
            "Hello   World\n\tRUST",
            "  a \\   b   \\\\  c  ",
            "\\  ",
            "İstanbul   中文\t\n测试",
        ];
        for s in samples {
            let expected = crate::text_prepare::normalize_text(s);
            let mut h_stream = Sha256::new();
            let non_empty = hash_normalized_text_streaming(&mut h_stream, s);
            assert_eq!(
                non_empty,
                !expected.is_empty(),
                "emptiness mismatch for {s:?}"
            );
            let h_ref = Sha256::digest(expected.as_bytes());
            assert_eq!(
                h_stream.finalize().as_slice(),
                h_ref.as_slice(),
                "digest mismatch for {s:?} (expected {expected:?})"
            );
        }
    }

    #[test]
    fn canonical_ascii_digest_keeps_byte_boundaries_and_escapes() {
        assert!(is_normalized_ascii(b"synthetic question 12 a a"));
        for byte in 0..=127u8 {
            for prefix in ["", "x", "x ", "x\\"] {
                for suffix in ["", " t", "a", "中"] {
                    let s = format!("{prefix}{}{suffix}", char::from(byte));
                    let mut h = Sha256::new();
                    let expected = crate::text_prepare::normalize_text(&s);
                    assert_eq!(
                        hash_normalized_text_streaming(&mut h, &s),
                        !expected.is_empty()
                    );
                    assert_eq!(h.finalize(), Sha256::digest(expected.as_bytes()), "{s:?}");
                }
            }
        }
    }

    #[test]
    fn duplicate_ascii_shortcut_matches_scalar_at_every_lane() {
        for offset in 0..34 {
            for byte in 0..=255 {
                for prior in [b'z', b' ', b'\\'] {
                    let mut bytes = [b'a'; 36];
                    bytes[offset] = prior;
                    bytes[offset + 1] = byte;
                    let expected = bytes[0] != b' '
                        && bytes
                            .iter()
                            .all(|b| b.is_ascii_graphic() && !b.is_ascii_uppercase() || *b == b' ')
                        && !bytes.windows(2).any(|p| p == b"  " || p == b"\\ ");
                    assert_eq!(is_normalized_ascii(&bytes), expected, "{bytes:?}");
                }
            }
        }
    }

    #[test]
    fn duplicate_hash_keeps_whitespace_and_unicode_across_buffer_boundaries() {
        for size in [1022, 1023, 1024, 1025, 2048] {
            for tail in [" \tA", " 中İ文", "\\ \n Z", "🚲 \u{000b}B", "ZZ  "] {
                let input = format!("{}{tail}", "A".repeat(size));
                let mut hash = Sha256::new();
                assert!(hash_normalized_text_streaming(&mut hash, &input));
                assert_eq!(
                    hash.finalize(),
                    Sha256::digest(crate::text_prepare::normalize_text(&input))
                );
            }
        }
    }

    #[test]
    fn duplicate_request_allows_agentic_tool_loops_across_all_four_protocols() {
        let guard = TrafficGuard::new();
        let policy = HardRulesPolicy::default(); // duplicate_max_repeats = 5
        let p = test_principal("dev-agent", "ak-agent");

        // 1. Anthropic Messages: 1 user prompt + 10 tool_use/tool_result steps in 60s (PH24 claude-cli)
        let mut anth_msgs = vec![serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "Fix the production duplicate bug"}]
        })];
        for step in 0..10u64 {
            let body = serde_json::json!({
                "model": "claude-opus-5-5",
                "messages": anth_msgs,
            });
            assert!(
                guard
                    .check_duplicate_request_at(
                        &p,
                        "claude",
                        Some(&body),
                        "Fix the production duplicate bug",
                        &policy,
                        10_000 + step * 3_000
                    )
                    .is_ok(),
                "Anthropic tool step #{step} must NOT be falsely flagged as duplicate"
            );
            anth_msgs.push(serde_json::json!({
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": format!("toolu_{step}"),
                    "name": "Read",
                    "input": {"path": format!("src/file_{step}.rs")}
                }]
            }));
            anth_msgs.push(serde_json::json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": format!("toolu_{step}"),
                    "content": format!("contents of file_{step}.rs")
                }]
            }));
        }

        // Stuck runaway retry of the EXACT same tool_result step 6 times MUST still be blocked.
        let stuck_body = serde_json::json!({
            "model": "claude-opus-5-5",
            "messages": anth_msgs,
        });
        for attempt in 0..5u64 {
            assert!(
                guard
                    .check_duplicate_request_at(
                        &p,
                        "claude",
                        Some(&stuck_body),
                        "Fix the production duplicate bug",
                        &policy,
                        50_000 + attempt * 100
                    )
                    .is_ok()
            );
        }
        let stuck_rej = guard
            .check_duplicate_request_at(
                &p,
                "claude",
                Some(&stuck_body),
                "Fix the production duplicate bug",
                &policy,
                50_600,
            )
            .unwrap_err();
        assert_eq!(stuck_rej.code.as_str(), "duplicate_request_blocked");

        // 2. OpenAI Responses full-history + WebSocket `previous_response_id` delta (PH24 orca_desktop)
        let mut resp_input = vec![serde_json::json!({
            "role": "user",
            "content": [{"type": "input_text", "text": "Inspect repo and run tests"}]
        })];
        for step in 0..10u64 {
            let body = serde_json::json!({
                "model": "gpt-6.3-astra",
                "input": resp_input,
            });
            assert!(
                guard
                    .check_duplicate_request_at(
                        &p,
                        "openai",
                        Some(&body),
                        "Inspect repo and run tests",
                        &policy,
                        10_000 + step * 3_000
                    )
                    .is_ok(),
                "OpenAI Responses full-history tool step #{step} must be allowed"
            );
            resp_input.push(serde_json::json!({
                "type": "function_call",
                "call_id": format!("call_{step}"),
                "name": "exec_command",
                "arguments": format!("{{\"cmd\":\"step {step}\"}}")
            }));
            resp_input.push(serde_json::json!({
                "type": "function_call_output",
                "call_id": format!("call_{step}"),
                "output": format!("stdout_{step}")
            }));
        }
        for step in 0..10u64 {
            let ws_delta = serde_json::json!({
                "model": "gpt-6.3-astra",
                "previous_response_id": format!("resp_{step}"),
                "input": [{
                    "type": "function_call_output",
                    "call_id": format!("ws_call_{step}"),
                    "output": "ok"
                }]
            });
            assert!(
                guard
                    .check_duplicate_request_at(
                        &p,
                        "openai",
                        Some(&ws_delta),
                        "Inspect repo and run tests",
                        &policy,
                        20_000 + step * 1_000
                    )
                    .is_ok(),
                "OpenAI Responses WS delta step #{step} must be allowed"
            );
        }

        // 3. OpenAI Chat `tool_calls` / `role: "tool"`
        let mut chat_msgs = vec![serde_json::json!({"role": "user", "content": "Analyze logs"})];
        for step in 0..10u64 {
            let body = serde_json::json!({"model": "gpt-5.4", "messages": chat_msgs});
            assert!(
                guard
                    .check_duplicate_request_at(
                        &p,
                        "openai",
                        Some(&body),
                        "Analyze logs",
                        &policy,
                        30_000 + step * 1_000
                    )
                    .is_ok(),
                "OpenAI Chat tool step #{step} must be allowed"
            );
            chat_msgs.push(serde_json::json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": format!("tc_{step}"),
                    "type": "function",
                    "function": {"name": "grep", "arguments": format!("{{\"q\":\"{step}\"}}")}
                }]
            }));
            chat_msgs.push(serde_json::json!({
                "role": "tool",
                "tool_call_id": format!("tc_{step}"),
                "content": format!("match_{step}")
            }));
        }

        // 4. Gemini `functionCall` / `functionResponse` (wrapped `request.contents`)
        let mut gem_contents = vec![serde_json::json!({
            "role": "user",
            "parts": [{"text": "Refactor module"}]
        })];
        for step in 0..10u64 {
            let body = serde_json::json!({"request": {"contents": gem_contents}});
            assert!(
                guard
                    .check_duplicate_request_at(
                        &p,
                        "gemini",
                        Some(&body),
                        "Refactor module",
                        &policy,
                        40_000 + step * 1_000
                    )
                    .is_ok(),
                "Gemini tool step #{step} must be allowed"
            );
            gem_contents.push(serde_json::json!({
                "role": "model",
                "parts": [{"functionCall": {"name": "read_file", "args": {"idx": step}}}]
            }));
            gem_contents.push(serde_json::json!({
                "role": "user",
                "parts": [{"functionResponse": {"name": "read_file", "response": {"out": step}}}]
            }));
        }
    }

    #[test]
    fn duplicate_request_allows_multiturn_growth_and_distinct_multimodal_attachments() {
        let guard = TrafficGuard::new();
        let policy = HardRulesPolicy::default();
        let p = test_principal("dev-multi", "ak-multi");

        // 1. Growing multi-turn conversation where user repeatedly types "继续"
        let mut msgs = Vec::new();
        for turn in 0..10u64 {
            msgs.push(serde_json::json!({"role": "user", "content": "继续"}));
            let body = serde_json::json!({"model": "claude-opus-5-5", "messages": msgs});
            assert!(
                guard
                    .check_duplicate_request_at(
                        &p,
                        "claude",
                        Some(&body),
                        "继续",
                        &policy,
                        1_000 + turn * 1_000
                    )
                    .is_ok(),
                "multi-turn continue #{turn} must be allowed"
            );
            msgs.push(serde_json::json!({
                "role": "assistant",
                "content": format!("Part {turn} of explanation")
            }));
        }

        // 2. Identical text prompt with 8 distinct base64 images -> all allowed
        for img_idx in 0..8u64 {
            let body = serde_json::json!({
                "model": "claude-sonnet-5",
                "messages": [{
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "OCR 这张图片"},
                        {
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": "image/png",
                                "data": format!("iVBORw0KGgoAAAANSUhEUgAA_{img_idx}")
                            }
                        }
                    ]
                }]
            });
            assert!(
                guard
                    .check_duplicate_request_at(
                        &p,
                        "claude",
                        Some(&body),
                        "OCR 这张图片",
                        &policy,
                        20_000 + img_idx * 500
                    )
                    .is_ok(),
                "distinct image #{img_idx} must be allowed"
            );
        }

        // 3. Same image + same prompt repeated 6 times -> 6th blocked
        let repeated_img = serde_json::json!({
            "model": "claude-sonnet-5",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "OCR 这张图片"},
                    {
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": "image/png",
                            "data": "IDENTICAL_BASE64_PAYLOAD"
                        }
                    }
                ]
            }]
        });
        for i in 0..5u64 {
            assert!(
                guard
                    .check_duplicate_request_at(
                        &p,
                        "claude",
                        Some(&repeated_img),
                        "OCR 这张图片",
                        &policy,
                        30_000 + i * 100
                    )
                    .is_ok()
            );
        }
        let rej = guard
            .check_duplicate_request_at(
                &p,
                "claude",
                Some(&repeated_img),
                "OCR 这张图片",
                &policy,
                30_600,
            )
            .unwrap_err();
        assert_eq!(rej.code.as_str(), "duplicate_request_blocked");
    }

    #[test]
    fn duplicate_request_blocks_identical_flood_despite_volatile_evasion_fields() {
        let guard = TrafficGuard::new();
        let policy = HardRulesPolicy::default();
        let p = test_principal("dev-spam", "ak-spam");

        for i in 0..20u64 {
            // Rotate temperature, max_tokens, stream, system, cache_control,
            // string vs pure text block, JSON key ordering, and whitespace/casing.
            let body = if i % 2 == 0 {
                serde_json::json!({
                    "model": "claude-opus-5-5",
                    "system": format!("Dynamic timestamp nonce {i}"),
                    "temperature": (i as f64) * 0.01,
                    "max_tokens": 1000 + i,
                    "stream": true,
                    "metadata": {"user_id": format!("u-{i}")},
                    "messages": [{
                        "role": "user",
                        "content": "  EXPLAIN   RUST   OWNERSHIP  "
                    }]
                })
            } else {
                serde_json::json!({
                    "model": "claude-opus-5-5",
                    "system": format!("Another system prompt {i}"),
                    "stream": false,
                    "messages": [{
                        "content": [{
                            "cache_control": {"type": "ephemeral"},
                            "text": "explain rust ownership",
                            "type": "text"
                        }],
                        "role": "user"
                    }]
                })
            };
            let res = guard.check_duplicate_request_at(
                &p,
                "claude-opus-5-5",
                Some(&body),
                "explain rust ownership",
                &policy,
                10_000 + i * 200,
            );
            if i < 5 {
                assert!(res.is_ok(), "attempt #{} should be allowed", i + 1);
            } else {
                let rej = res.expect_err("attempt > 5 must be blocked");
                assert_eq!(rej.http_status, 400);
                assert_eq!(rej.code.as_str(), "duplicate_request_blocked");
            }
        }
    }

    #[test]
    fn duplicate_request_is_counted_per_model_and_session_and_ignores_probes() {
        let guard = TrafficGuard::new();
        let policy = HardRulesPolicy::default();
        let text = "Explain the ownership rules of this Rust module";
        let blocked = |session: &str, model: &str, text: &str| {
            let mut p = test_principal("dev-shared", "ak-shared");
            p.session_id = Some(CompactString::new(session));
            guard
                .check_duplicate_at(&p, model, text, &policy, 10_000)
                .is_err()
        };
        for i in 0..5 {
            assert!(!blocked("sess-a", "claude-opus-5-5", text), "attempt {i}");
        }
        assert!(!blocked("sess-b", "claude-opus-5-5", text));
        assert!(!blocked("sess-a", "claude-sonnet-4-6", text));
        assert!(blocked("sess-a", "Claude-Opus-5-5", text));
        for probe in ["ping", "继续", "说'好'"] {
            for _ in 0..20 {
                assert!(!blocked("sess-a", "claude-opus-5-5", probe), "{probe}");
            }
        }
    }

    #[test]
    fn high_risk_rpm_defaults_off_and_keys_by_cluster_without_device_id() {
        // 1. Default policy has high_risk_rpm OFF and default per-cluster limit = 20.
        let default_policy = HardRulesPolicy::from_settings(&BTreeMap::new());
        assert!(!default_policy.high_risk_rpm_enabled);
        assert!(!default_policy.is_high_risk_rpm_active());
        assert_eq!(default_policy.high_risk_max_rpm, 20);
        assert_eq!(default_policy.high_risk_rpm_window_sec, 60);

        let guard = TrafficGuard::new();
        let mut settings = BTreeMap::new();
        settings.insert(
            "risk_audit_policy".to_owned(),
            serde_json::json!({
                "hard_rules_enabled": true,
                "hard_rules": {
                    "rpm_enabled": false,
                    "high_risk_rpm_enabled": true,
                    "high_risk_max_rpm": 3,
                    "high_risk_rpm_window_sec": 60
                }
            }),
        );
        let policy = HardRulesPolicy::from_settings(&settings);
        assert!(!policy.is_rpm_active());
        assert!(policy.is_high_risk_rpm_active());
        assert_eq!(policy.high_risk_max_rpm, 3);

        // 2. Repeating pipeline template across rotating/distinct session_ids (mirroring live
        //    `kin-gateway`'s always-present `effective_pre_session_id`) AND rotating/missing
        //    Device IDs still shares ONE `tpl:` cluster key.
        let mut p_none = test_principal("", "ak-shared-relay");
        p_none.session_id = Some(CompactString::const_new("derived-sess-01"));
        let mut p_dev1 = test_principal("dev-rot-1", "ak-shared-relay");
        p_dev1.session_id = Some(CompactString::const_new("derived-sess-02"));
        let mut p_dev2 = test_principal("dev-rot-2", "ak-shared-relay");
        p_dev2.session_id = Some(CompactString::const_new("uuid-sess-03"));
        let mut p_dev3 = test_principal("dev-rot-3", "ak-shared-relay");
        p_dev3.session_id = None;

        let bot_body_1 = serde_json::json!({
            "system": "Automated RE harness",
            "messages": [{ "role": "user", "content": "Analyze IDA Hex-Rays pseudocode for sub_4012a0 in challenge_01 and output solve.py" }]
        });
        let bot_body_2 = serde_json::json!({
            "system": "Automated RE harness",
            "messages": [{ "role": "user", "content": "Analyze IDA Hex-Rays pseudocode for sub_4099f0 in challenge_18 and output solve.py" }]
        });
        let c1 = derive_high_risk_cluster_key(&p_none, Some(&bot_body_1), "");
        let c2 = derive_high_risk_cluster_key(&p_dev1, Some(&bot_body_2), "");
        assert_eq!(
            c1, c2,
            "same pipeline template with varying session_id / numeric / hex IDs must hash to the same cluster"
        );
        assert!(c1.starts_with("tpl:"));

        assert!(
            guard
                .check_high_risk_rpm_at(&p_none, "re_ctf_bench", &c1, &policy, 10_000)
                .is_ok()
        );
        assert!(
            guard
                .check_high_risk_rpm_at(&p_dev1, "re_ctf_bench", &c2, &policy, 20_000)
                .is_ok()
        );
        assert!(
            guard
                .check_high_risk_rpm_at(&p_dev2, "re_ctf_bench", &c1, &policy, 30_000)
                .is_ok()
        );
        let rej = guard
            .check_high_risk_rpm_at(&p_dev3, "re_ctf_bench", &c2, &policy, 40_000)
            .unwrap_err();
        assert_eq!(rej.http_status, 429);
        assert_eq!(rej.code.as_str(), "high_risk_rpm_exceeded");
        assert_eq!(rej.retry_after_sec, Some(30));
        assert!(rej.message.contains("请 30 秒后重试"));

        // 3. Another user on the SAME shared API key with a different template (even with a
        //    session_id) gets a distinct `tpl:` cluster and is NEVER throttled; `sess:` fallback
        //    is used only when both system harness and user text are empty.
        let other_user_body = serde_json::json!({
            "messages": [{ "role": "user", "content": "Help audit this legacy ELF binary from IDA Pro; write solve.py to verify checksum." }]
        });
        let mut p_user_b = test_principal("", "ak-shared-relay");
        p_user_b.session_id = Some(CompactString::const_new("sess-user-b"));
        let other_cluster = derive_high_risk_cluster_key(&p_user_b, Some(&other_user_body), "");
        assert!(other_cluster.starts_with("tpl:"));
        assert_ne!(other_cluster, c1);
        assert!(
            guard
                .check_high_risk_rpm_at(&p_user_b, "re_ctf_bench", &other_cluster, &policy, 40_000)
                .is_ok()
        );

        let empty_sess = derive_high_risk_cluster_key(&p_user_b, None, "");
        assert!(empty_sess.starts_with("sess:"));
        assert!(
            guard
                .check_high_risk_rpm_at(&p_user_b, "re_ctf_bench", &empty_sess, &policy, 40_000)
                .is_ok()
        );

        // 4. Different bucket or different API key is isolated; window recovers at 70_001.
        assert!(
            guard
                .check_high_risk_rpm_at(&p_dev3, "distill_eval_pipeline", &c1, &policy, 40_000)
                .is_ok()
        );
        let mut other_key = test_principal("", "ak-other");
        other_key.session_id = None;
        assert!(
            guard
                .check_high_risk_rpm_at(&other_key, "re_ctf_bench", &c1, &policy, 40_000)
                .is_ok()
        );
        assert!(
            guard
                .check_high_risk_rpm_at(&p_none, "re_ctf_bench", &c1, &policy, 70_001)
                .is_ok()
        );
    }
}
