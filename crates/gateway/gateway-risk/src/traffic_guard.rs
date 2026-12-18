use crate::text_prepare::normalize_text;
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
pub const DEFAULT_MAX_CONCURRENCY: usize = 16;
pub const MAX_CONFIGURABLE_CONCURRENCY: usize = 10_000;
pub const DEFAULT_DUPLICATE_WINDOW_SEC: u64 = 60;
pub const MAX_DUPLICATE_WINDOW_SEC: u64 = 3_600;
pub const DEFAULT_DUPLICATE_MAX_REPEATS: usize = 5;
pub const MAX_DUPLICATE_REPEATS: usize = 1_000;

const RPM_WINDOW_MS: u64 = 60_000;
const MAX_RPM_BUCKETS: usize = 16_384;
const MAX_CONCURRENCY_KEYS: usize = 16_384;
const MAX_DUPLICATE_BUCKETS: usize = 32_768;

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
/// - Duplicate request flood detection over `(principal, device/key, model_family, normalized_user_text_sha256)` (`400 duplicate_request_blocked`)
pub struct TrafficGuard {
    rpm_windows: DashMap<String, SlidingWindowBucket>,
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
            .field("concurrency_keys", &self.concurrency.len())
            .field("duplicate_buckets", &self.duplicate_windows.len())
            .finish()
    }
}

impl TrafficGuard {
    pub fn new() -> Self {
        Self {
            rpm_windows: DashMap::new(),
            concurrency: DashMap::new(),
            duplicate_windows: DashMap::new(),
        }
    }

    pub fn clear(&self) {
        self.rpm_windows.clear();
        self.concurrency.clear();
        self.duplicate_windows.clear();
    }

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

    pub fn check_duplicate_at(
        &self,
        principal: &RiskPrincipal,
        model_family: &str,
        user_text: &str,
        policy: &HardRulesPolicy,
        now_ms: u64,
    ) -> Result<(), TrafficRejection> {
        if !policy.is_duplicate_active() {
            return Ok(());
        }
        let norm = normalize_text(user_text);
        if norm.is_empty() {
            return Ok(());
        }
        let text_hash = hex::encode(Sha256::digest(norm.as_bytes()));
        let key = format!(
            "{}|{}|{}",
            traffic_subject_key(principal),
            model_family.trim().to_ascii_lowercase(),
            text_hash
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
}
