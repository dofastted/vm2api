//! Diff-only multi-turn sanitizer prefix cache + Layer-1 stateless block cache (SSOT).
//!
//! Byte-for-byte parity with Node `src/lib/protocol/sanitizer-prefix-cache.mjs` (`v1.5.154`, PR #3098)
//! and validated against the shared golden fixture `test/fixtures/sanitizer-prefix-cache-golden.json`.
//!
//! Design invariants:
//! 1. Volatile `cache_control` immunity: [`strip_volatile_cache_control`] recursively removes
//!    `cache_control` keys without mutating the input before SHA-256 hashing
//!    (`sha256_hex16_strip_cache_control`), and [`reattach_cache_control`] syncs the caller's
//!    current `cache_control` markers onto cached `Override` segments so moving Anthropic cache
//!    breakpoints never causes a miss or leaks stale breakpoints.
//! 2. Diff-only zero-image hoarding: unchanged segments are stored as lightweight `Passthrough`
//!    metadata (`96` bytes, `sanitized = None` — base64 images and large tool outputs are never
//!    copied into memory). Mutated segments store `Override` bounded by
//!    [`SANITIZER_MAX_ENTRY_BYTES`] (`512 KiB`), falling back to deterministic rescan when exceeded.
//! 3. KV-cache lock across hot-reloads: once a session prefix (`system`, `tools`, `turns[0..k-1]`)
//!    is confirmed upstream, matching `raw_digest` entries are reused byte-for-byte even if
//!    `policy_digest` changes mid-session, while newly appended or edited tail turns (`k..N-1`)
//!    and brand-new sessions use the live policy.
//! 4. Two-stage commit (`prepare` -> `confirm`): failed or aborted upstream attempts never mutate
//!    or pollute confirmed session snapshots or Layer-1 shared blocks.
//! 5. Hard-exempt channels ([`SanitizerChannel::OfficialCcPassthrough`],
//!    [`SanitizerChannel::AnthropicDirect`], [`SanitizerChannel::GoogleDirect`],
//!    [`SanitizerChannel::OfficialAgyCli`]) 100% skip sanitization and never read or write the cache.

use crate::crypto_util::{hex_encode_lower, sha256};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

pub const SANITIZER_DIGEST_ALGO: &str = "sha256_hex16_strip_cache_control";
pub const SANITIZER_SESSION_IDLE_MS: u64 = 60 * 60_000;
pub const SANITIZER_MAX_SESSIONS: usize = 10_000;
pub const SANITIZER_MAX_STORE_BYTES: usize = 32 * 1024 * 1024;
pub const SANITIZER_MAX_SHARED_BYTES: usize = 16 * 1024 * 1024;
pub const SANITIZER_MAX_SHARED_ENTRIES: usize = 4_096;
pub const SANITIZER_MAX_ENTRY_BYTES: usize = 512 * 1024;

const PASSTHROUGH_META_BYTES: usize = 96;
const OVERRIDE_META_BYTES: usize = 160;
const SESSION_BASE_BYTES: usize = 128;

/// Normalized sanitizer state carried across prefix segments (e.g. `codemodeRemaining`).
pub type SanitizerState = BTreeMap<String, Value>;

/// Traffic channel classification for sanitizer prefix cache hard-exemption boundary (SSOT).
///
/// The four hard-exempt channels (`OfficialCcPassthrough`, `AnthropicDirect`, `GoogleDirect`,
/// `OfficialAgyCli`) MUST 100% skip sanitization and never read or write the prefix cache.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SanitizerChannel {
    ManagedThirdParty,
    AntigravityManaged,
    OfficialCcPassthrough,
    AnthropicDirect,
    GoogleDirect,
    OfficialAgyCli,
}

impl SanitizerChannel {
    /// Returns `true` for the four hard-exempt channels that must 100% bypass sanitization
    /// and never touch the prefix cache (0 reads, 0 writes, 0 stats mutations).
    pub const fn is_exempt(self) -> bool {
        matches!(
            self,
            Self::OfficialCcPassthrough
                | Self::AnthropicDirect
                | Self::GoogleDirect
                | Self::OfficialAgyCli
        )
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ManagedThirdParty => "managed_third_party",
            Self::AntigravityManaged => "antigravity_managed",
            Self::OfficialCcPassthrough => "official_cc_passthrough",
            Self::AnthropicDirect => "anthropic_direct",
            Self::GoogleDirect => "google_direct",
            Self::OfficialAgyCli => "official_agy_cli",
        }
    }

    /// Classify an Anthropic `/v1/messages` ingress request (mirrors `handle-protocol.mjs`).
    pub const fn from_anthropic_ingress(
        anthropic_direct: bool,
        official_traffic: bool,
        official_passthrough: bool,
        strict_passthrough: bool,
    ) -> Self {
        if anthropic_direct {
            Self::AnthropicDirect
        } else if official_traffic || official_passthrough || strict_passthrough {
            Self::OfficialCcPassthrough
        } else {
            Self::ManagedThirdParty
        }
    }

    /// Classify a Gemini / Antigravity ingress request.
    pub const fn from_gemini_ingress(google_direct: bool, official_agy_cli: bool) -> Self {
        if google_direct {
            Self::GoogleDirect
        } else if official_agy_cli {
            Self::OfficialAgyCli
        } else {
            Self::AntigravityManaged
        }
    }
}

/// Recursively strip all `cache_control` keys from JSON objects without mutating `value`.
pub fn strip_volatile_cache_control(value: &Value) -> Value {
    match value {
        Value::Array(items) => {
            Value::Array(items.iter().map(strip_volatile_cache_control).collect())
        }
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if k == "cache_control" {
                    continue;
                }
                out.insert(k.clone(), strip_volatile_cache_control(v));
            }
            Value::Object(out)
        }
        _ => value.clone(),
    }
}

/// Synchronize `cache_control` markers from `raw_caller` onto `sanitized` without mutating inputs.
///
/// - Removes any stale `cache_control` stored in `sanitized` when `raw_caller` no longer carries it.
/// - Attaches `raw_caller`'s current `cache_control` at matching structural positions.
pub fn reattach_cache_control(sanitized: &Value, raw_caller: &Value) -> Value {
    match sanitized {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => sanitized.clone(),
        Value::Array(s_arr) => match raw_caller {
            Value::Array(r_arr) if s_arr.len() == r_arr.len() => Value::Array(
                s_arr
                    .iter()
                    .zip(r_arr.iter())
                    .map(|(s, r)| reattach_cache_control(s, r))
                    .collect(),
            ),
            _ => strip_volatile_cache_control(sanitized),
        },
        Value::Object(s_obj) => match raw_caller {
            Value::Object(r_obj) => {
                let mut out = Map::with_capacity(s_obj.len() + 1);
                for (k, v) in s_obj {
                    if k == "cache_control" {
                        continue;
                    }
                    let aligned = if v.is_object() || v.is_array() {
                        match r_obj.get(k) {
                            Some(raw_child) => reattach_cache_control(v, raw_child),
                            None => strip_volatile_cache_control(v),
                        }
                    } else {
                        v.clone()
                    };
                    out.insert(k.clone(), aligned);
                }
                if let Some(cc) = r_obj.get("cache_control") {
                    out.insert("cache_control".to_owned(), cc.clone());
                }
                Value::Object(out)
            }
            _ => strip_volatile_cache_control(sanitized),
        },
    }
}

fn canonicalize_for_digest(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_for_digest).collect()),
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            // Match JS `Array.prototype.sort()` (UTF-16 code unit lexicographical order).
            entries.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
            let mut out = Map::with_capacity(entries.len());
            for (k, v) in entries {
                out.insert(k.clone(), canonicalize_for_digest(v));
            }
            Value::Object(out)
        }
        _ => value.clone(),
    }
}

fn sha256_hex16(bytes: &[u8]) -> String {
    let digest = sha256(bytes);
    hex_encode_lower(&digest[..8])
}

/// Compute deterministic 16-hex SHA-256 digest of `value` after stripping volatile `cache_control`
/// keys. Byte-for-byte identical to Node `computeSegmentDigest` (`sha256_hex16_strip_cache_control`).
pub fn compute_segment_digest(value: &Value) -> String {
    let clean = strip_volatile_cache_control(value);
    let serialized = serde_json::to_string(&clean).unwrap_or_else(|_| "null".to_owned());
    sha256_hex16(serialized.as_bytes())
}

/// Compute deterministic 16-hex SHA-256 digest of a sanitizer policy/configuration value with
/// canonical lexicographical key ordering.
pub fn compute_policy_digest(policy: &Value) -> String {
    let canonical = canonicalize_for_digest(policy);
    let serialized = serde_json::to_string(&canonical).unwrap_or_else(|_| "null".to_owned());
    sha256_hex16(serialized.as_bytes())
}

fn normalize_state(state: Option<&SanitizerState>) -> Option<SanitizerState> {
    let map = state?;
    if map.is_empty() {
        None
    } else {
        Some(map.clone())
    }
}

fn states_match(expected_in: Option<&SanitizerState>, actual: Option<&SanitizerState>) -> bool {
    match (expected_in, actual) {
        (None, None) => true,
        (Some(a), None) => a.is_empty(),
        (None, Some(b)) => b.is_empty(),
        (Some(a), Some(b)) => a == b,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentMode {
    Passthrough,
    Override,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HitSource {
    Session,
    Shared,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CustomMatchRecord {
    pub id: String,
    pub label: String,
    pub scope: String,
    pub match_count: usize,
    pub locations: Vec<String>,
}

/// Diff-only cache record for a single sanitized segment (`system`, `tools`, or `turns[i]`).
///
/// For `SegmentMode::Passthrough`, `sanitized` is always `None` and `bytes` is
/// `PASSTHROUGH_META_BYTES` plus operator indices, with no retained image/text payload.
#[derive(Clone, Debug, PartialEq)]
pub struct SegmentRecord {
    pub raw_digest: String,
    /// Per-attempt operator positions belong to the frozen system segment, including
    /// passthrough segments. The cached payload already holds the actual text.
    pub gateway_injected_system_indices: Box<[usize]>,
    pub mode: SegmentMode,
    pub sanitized: Option<Value>,
    pub state_in: Option<SanitizerState>,
    pub state_after: Option<SanitizerState>,
    pub rules_applied: Vec<String>,
    pub scopes_touched: Vec<String>,
    pub custom_matches: Vec<CustomMatchRecord>,
    pub cleaned_count: usize,
    pub bytes: usize,
}

/// Input parameters for building a diff-only [`SegmentRecord`].
#[derive(Clone, Debug)]
pub struct BuildSegmentRecordInput<'a> {
    pub raw_digest: &'a str,
    pub raw_value: Option<&'a Value>,
    pub sanitized_value: &'a Value,
    pub changed: Option<bool>,
    pub state_in: Option<&'a SanitizerState>,
    pub state_after: Option<&'a SanitizerState>,
    pub rules_applied: Vec<String>,
    pub scopes_touched: Vec<String>,
    pub custom_matches: Vec<CustomMatchRecord>,
    pub cleaned_count: usize,
    pub max_entry_bytes: usize,
}

impl<'a> BuildSegmentRecordInput<'a> {
    pub fn new(raw_digest: &'a str, sanitized_value: &'a Value) -> Self {
        Self {
            raw_digest,
            raw_value: None,
            sanitized_value,
            changed: None,
            state_in: None,
            state_after: None,
            rules_applied: Vec::new(),
            scopes_touched: Vec::new(),
            custom_matches: Vec::new(),
            cleaned_count: 0,
            max_entry_bytes: SANITIZER_MAX_ENTRY_BYTES,
        }
    }
}

/// Materialize a cached segment record against the caller's current raw segment:
/// - `Passthrough`: returns `raw_caller.clone()` (preserving caller `cache_control` and untouched payload).
/// - `Override`: returns cached `sanitized` with `raw_caller`'s current `cache_control` markers synced.
pub fn materialize_cached_segment(record: Option<&SegmentRecord>, raw_caller: &Value) -> Value {
    let Some(rec) = record else {
        return raw_caller.clone();
    };
    match rec.mode {
        SegmentMode::Passthrough => raw_caller.clone(),
        SegmentMode::Override => {
            let cached = rec.sanitized.as_ref().unwrap_or(&Value::Null);
            reattach_cache_control(cached, raw_caller)
        }
    }
}

/// Replay a cached segment's recorded telemetry into active sanitizer pass accumulators.
pub fn replay_cached_segment_telemetry(
    record: Option<&SegmentRecord>,
    rules_applied: Option<&mut BTreeSet<String>>,
    scopes_touched: Option<&mut BTreeSet<String>>,
    custom_matches: Option<&mut BTreeMap<String, CustomMatchRecord>>,
) -> usize {
    let Some(rec) = record else {
        return 0;
    };
    if let Some(rules) = rules_applied {
        for r in &rec.rules_applied {
            rules.insert(r.clone());
        }
    }
    if let Some(scopes) = scopes_touched {
        for s in &rec.scopes_touched {
            scopes.insert(s.clone());
        }
    }
    if let Some(tracker) = custom_matches {
        for m in &rec.custom_matches {
            if let Some(prev) = tracker.get_mut(&m.id) {
                prev.match_count += m.match_count;
                for loc in &m.locations {
                    if !prev.locations.contains(loc) {
                        prev.locations.push(loc.clone());
                    }
                }
            } else {
                tracker.insert(m.id.clone(), m.clone());
            }
        }
    }
    rec.cleaned_count
}

/// Optional per-call or store-wide capacity & TTL overrides.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SanitizerPrefixLimits {
    #[serde(alias = "idleMs")]
    pub idle_ms: Option<u64>,
    #[serde(alias = "maxSessions")]
    pub max_sessions: Option<usize>,
    #[serde(alias = "maxStoreBytes")]
    pub max_store_bytes: Option<usize>,
    #[serde(alias = "maxSharedBytes")]
    pub max_shared_bytes: Option<usize>,
    #[serde(alias = "maxSharedEntries")]
    pub max_shared_entries: Option<usize>,
    #[serde(alias = "maxEntryBytes")]
    pub max_entry_bytes: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct EffectiveLimits {
    idle_ms: u64,
    max_sessions: usize,
    max_store_bytes: usize,
    max_shared_bytes: usize,
    max_shared_entries: usize,
    max_entry_bytes: usize,
}

impl Default for EffectiveLimits {
    fn default() -> Self {
        Self {
            idle_ms: SANITIZER_SESSION_IDLE_MS,
            max_sessions: SANITIZER_MAX_SESSIONS,
            max_store_bytes: SANITIZER_MAX_STORE_BYTES,
            max_shared_bytes: SANITIZER_MAX_SHARED_BYTES,
            max_shared_entries: SANITIZER_MAX_SHARED_ENTRIES,
            max_entry_bytes: SANITIZER_MAX_ENTRY_BYTES,
        }
    }
}

impl EffectiveLimits {
    fn resolve(limits: Option<SanitizerPrefixLimits>, defaults: Self) -> Self {
        let Some(l) = limits else {
            return defaults;
        };
        Self {
            idle_ms: l.idle_ms.filter(|&v| v > 0).unwrap_or(defaults.idle_ms),
            max_sessions: l
                .max_sessions
                .filter(|&v| v > 0)
                .unwrap_or(defaults.max_sessions),
            max_store_bytes: l
                .max_store_bytes
                .filter(|&v| v > 0)
                .unwrap_or(defaults.max_store_bytes),
            max_shared_bytes: l.max_shared_bytes.unwrap_or(defaults.max_shared_bytes),
            max_shared_entries: l.max_shared_entries.unwrap_or(defaults.max_shared_entries),
            max_entry_bytes: l
                .max_entry_bytes
                .filter(|&v| v > 0)
                .unwrap_or(defaults.max_entry_bytes),
        }
    }
}

/// Runtime observability statistics (exact field parity with Node `getSanitizerPrefixCacheStats`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SanitizerPrefixCacheStats {
    pub sessions: usize,
    pub session_bytes: usize,
    pub shared_blocks: usize,
    pub shared_bytes: usize,
    pub system_hits: u64,
    pub system_shared_hits: u64,
    pub system_misses: u64,
    pub tools_hits: u64,
    pub tools_shared_hits: u64,
    pub tools_misses: u64,
    pub turns_reused: u64,
    pub turns_scanned: u64,
    pub commits: u64,
    pub evictions_lru: u64,
    pub evictions_expired: u64,
    pub oversized_skips: u64,
}

/// Confirmed session snapshot stored in the LRU pool.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionSnapshot {
    pub namespace: String,
    pub session_key: String,
    pub policy_digest: String,
    pub system: Option<Arc<SegmentRecord>>,
    pub tools: Option<Arc<SegmentRecord>>,
    pub turns: Vec<Arc<SegmentRecord>>,
    pub bytes: usize,
    pub at_ms: u64,
}

#[derive(Clone, Debug)]
struct SharedBlockEntry {
    record: Arc<SegmentRecord>,
    at_ms: u64,
    bytes: usize,
}

/// Insertion-order LRU map backed by `HashMap` + `VecDeque` (same pattern as
/// `ConversationCacheTtlPin` in `body_prep.rs`), mirroring JS `Map` iteration/eviction order.
#[derive(Debug)]
struct LruMap<V> {
    entries: HashMap<String, V>,
    order: VecDeque<String>,
}

impl<V> Default for LruMap<V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl<V> LruMap<V> {
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn get(&self, key: &str) -> Option<&V> {
        self.entries.get(key)
    }

    fn front(&self) -> Option<(&String, &V)> {
        let key = self.order.front()?;
        let val = self.entries.get(key)?;
        Some((key, val))
    }

    fn touch(&mut self, key: &str) {
        if self.entries.contains_key(key) {
            self.order.retain(|k| k != key);
            self.order.push_back(key.to_owned());
        }
    }

    fn insert(&mut self, key: String, val: V) -> Option<V> {
        let prev = self.entries.insert(key.clone(), val);
        if prev.is_some() {
            self.order.retain(|k| k != &key);
        }
        self.order.push_back(key);
        prev
    }

    fn remove(&mut self, key: &str) -> Option<V> {
        let removed = self.entries.remove(key)?;
        self.order.retain(|k| k != key);
        Some(removed)
    }

    fn pop_front(&mut self) -> Option<(String, V)> {
        while let Some(oldest_key) = self.order.pop_front() {
            if let Some(val) = self.entries.remove(&oldest_key) {
                return Some((oldest_key, val));
            }
        }
        None
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

/// Request arguments for [`SanitizerPrefixCache::prepare`].
#[derive(Clone, Debug)]
pub struct PreparePrefixRequest<'a> {
    pub system_digest: Option<&'a str>,
    pub tools_digest: Option<&'a str>,
    pub turn_digests: &'a [String],
    pub policy_digest: &'a str,
    pub initial_state: Option<&'a SanitizerState>,
    pub now_ms: u64,
    pub limits: Option<SanitizerPrefixLimits>,
}

/// Matched prefix turns and carried state immediately preceding the tail to be scanned.
#[derive(Clone, Debug, PartialEq)]
pub struct TurnPrefixMatch {
    pub matched_turn_count: usize,
    pub matched_turns: Vec<Arc<SegmentRecord>>,
    pub state_before_tail: Option<SanitizerState>,
}

/// Result of Stage-1 read-only [`SanitizerPrefixCache::prepare`].
#[derive(Clone, Debug)]
pub struct PreparedSanitizerPrefix {
    pub has_session_snapshot: bool,
    pub system_hit: Option<Arc<SegmentRecord>>,
    pub system_hit_source: Option<HitSource>,
    pub tools_hit: Option<Arc<SegmentRecord>>,
    pub tools_hit_source: Option<HitSource>,
    pub matched_turn_count: usize,
    pub matched_turns: Vec<Arc<SegmentRecord>>,
    pub state_before_tail: Option<SanitizerState>,
    pub commit_builder: SanitizerPrefixCommitBuilder,
    snapshot_turns: Option<Vec<Arc<SegmentRecord>>>,
}

impl PreparedSanitizerPrefix {
    /// Resolve matching prefix turns given the post-system sanitizer state (e.g. after scanning a
    /// missed `system` block that consumed part of `codemodeRemaining`).
    pub fn resolve_turn_prefix(
        &self,
        state_after_system: Option<&SanitizerState>,
        turn_digests: &[String],
    ) -> TurnPrefixMatch {
        match &self.snapshot_turns {
            Some(turns) => compute_matched_turns(turns, turn_digests, state_after_system),
            None => TurnPrefixMatch {
                matched_turn_count: 0,
                matched_turns: Vec::new(),
                state_before_tail: normalize_state(state_after_system),
            },
        }
    }
}

/// Builder staged during Stage-1 sanitization to assemble an unconfirmed [`SanitizerPrefixCommit`].
#[derive(Clone, Debug)]
pub struct SanitizerPrefixCommitBuilder {
    namespace: String,
    session_key: String,
    storage_key: String,
    policy_digest: String,
    system_hit_source: Option<HitSource>,
    tools_hit_source: Option<HitSource>,
    staged_system: Option<Arc<SegmentRecord>>,
    staged_system_shareable: bool,
    staged_tools: Option<Arc<SegmentRecord>>,
    staged_tools_shareable: bool,
    staged_turns: Vec<Arc<SegmentRecord>>,
    turns_chain_broken: bool,
    accounted_turn_stats: bool,
    limits: EffectiveLimits,
}

impl SanitizerPrefixCommitBuilder {
    pub const fn max_entry_bytes(&self) -> usize {
        self.limits.max_entry_bytes
    }

    pub fn set_system(&mut self, record: Option<Arc<SegmentRecord>>, shareable: bool) {
        self.staged_system_shareable = record.is_some()
            && shareable
            && self.system_hit_source.is_none()
            && !self.policy_digest.is_empty();
        self.staged_system = record;
    }

    pub fn set_tools(&mut self, record: Option<Arc<SegmentRecord>>, shareable: bool) {
        self.staged_tools_shareable = record.is_some()
            && shareable
            && self.tools_hit_source.is_none()
            && !self.policy_digest.is_empty();
        self.staged_tools = record;
    }

    pub fn add_turn(&mut self, record: Option<Arc<SegmentRecord>>) -> bool {
        if self.turns_chain_broken {
            return false;
        }
        let Some(rec) = record else {
            self.turns_chain_broken = true;
            return false;
        };
        self.staged_turns.push(rec);
        true
    }

    pub fn stop_turns(&mut self) {
        self.turns_chain_broken = true;
    }

    /// Account turn reuse/scan metrics once per prepared request (idempotent).
    pub fn record_turn_metrics(
        &mut self,
        cache: &mut SanitizerPrefixCache,
        reused_count: usize,
        scanned_count: usize,
    ) {
        if self.accounted_turn_stats {
            return;
        }
        self.accounted_turn_stats = true;
        cache.stats.turns_reused += reused_count as u64;
        cache.stats.turns_scanned += scanned_count as u64;
    }

    /// Build an unconfirmed commit handle for Stage-2 [`SanitizerPrefixCache::confirm`].
    pub fn build(&self) -> SanitizerPrefixCommit {
        let mut bytes = SESSION_BASE_BYTES;
        if let Some(sys) = &self.staged_system {
            bytes += if sys.bytes > 0 {
                sys.bytes
            } else {
                PASSTHROUGH_META_BYTES
            };
        }
        if let Some(tools) = &self.staged_tools {
            bytes += if tools.bytes > 0 {
                tools.bytes
            } else {
                PASSTHROUGH_META_BYTES
            };
        }
        for turn in &self.staged_turns {
            bytes += if turn.bytes > 0 {
                turn.bytes
            } else {
                PASSTHROUGH_META_BYTES
            };
        }
        SanitizerPrefixCommit {
            namespace: self.namespace.clone(),
            session_key: self.session_key.clone(),
            storage_key: self.storage_key.clone(),
            policy_digest: self.policy_digest.clone(),
            system: self.staged_system.clone(),
            system_shareable: self.staged_system_shareable,
            tools: self.staged_tools.clone(),
            tools_shareable: self.staged_tools_shareable,
            turns: self.staged_turns.clone(),
            bytes,
            limits: self.limits,
            confirmed: false,
        }
    }
}

/// Unconfirmed two-stage commit handle produced by [`SanitizerPrefixCommitBuilder::build`].
///
/// Must ONLY be passed to [`SanitizerPrefixCache::confirm`] after the upstream attempt succeeds
/// (`verified`). Dropping without calling `confirm` leaves the cache completely untouched.
#[derive(Clone, Debug)]
pub struct SanitizerPrefixCommit {
    pub namespace: String,
    pub session_key: String,
    storage_key: String,
    pub policy_digest: String,
    pub system: Option<Arc<SegmentRecord>>,
    system_shareable: bool,
    pub tools: Option<Arc<SegmentRecord>>,
    tools_shareable: bool,
    pub turns: Vec<Arc<SegmentRecord>>,
    pub bytes: usize,
    limits: EffectiveLimits,
    confirmed: bool,
}

impl SanitizerPrefixCommit {
    pub const fn is_confirmed(&self) -> bool {
        self.confirmed
    }
}

/// Diff-only multi-turn sanitizer prefix cache + Layer-1 shared block cache store.
#[derive(Debug)]
pub struct SanitizerPrefixCache {
    defaults: EffectiveLimits,
    sessions: LruMap<SessionSnapshot>,
    shared_blocks: LruMap<SharedBlockEntry>,
    total_session_bytes: usize,
    total_shared_bytes: usize,
    stats: SanitizerPrefixCacheStats,
}

impl Default for SanitizerPrefixCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SanitizerPrefixCache {
    pub fn new() -> Self {
        Self::with_limits(SanitizerPrefixLimits::default())
    }

    pub fn with_limits(limits: SanitizerPrefixLimits) -> Self {
        Self {
            defaults: EffectiveLimits::resolve(Some(limits), EffectiveLimits::default()),
            sessions: LruMap::default(),
            shared_blocks: LruMap::default(),
            total_session_bytes: 0,
            total_shared_bytes: 0,
            stats: SanitizerPrefixCacheStats::default(),
        }
    }

    /// Build a diff-only [`SegmentRecord`].
    ///
    /// - Returns a `Passthrough` record (`sanitized = None`, `bytes = 96`) when unchanged.
    /// - Returns an `Override` record when mutated and within `max_entry_bytes` (`512 KiB` default).
    /// - Returns `None` and increments `oversized_skips` when serialized UTF-8 payload exceeds
    ///   `max_entry_bytes`, prompting the caller to fall back to deterministic rescan.
    pub fn build_segment_record(
        &mut self,
        input: BuildSegmentRecordInput<'_>,
    ) -> Option<Arc<SegmentRecord>> {
        self.build_segment_record_with_origins(input, &[])
    }

    pub fn build_segment_record_with_origins(
        &mut self,
        input: BuildSegmentRecordInput<'_>,
        operator_indices: &[usize],
    ) -> Option<Arc<SegmentRecord>> {
        if input.raw_digest.is_empty() {
            return None;
        }
        let clean_sanitized = strip_volatile_cache_control(input.sanitized_value);
        let is_changed = match input.changed {
            Some(c) => c,
            None => match input.raw_value {
                Some(raw) => {
                    let clean_raw = strip_volatile_cache_control(raw);
                    serde_json::to_string(&clean_sanitized).ok()
                        != serde_json::to_string(&clean_raw).ok()
                }
                None => true,
            },
        };

        let norm_state_in = normalize_state(input.state_in);
        let norm_state_after = normalize_state(input.state_after);
        let norm_rules: Vec<String> = input
            .rules_applied
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        let norm_scopes: Vec<String> = input
            .scopes_touched
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        let norm_custom: Vec<CustomMatchRecord> = input
            .custom_matches
            .into_iter()
            .filter(|m| !m.id.is_empty() && m.match_count > 0)
            .map(|mut m| {
                m.locations.retain(|loc| !loc.is_empty());
                m
            })
            .collect();

        let origin_bytes = std::mem::size_of_val(operator_indices);
        if !is_changed {
            return Some(Arc::new(SegmentRecord {
                raw_digest: input.raw_digest.to_owned(),
                gateway_injected_system_indices: operator_indices.into(),
                mode: SegmentMode::Passthrough,
                sanitized: None,
                state_in: norm_state_in,
                state_after: norm_state_after,
                rules_applied: norm_rules,
                scopes_touched: norm_scopes,
                custom_matches: norm_custom,
                cleaned_count: input.cleaned_count,
                bytes: PASSTHROUGH_META_BYTES + origin_bytes,
            }));
        }

        let serialized =
            serde_json::to_string(&clean_sanitized).unwrap_or_else(|_| "null".to_owned());
        let payload_bytes = serialized.len() + origin_bytes;
        let max_entry_bytes = if input.max_entry_bytes > 0 {
            input.max_entry_bytes
        } else {
            self.defaults.max_entry_bytes
        };
        if payload_bytes > max_entry_bytes {
            self.stats.oversized_skips += 1;
            return None;
        }

        Some(Arc::new(SegmentRecord {
            raw_digest: input.raw_digest.to_owned(),
            gateway_injected_system_indices: operator_indices.into(),
            mode: SegmentMode::Override,
            sanitized: Some(clean_sanitized),
            state_in: norm_state_in,
            state_after: norm_state_after,
            rules_applied: norm_rules,
            scopes_touched: norm_scopes,
            custom_matches: norm_custom,
            cleaned_count: input.cleaned_count,
            bytes: OVERRIDE_META_BYTES + payload_bytes,
        }))
    }

    /// Channel-guarded Stage-1 `prepare`: hard-exempt channels immediately return `None` with
    /// zero cache reads, zero LRU touches, and zero stats mutations.
    pub fn prepare_for_channel(
        &mut self,
        channel: SanitizerChannel,
        namespace: &str,
        session_key: &str,
        req: PreparePrefixRequest<'_>,
    ) -> Option<PreparedSanitizerPrefix> {
        if channel.is_exempt() {
            return None;
        }
        self.prepare(namespace, session_key, req)
    }

    /// Stage-1 read-only inspection of confirmed session prefix + Layer-1 shared block cache.
    /// Never writes or overwrites confirmed session snapshots or shared blocks.
    pub fn prepare(
        &mut self,
        namespace: &str,
        session_key: &str,
        req: PreparePrefixRequest<'_>,
    ) -> Option<PreparedSanitizerPrefix> {
        let eff_limits = EffectiveLimits::resolve(req.limits, self.defaults);
        let storage_key = make_session_storage_key(namespace, session_key)?;

        let mut snapshot = self.sessions.get(&storage_key).cloned();
        if let Some(ref snap) = snapshot {
            if is_expired(req.now_ms, snap.at_ms, eff_limits.idle_ms) {
                if let Some(removed) = self.sessions.remove(&storage_key) {
                    self.total_session_bytes =
                        self.total_session_bytes.saturating_sub(removed.bytes);
                    self.stats.evictions_expired += 1;
                }
                snapshot = None;
            } else {
                // Refresh LRU order on read without mutating `at_ms`.
                self.sessions.touch(&storage_key);
            }
        }

        let norm_initial = normalize_state(req.initial_state);

        let mut system_hit: Option<Arc<SegmentRecord>> = None;
        let mut system_hit_source: Option<HitSource> = None;
        if let Some(sys_digest) = req.system_digest.filter(|s| !s.is_empty()) {
            // KV-cache lock: confirmed session prefix matches by `raw_digest` + `state_in`
            // regardless of `policy_digest` hot-reloads.
            let session_matched = snapshot
                .as_ref()
                .and_then(|s| s.system.as_ref())
                .filter(|sys| {
                    sys.raw_digest == sys_digest
                        && states_match(sys.state_in.as_ref(), norm_initial.as_ref())
                })
                .cloned();
            if let Some(hit) = session_matched {
                system_hit = Some(hit);
                system_hit_source = Some(HitSource::Session);
                self.stats.system_hits += 1;
            } else if let Some(shared) = self.lookup_shared_block(
                namespace,
                "system",
                req.policy_digest,
                sys_digest,
                norm_initial.as_ref(),
                req.now_ms,
                eff_limits.idle_ms,
            ) {
                system_hit = Some(shared);
                system_hit_source = Some(HitSource::Shared);
                self.stats.system_hits += 1;
                self.stats.system_shared_hits += 1;
            } else {
                self.stats.system_misses += 1;
            }
        }

        let mut tools_hit: Option<Arc<SegmentRecord>> = None;
        let mut tools_hit_source: Option<HitSource> = None;
        if let Some(t_digest) = req.tools_digest.filter(|s| !s.is_empty()) {
            let session_matched = snapshot
                .as_ref()
                .and_then(|s| s.tools.as_ref())
                .filter(|tools| tools.raw_digest == t_digest)
                .cloned();
            if let Some(hit) = session_matched {
                tools_hit = Some(hit);
                tools_hit_source = Some(HitSource::Session);
                self.stats.tools_hits += 1;
            } else if let Some(shared) = self.lookup_shared_block(
                namespace,
                "tools",
                req.policy_digest,
                t_digest,
                None,
                req.now_ms,
                eff_limits.idle_ms,
            ) {
                tools_hit = Some(shared);
                tools_hit_source = Some(HitSource::Shared);
                self.stats.tools_hits += 1;
                self.stats.tools_shared_hits += 1;
            } else {
                self.stats.tools_misses += 1;
            }
        }

        let state_after_known_system: Option<Option<SanitizerState>> =
            if req.system_digest.is_none() {
                Some(norm_initial.clone())
            } else {
                system_hit.as_ref().map(|hit| hit.state_after.clone())
            };

        let snapshot_turns = snapshot.as_ref().map(|s| s.turns.clone());
        let initial_turn_match = match (&state_after_known_system, &snapshot_turns) {
            (Some(state_after), Some(turns)) => {
                compute_matched_turns(turns, req.turn_digests, state_after.as_ref())
            }
            _ => TurnPrefixMatch {
                matched_turn_count: 0,
                matched_turns: Vec::new(),
                state_before_tail: norm_initial,
            },
        };

        let commit_builder = SanitizerPrefixCommitBuilder {
            namespace: namespace.to_owned(),
            session_key: session_key.to_owned(),
            storage_key,
            policy_digest: req.policy_digest.to_owned(),
            system_hit_source,
            tools_hit_source,
            staged_system: system_hit.clone(),
            staged_system_shareable: false,
            staged_tools: tools_hit.clone(),
            staged_tools_shareable: false,
            staged_turns: Vec::new(),
            turns_chain_broken: false,
            accounted_turn_stats: false,
            limits: eff_limits,
        };

        Some(PreparedSanitizerPrefix {
            has_session_snapshot: snapshot.is_some(),
            system_hit,
            system_hit_source,
            tools_hit,
            tools_hit_source,
            matched_turn_count: initial_turn_match.matched_turn_count,
            matched_turns: initial_turn_match.matched_turns,
            state_before_tail: initial_turn_match.state_before_tail,
            commit_builder,
            snapshot_turns,
        })
    }

    /// Channel-guarded Stage-2 `confirm`: hard-exempt channels immediately return `false` with
    /// zero cache or stats mutations.
    pub fn confirm_for_channel(
        &mut self,
        channel: SanitizerChannel,
        commit: &mut SanitizerPrefixCommit,
        now_ms: u64,
        limits: Option<SanitizerPrefixLimits>,
    ) -> bool {
        if channel.is_exempt() {
            return false;
        }
        self.confirm(commit, now_ms, limits)
    }

    /// Stage-2 commit: persist a prepared [`SanitizerPrefixCommit`] into the confirmed session
    /// LRU pool and Layer-1 shared block cache. Must ONLY be called after upstream success
    /// (`verified`). Idempotent if called more than once on the same handle.
    pub fn confirm(
        &mut self,
        commit: &mut SanitizerPrefixCommit,
        now_ms: u64,
        limits: Option<SanitizerPrefixLimits>,
    ) -> bool {
        if commit.storage_key.is_empty() {
            return false;
        }
        if commit.confirmed {
            return true;
        }

        let eff_limits = EffectiveLimits::resolve(limits, commit.limits);
        self.sweep_expired_sessions(now_ms, eff_limits.idle_ms);
        self.sweep_expired_shared_blocks(now_ms, eff_limits.idle_ms);

        if commit.system_shareable {
            if let Some(ref sys) = commit.system {
                self.insert_shared_block(
                    &commit.namespace,
                    "system",
                    &commit.policy_digest,
                    Arc::clone(sys),
                    now_ms,
                    eff_limits,
                );
            }
        }
        if commit.tools_shareable {
            if let Some(ref tools) = commit.tools {
                self.insert_shared_block(
                    &commit.namespace,
                    "tools",
                    &commit.policy_digest,
                    Arc::clone(tools),
                    now_ms,
                    eff_limits,
                );
            }
        }

        if let Some(prev) = self.sessions.remove(&commit.storage_key) {
            self.total_session_bytes = self.total_session_bytes.saturating_sub(prev.bytes);
        }

        if commit.bytes > eff_limits.max_store_bytes {
            self.stats.oversized_skips += 1;
            return false;
        }

        while !self.sessions.is_empty()
            && (self.sessions.len() >= eff_limits.max_sessions
                || self.total_session_bytes + commit.bytes > eff_limits.max_store_bytes)
        {
            if let Some((_oldest_key, oldest)) = self.sessions.pop_front() {
                self.total_session_bytes = self.total_session_bytes.saturating_sub(oldest.bytes);
                self.stats.evictions_lru += 1;
            } else {
                break;
            }
        }

        self.sessions.insert(
            commit.storage_key.clone(),
            SessionSnapshot {
                namespace: commit.namespace.clone(),
                session_key: commit.session_key.clone(),
                policy_digest: commit.policy_digest.clone(),
                system: commit.system.clone(),
                tools: commit.tools.clone(),
                turns: commit.turns.clone(),
                bytes: commit.bytes,
                at_ms: now_ms,
            },
        );
        self.total_session_bytes += commit.bytes;
        commit.confirmed = true;
        self.stats.commits += 1;
        true
    }

    /// Read-only inspection of a confirmed session snapshot without refreshing LRU order.
    pub fn peek(
        &self,
        namespace: &str,
        session_key: &str,
        now_ms: u64,
        idle_ms: Option<u64>,
    ) -> Option<&SessionSnapshot> {
        let storage_key = make_session_storage_key(namespace, session_key)?;
        let entry = self.sessions.get(&storage_key)?;
        let eff_idle = idle_ms.filter(|&v| v > 0).unwrap_or(self.defaults.idle_ms);
        if is_expired(now_ms, entry.at_ms, eff_idle) {
            return None;
        }
        Some(entry)
    }

    pub fn clear(&mut self) {
        self.sessions.clear();
        self.shared_blocks.clear();
        self.total_session_bytes = 0;
        self.total_shared_bytes = 0;
        self.stats = SanitizerPrefixCacheStats::default();
    }

    pub fn stats(&self) -> SanitizerPrefixCacheStats {
        SanitizerPrefixCacheStats {
            sessions: self.sessions.len(),
            session_bytes: self.total_session_bytes,
            shared_blocks: self.shared_blocks.len(),
            shared_bytes: self.total_shared_bytes,
            ..self.stats
        }
    }

    fn sweep_expired_sessions(&mut self, now_ms: u64, idle_ms: u64) {
        while let Some((_k, entry)) = self.sessions.front() {
            if !is_expired(now_ms, entry.at_ms, idle_ms) {
                break;
            }
            if let Some((_key, removed)) = self.sessions.pop_front() {
                self.total_session_bytes = self.total_session_bytes.saturating_sub(removed.bytes);
                self.stats.evictions_expired += 1;
            }
        }
    }

    fn sweep_expired_shared_blocks(&mut self, now_ms: u64, idle_ms: u64) {
        while let Some((_k, entry)) = self.shared_blocks.front() {
            if !is_expired(now_ms, entry.at_ms, idle_ms) {
                break;
            }
            if let Some((_key, removed)) = self.shared_blocks.pop_front() {
                self.total_shared_bytes = self.total_shared_bytes.saturating_sub(removed.bytes);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn lookup_shared_block(
        &mut self,
        namespace: &str,
        kind: &str,
        policy_digest: &str,
        raw_digest: &str,
        state_in: Option<&SanitizerState>,
        now_ms: u64,
        idle_ms: u64,
    ) -> Option<Arc<SegmentRecord>> {
        if policy_digest.is_empty() || raw_digest.is_empty() {
            return None;
        }
        let key = make_shared_block_key(namespace, kind, policy_digest, raw_digest, state_in);
        let at_ms = self.shared_blocks.get(&key)?.at_ms;
        if is_expired(now_ms, at_ms, idle_ms) {
            if let Some(removed) = self.shared_blocks.remove(&key) {
                self.total_shared_bytes = self.total_shared_bytes.saturating_sub(removed.bytes);
            }
            return None;
        }
        self.shared_blocks.touch(&key);
        self.shared_blocks.get(&key).map(|e| Arc::clone(&e.record))
    }

    fn insert_shared_block(
        &mut self,
        namespace: &str,
        kind: &str,
        policy_digest: &str,
        record: Arc<SegmentRecord>,
        now_ms: u64,
        eff_limits: EffectiveLimits,
    ) {
        if policy_digest.is_empty()
            || record.raw_digest.is_empty()
            || eff_limits.max_shared_bytes == 0
            || eff_limits.max_shared_entries == 0
        {
            return;
        }
        let entry_bytes = if record.bytes > 0 {
            record.bytes
        } else {
            PASSTHROUGH_META_BYTES
        };
        if entry_bytes > eff_limits.max_shared_bytes || entry_bytes > eff_limits.max_entry_bytes {
            return;
        }
        let state_in = if kind == "system" {
            record.state_in.as_ref()
        } else {
            None
        };
        let key =
            make_shared_block_key(namespace, kind, policy_digest, &record.raw_digest, state_in);
        if let Some(existing) = self.shared_blocks.remove(&key) {
            self.total_shared_bytes = self.total_shared_bytes.saturating_sub(existing.bytes);
        }
        while !self.shared_blocks.is_empty()
            && (self.shared_blocks.len() >= eff_limits.max_shared_entries
                || self.total_shared_bytes + entry_bytes > eff_limits.max_shared_bytes)
        {
            if let Some((_k, oldest)) = self.shared_blocks.pop_front() {
                self.total_shared_bytes = self.total_shared_bytes.saturating_sub(oldest.bytes);
            } else {
                break;
            }
        }
        self.shared_blocks.insert(
            key,
            SharedBlockEntry {
                record,
                at_ms: now_ms,
                bytes: entry_bytes,
            },
        );
        self.total_shared_bytes += entry_bytes;
    }
}

fn is_expired(now_ms: u64, at_ms: u64, idle_ms: u64) -> bool {
    now_ms >= at_ms && now_ms - at_ms >= idle_ms
}

fn make_session_storage_key(namespace: &str, session_key: &str) -> Option<String> {
    let ns = namespace.trim();
    let sk = session_key.trim();
    if ns.is_empty() || sk.is_empty() {
        return None;
    }
    Some(format!("{ns}\0{sk}"))
}

fn make_shared_block_key(
    namespace: &str,
    kind: &str,
    policy_digest: &str,
    raw_digest: &str,
    state_in: Option<&SanitizerState>,
) -> String {
    let state_sig = match normalize_state(state_in) {
        Some(map) => serde_json::to_string(&map).unwrap_or_default(),
        None => String::new(),
    };
    format!("{namespace}\0{kind}\0{policy_digest}\0{raw_digest}\0{state_sig}")
}

fn compute_matched_turns(
    snapshot_turns: &[Arc<SegmentRecord>],
    turn_digests: &[String],
    state_after_system: Option<&SanitizerState>,
) -> TurnPrefixMatch {
    if snapshot_turns.is_empty() || turn_digests.is_empty() {
        return TurnPrefixMatch {
            matched_turn_count: 0,
            matched_turns: Vec::new(),
            state_before_tail: normalize_state(state_after_system),
        };
    }
    let limit = snapshot_turns.len().min(turn_digests.len());
    let mut matched_turns = Vec::with_capacity(limit);
    let mut running_state = normalize_state(state_after_system);
    for (cached, digest) in snapshot_turns.iter().zip(turn_digests.iter()).take(limit) {
        if cached.raw_digest != *digest {
            break;
        }
        if !states_match(cached.state_in.as_ref(), running_state.as_ref()) {
            break;
        }
        matched_turns.push(Arc::clone(cached));
        running_state = cached.state_after.clone();
    }
    TurnPrefixMatch {
        matched_turn_count: matched_turns.len(),
        matched_turns,
        state_before_tail: running_state,
    }
}
