//! Lock order: never acquire any `CredentialHealthTracker` lock while holding `NodeMutable::inner`.
//! `Off` and `Shadow` modes never mutate `NodeMutable`.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};

use compact_str::CompactString;
use credential_health::adapters::{Origin, claude, codex, gemini};
use credential_health::breaker::{FleetBreaker, PlatformBreakerStatus};
use credential_health::{
    Axis, Channel, CredentialState, Evidence, HealthState, Observation, PersistedHealthSlot,
    Platform, ReasonCode, Schedulability, Scope, Signal, Source, Verdict, apply,
    can_accept_control_plane_enable, clear_recoverable, export_long_lived_slots,
    hydrate_from_persisted, reset_for_new_credential, verdict,
};
use dashmap::DashMap;
use parking_lot::Mutex;
use scheduler_proto::{
    CodexGrant, ConfigSnapshot, CredentialHealthDeleteKeyDto, CredentialHealthMode,
    CredentialHealthPolicy, ErrorClass, FailureReport, HealthBreakerResetResponse,
    HealthCredentialReplacedRequest, HealthCredentialReplacedResponse, HealthObserveRequest,
    HealthObserveResponse, HealthShadowDiffEntry, HealthShadowPlatformStats,
    HealthShadowReportResponse, NodeKey, NodeType, PersistedCredentialHealthDto,
};
use serde_json::Value;

use crate::delta::DirtyDeltaRing;

const RECENT_DIFF_CAP: usize = 200;

type PersistedSlotKey = (CompactString, CompactString, CompactString);

#[derive(Clone, Debug)]
pub struct ObserveOutcome {
    pub verdict: Option<Verdict>,
    pub breaker_tripped: bool,
    pub accepted: usize,
    pub quarantine_suppressed: bool,
}

#[derive(Default)]
pub struct CredentialHealthTracker {
    codex_locks: [Mutex<()>; 32],
    grants: DashMap<NodeKey, CodexGrant>,
    gemini_generations: DashMap<NodeKey, Option<String>>,
    inherited: dashmap::DashSet<NodeKey>,
    states: DashMap<NodeKey, HealthState>,
    persisted_keys: DashMap<NodeKey, HashSet<PersistedSlotKey>>,
    breaker: Mutex<FleetBreaker>,
    recent_diffs: Mutex<VecDeque<HealthShadowDiffEntry>>,
    obs_claude: AtomicU64,
    obs_codex: AtomicU64,
    obs_gemini: AtomicU64,
    diff_claude: AtomicU64,
    diff_codex: AtomicU64,
    diff_gemini: AtomicU64,
}

impl CredentialHealthTracker {
    // Stripe lock precedes both tracker and node locks; never held during handoff or I/O.
    pub(crate) fn lock_codex(&self, key: &str) -> Option<parking_lot::MutexGuard<'_, ()>> {
        (key.starts_with("codex_vm:")
            || key.starts_with("gemini_env:")
            || key.starts_with("claude_vm:"))
        .then(|| {
            let mut hash = DefaultHasher::new();
            key.hash(&mut hash);
            self.codex_locks[hash.finish() as usize % self.codex_locks.len()].lock()
        })
    }

    pub(crate) fn bind_codex(&self, key: &NodeKey, grant: &CodexGrant) {
        if let Some(mut held) = self.grants.get_mut(key)
            && grant.resolve(key, &held).is_some()
        {
            if grant.completes(&held) && self.persisted_keys.contains_key(key) {
                self.inherited.insert(key.clone());
            }
            held.clone_from(grant);
            return;
        }
        self.inherited.remove(key);
        self.states.remove(key);
        self.persisted_keys.remove(key);
        self.grants.insert(key.clone(), grant.clone());
    }

    pub(crate) fn resolve(&self, key: &str, grant: &CodexGrant) -> Option<CodexGrant> {
        if !key.starts_with("codex_vm:") {
            return Some(grant.clone());
        }
        self.grants.get(key)?.resolve(key, grant)
    }

    pub(crate) fn accepts(&self, key: &str, grant: &CodexGrant) -> bool {
        self.resolve(key, grant).is_some()
    }

    fn grant(&self, key: &NodeKey) -> CodexGrant {
        self.grants.get(key).map(|g| g.clone()).unwrap_or_default()
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn channel_for_node_type(node_type: NodeType) -> Option<Channel> {
        match node_type {
            NodeType::ClaudeVm => Some(Channel::ClaudeNode),
            NodeType::CodexVm => Some(Channel::CodexKernel),
            NodeType::GeminiEnv => Some(Channel::GeminiHost),
            NodeType::ApiEndpoint => None,
        }
    }

    pub fn platform_for_node_type(node_type: NodeType) -> Option<Platform> {
        Self::channel_for_node_type(node_type).map(Channel::platform)
    }

    pub fn parse_channel(raw: Option<&str>, fallback_node_type: NodeType) -> Option<Channel> {
        if let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) {
            let quoted = serde_json::to_string(s).ok()?;
            if let Ok(ch) = serde_json::from_str::<Channel>(&quoted) {
                return Some(ch);
            }
        }
        Self::channel_for_node_type(fallback_node_type)
    }

    pub fn parse_platform(raw: &str) -> Option<Platform> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" | "anthropic" => Some(Platform::Claude),
            "codex" | "openai" => Some(Platform::Codex),
            "gemini" | "google" => Some(Platform::Gemini),
            _ => None,
        }
    }

    pub const fn platform_str(platform: Platform) -> &'static str {
        match platform {
            Platform::Claude => "claude",
            Platform::Codex => "codex",
            Platform::Gemini => "gemini",
        }
    }

    pub fn infer_node_type_and_id(node_key: &str) -> Option<(NodeType, CompactString)> {
        let (nt_raw, nid) = node_key.split_once(':')?;
        if nid.is_empty() {
            return None;
        }
        let nt = match nt_raw {
            "claude_vm" => NodeType::ClaudeVm,
            "codex_vm" => NodeType::CodexVm,
            "gemini_env" => NodeType::GeminiEnv,
            "api_endpoint" => NodeType::ApiEndpoint,
            _ => return None,
        };
        Some((nt, CompactString::from(nid)))
    }

    fn count_obs(&self, platform: Platform) {
        let counter = match platform {
            Platform::Claude => &self.obs_claude,
            Platform::Codex => &self.obs_codex,
            Platform::Gemini => &self.obs_gemini,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn count_diff(&self, platform: Platform) {
        let counter = match platform {
            Platform::Claude => &self.diff_claude,
            Platform::Codex => &self.diff_codex,
            Platform::Gemini => &self.diff_gemini,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn obs_count(&self, platform: Platform) -> u64 {
        match platform {
            Platform::Claude => self.obs_claude.load(Ordering::Relaxed),
            Platform::Codex => self.obs_codex.load(Ordering::Relaxed),
            Platform::Gemini => self.obs_gemini.load(Ordering::Relaxed),
        }
    }

    fn diff_count(&self, platform: Platform) -> u64 {
        match platform {
            Platform::Claude => self.diff_claude.load(Ordering::Relaxed),
            Platform::Codex => self.diff_codex.load(Ordering::Relaxed),
            Platform::Gemini => self.diff_gemini.load(Ordering::Relaxed),
        }
    }

    pub fn hydrate(&self, rows: &[PersistedCredentialHealthDto], now_ms: u64) -> usize {
        let mut grouped: BTreeMap<NodeKey, Vec<_>> = BTreeMap::new();
        for binding in &self.gemini_generations {
            grouped.entry(binding.key().clone()).or_default();
        }
        for dto in rows {
            grouped.entry(dto.node_key.clone()).or_default().push(dto);
        }
        let mut loaded = 0usize;
        for (node_key, rows) in grouped {
            let _guard = self.lock_codex(&node_key);
            let generation = self
                .gemini_generations
                .get(&node_key)
                .and_then(|g| g.clone());
            let host = self.uses_gemini_model_test(&node_key);
            let slots: Vec<_> = rows
                .into_iter()
                .filter(|dto| self.accepts(&node_key, &dto.codex_grant))
                .filter_map(|dto| dto_to_slot(dto, generation.as_deref()))
                .filter(|slot| {
                    slot.channel.platform() != Platform::Gemini
                        || (slot.channel == Channel::GeminiHost) == host
                })
                .collect();
            let state = match slots.first() {
                Some(first) => hydrate_from_persisted(first.channel, &slots, now_ms),
                None if host => HealthState::new(Channel::GeminiHost),
                None => continue,
            };
            let exported = export_long_lived_slots(&state, now_ms);
            let keys: HashSet<PersistedSlotKey> = exported.iter().map(slot_key).collect();
            loaded += exported.len();
            self.states.insert(node_key.clone(), state);
            if host && keys.is_empty() {
                self.persisted_keys.remove(&node_key);
            } else if !keys.is_empty() {
                self.persisted_keys.insert(node_key, keys);
            }
        }
        loaded
    }

    pub(crate) fn bind_gemini(
        &self,
        key: &NodeKey,
        binding: Option<&scheduler_proto::GeminiTurnBinding>,
        now_ms: u64,
    ) -> (Option<Verdict>, bool) {
        let Some(binding) = binding else {
            let changed = self.gemini_generations.remove(key).is_some();
            if changed {
                self.states.remove(key);
            }
            return (None, changed);
        };
        let generation = binding.credential_generation.clone();
        let generation_changed = self
            .gemini_generations
            .insert(key.clone(), generation.clone())
            != Some(generation);
        if generation_changed {
            self.states.remove(key);
        }
        let state = self
            .states
            .entry(key.clone())
            .or_insert_with(|| HealthState::new(Channel::GeminiHost));
        (Some(verdict(&state, now_ms)), generation_changed)
    }

    pub(crate) fn uses_gemini_model_test(&self, key: &str) -> bool {
        key.starts_with("gemini_env:") && self.gemini_generations.contains_key(key)
    }

    fn node_channel(
        &self,
        key: &NodeKey,
        node_type: NodeType,
        raw: Option<&str>,
    ) -> Option<Channel> {
        if node_type == NodeType::GeminiEnv {
            return Some(if self.uses_gemini_model_test(key) {
                Channel::GeminiHost
            } else {
                Channel::GeminiNative
            });
        }
        Self::parse_channel(raw, node_type)
    }

    fn matches_gemini_generation(&self, key: &NodeKey, generation: Option<&str>) -> bool {
        self.gemini_generations
            .get(key)
            .as_ref()
            .and_then(|g| g.as_deref())
            == generation
    }

    pub fn verdict_for(&self, node_key: &str, now_ms: u64) -> Option<Verdict> {
        self.states
            .get(node_key)
            .map(|entry| verdict(entry.value(), now_ms))
    }

    pub fn verdict_json_for(&self, node_key: &str, now_ms: u64) -> Option<Value> {
        self.verdict_for(node_key, now_ms)
            .and_then(|v| serde_json::to_value(v).ok())
    }

    pub fn can_accept_control_plane_enable(&self, node_key: &str, now_ms: u64) -> bool {
        self.states
            .get(node_key)
            .is_none_or(|entry| can_accept_control_plane_enable(entry.value(), now_ms))
    }

    pub fn reset_breaker(&self, raw_platform: &str, now_ms: u64) -> HealthBreakerResetResponse {
        let Some(platform) = Self::parse_platform(raw_platform) else {
            return HealthBreakerResetResponse {
                ok: false,
                platform: CompactString::from(raw_platform),
                breaker: None,
            };
        };
        let status = {
            let mut b = self.breaker.lock();
            b.reset(platform, now_ms);
            b.snapshot(now_ms).remove(&platform)
        };
        HealthBreakerResetResponse {
            ok: true,
            platform: CompactString::const_new(Self::platform_str(platform)),
            breaker: status.and_then(|s| serde_json::to_value(s).ok()),
        }
    }

    pub fn breaker_snapshot_json(&self, now_ms: u64) -> Value {
        let snap = self.breaker.lock().snapshot(now_ms);
        let mut map = serde_json::Map::new();
        for (p, status) in snap {
            if let Ok(val) = serde_json::to_value(status) {
                map.insert(Self::platform_str(p).to_owned(), val);
            }
        }
        Value::Object(map)
    }

    pub fn is_breaker_tripped(&self, platform: Platform, now_ms: u64) -> bool {
        self.breaker
            .lock()
            .snapshot(now_ms)
            .get(&platform)
            .is_some_and(|s| s.tripped)
    }

    pub fn shadow_report(
        &self,
        policy: &CredentialHealthPolicy,
        now_ms: u64,
    ) -> HealthShadowReportResponse {
        let snap: BTreeMap<Platform, PlatformBreakerStatus> = self.breaker.lock().snapshot(now_ms);
        let mut quarantined_counts = [0usize; 3];
        for entry in self.states.iter() {
            let idx = match entry.value().channel().platform() {
                Platform::Claude => 0,
                Platform::Codex => 1,
                Platform::Gemini => 2,
            };
            if verdict(entry.value(), now_ms).quarantined {
                quarantined_counts[idx] += 1;
            }
        }
        let platforms = [
            (Platform::Claude, policy.claude, quarantined_counts[0]),
            (Platform::Codex, policy.codex, quarantined_counts[1]),
            (Platform::Gemini, policy.gemini, quarantined_counts[2]),
        ]
        .into_iter()
        .map(|(platform, mode, quarantined_nodes)| {
            let b = snap.get(&platform);
            HealthShadowPlatformStats {
                platform: CompactString::const_new(Self::platform_str(platform)),
                mode,
                observations: self.obs_count(platform),
                diffs: self.diff_count(platform),
                quarantined_nodes,
                breaker_tripped: b.is_some_and(|s| s.tripped),
                breaker: b.and_then(|s| serde_json::to_value(s).ok()),
            }
        })
        .collect();

        let recent_diffs = self.recent_diffs.lock().iter().cloned().collect();
        HealthShadowReportResponse {
            ok: true,
            platforms,
            recent_diffs,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe_http_failure(
        &self,
        node_type: NodeType,
        node_key: &NodeKey,
        model: &str,
        quota_group: Option<&str>,
        failure: &FailureReport,
        effective_class: ErrorClass,
        cfg: &ConfigSnapshot,
        delta_ring: &DirtyDeltaRing,
        now_ms: u64,
        legacy_schedulable_after: bool,
        legacy_reason_after: Option<CompactString>,
    ) -> ObserveOutcome {
        let Some(channel) = self.node_channel(node_key, node_type, None) else {
            return ObserveOutcome {
                verdict: None,
                breaker_tripped: false,
                accepted: 0,
                quarantine_suppressed: false,
            };
        };
        let scope = quota_group
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|g| Scope::QuotaGroup(g.to_owned()))
            .or_else(|| {
                let s = failure.cooldown_scope.as_deref().map(str::trim);
                match s {
                    Some("*") | None | Some("") => {
                        let m = model.trim();
                        if m.is_empty() {
                            Some(Scope::Account)
                        } else {
                            Some(Scope::Model(m.to_owned()))
                        }
                    }
                    Some(other) if other.starts_with("group:") => Some(Scope::QuotaGroup(
                        other.trim_start_matches("group:").to_owned(),
                    )),
                    Some(other) => Some(Scope::Model(other.to_owned())),
                }
            });
        let retry_at_ms = failure
            .quota_headers
            .as_ref()
            .and_then(|q| {
                let r = q.resets_at_ms?;
                let matches_rejected = (q.rejected_5h && q.reset_5h_at_ms == Some(r))
                    || (q.rejected_7d && q.reset_7d_at_ms == Some(r))
                    || (q.rejected_fable_7d && q.reset_fable_7d_at_ms == Some(r));
                let matches_allowed = (!q.rejected_5h && q.reset_5h_at_ms == Some(r))
                    || (!q.rejected_7d && q.reset_7d_at_ms == Some(r))
                    || (!q.rejected_fable_7d && q.reset_fable_7d_at_ms == Some(r));
                if matches_allowed && !matches_rejected {
                    return None;
                }
                Some(r)
            })
            .or_else(|| {
                failure
                    .retry_after_sec
                    .map(|s| now_ms.saturating_add(s.saturating_mul(1000)))
            });

        let sig = failure
            .error_signature
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let raw_error_code = if failure.wording_only_ban {
            Some("ban_suspected".to_owned())
        } else {
            match effective_class {
                ErrorClass::PermanentBan if channel.platform() == Platform::Gemini => {
                    Some(sig.unwrap_or_else(|| "permanent_ban".to_owned()))
                }
                ErrorClass::PermanentBan
                    if channel.platform() == Platform::Claude
                        && sig.as_deref() == Some("oauth_invalid_grant") =>
                {
                    sig
                }
                ErrorClass::PermanentBan => match sig.as_deref() {
                    Some(
                        "deactivated_workspace"
                        | "workspace_deactivated"
                        | "account_deactivated"
                        | "token_invalidated"
                        | "unauthorized_detail"
                        | "oauth_revoked"
                        | "token_revoked"
                        | "invalid_grant"
                        | "account_banned"
                        | "organization_disabled"
                        | "account_on_hold"
                        | "tos_violation"
                        | "account_suspended"
                        | "gemini_account_suspended",
                    ) => sig,
                    _ => Some("permanent_ban".to_owned()),
                },
                ErrorClass::QuotaExhausted => match sig.as_deref() {
                    Some("fable_rate_limited" | "quota_5h_header" | "quota_7d_header") => sig,
                    _ => Some("quota_exhausted".to_owned()),
                },
                ErrorClass::KernelBusy => Some("runtime_queue_full".to_owned()),
                // Gateway masks host config errors with the same public code as invalid seats; only the latter is AuthError.
                ErrorClass::Client4xx
                    if node_type == NodeType::GeminiEnv
                        && sig.as_deref() == Some("crag_license_denied") =>
                {
                    None
                }
                ErrorClass::Timeout => Some("upstream_timeout".to_owned()),
                ErrorClass::Transport => match sig.as_deref() {
                    Some("proxy_error" | "proxy_not_ready" | "proxy_edge_403") => sig,
                    _ => Some("transport_error".to_owned()),
                },
                _ => sig,
            }
        };

        let http_status = if failure.http_status > 0 {
            Some(failure.http_status)
        } else {
            match effective_class {
                ErrorClass::PermanentBan => Some(403),
                ErrorClass::AuthError => Some(401),
                ErrorClass::RateLimit429 | ErrorClass::QuotaExhausted => Some(429),
                ErrorClass::Overloaded529 => Some(529),
                _ => None,
            }
        };

        let origin = Origin {
            channel,
            source: Source::Inference,
            observed_at_ms: now_ms,
        };
        let suppress_dup_fable_scope = channel.platform() == Platform::Claude
            && failure
                .quota_headers
                .as_ref()
                .is_some_and(|qh| qh.rejected_fable_7d && !qh.rejected_5h && !qh.rejected_7d);
        let http = credential_health::adapters::HttpEvidence {
            http_status,
            error_code: raw_error_code.clone(),
            retry_at_ms,
            quota_scope: if suppress_dup_fable_scope {
                None
            } else {
                scope
            },
            wording_only_ban: failure.wording_only_ban,
            message: failure.error_message.clone(),
            html_or_edge_403: failure.html_or_edge_403,
            quota_exhausted_confirmed: failure.quota_exhausted_confirmed,
        };
        let obs = match channel.platform() {
            Platform::Claude => {
                let mut quota_headers = Vec::new();
                if let Some(qh) = failure.quota_headers.as_ref() {
                    if qh.rejected_5h {
                        if let Some(reset) = qh.reset_5h_at_ms.or(qh.resets_at_ms).or(retry_at_ms) {
                            quota_headers.push(claude::QuotaWindow {
                                scope: Scope::Account,
                                reset_at_ms: reset,
                                rejected: true,
                                recovered: false,
                            });
                        }
                    }
                    if qh.rejected_7d {
                        if let Some(reset) = qh.reset_7d_at_ms.or(qh.resets_at_ms).or(retry_at_ms) {
                            quota_headers.push(claude::QuotaWindow {
                                scope: Scope::Account,
                                reset_at_ms: reset,
                                rejected: true,
                                recovered: false,
                            });
                        }
                    }
                    if qh.rejected_fable_7d {
                        let reset = qh
                            .reset_fable_7d_at_ms
                            .or(qh.resets_at_ms)
                            .or(retry_at_ms)
                            .unwrap_or_else(|| now_ms.saturating_add(60_000));
                        quota_headers.push(claude::QuotaWindow {
                            scope: Scope::Model("claude-fable-5".to_owned()),
                            reset_at_ms: reset,
                            rejected: true,
                            recovered: false,
                        });
                    } else if qh.quota_util_fable_7d_pct.is_some_and(|u| u < 95.0) {
                        quota_headers.push(claude::QuotaWindow {
                            scope: Scope::Model("claude-fable-5".to_owned()),
                            reset_at_ms: 0,
                            rejected: false,
                            recovered: true,
                        });
                    }
                }
                claude::observe(
                    origin,
                    &claude::Evidence {
                        http,
                        quota_headers,
                    },
                )
            }
            Platform::Codex => codex::observe(
                origin,
                &codex::Evidence {
                    http,
                    health: None,
                    codex_limited_until_ms: failure
                        .quota_headers
                        .as_ref()
                        .and_then(|q| {
                            (q.rejected_5h
                                || q.rejected_7d
                                || effective_class == ErrorClass::QuotaExhausted)
                                .then_some(q.resets_at_ms)
                                .flatten()
                        })
                        .or(retry_at_ms.filter(|_| effective_class == ErrorClass::QuotaExhausted)),
                    grant_dead: matches!(
                        raw_error_code.as_deref(),
                        Some(
                            "oauth_revoked"
                                | "token_revoked"
                                | "invalid_grant"
                                | "token_invalidated"
                                | "unauthorized_detail"
                        )
                    ),
                },
            ),
            Platform::Gemini => gemini::observe(
                origin,
                &gemini::Evidence {
                    http,
                    model: None,
                    eligibility: None,
                    upstream_reason: failure.upstream_reason.as_ref().map(|s| s.to_string()),
                    validation_url: failure.action_url.clone(),
                    appeal_url: failure.action_url.clone(),
                },
            ),
        };

        let outcome =
            self.apply_observation(node_type, node_key, channel, obs, cfg, delta_ring, now_ms);
        if let Some(ref v) = outcome.verdict {
            let mode = cfg.credential_health.mode_for_node_type(node_type);
            if mode != CredentialHealthMode::Off {
                self.maybe_record_shadow_diff(
                    channel.platform(),
                    node_key,
                    now_ms,
                    legacy_schedulable_after,
                    legacy_reason_after,
                    v,
                );
            }
        }
        outcome
    }

    pub fn observe_inference_success(
        &self,
        node_type: NodeType,
        node_key: &NodeKey,
        cfg: &ConfigSnapshot,
        delta_ring: &DirtyDeltaRing,
        now_ms: u64,
    ) -> ObserveOutcome {
        let Some(channel) = self.node_channel(node_key, node_type, None) else {
            return ObserveOutcome {
                verdict: None,
                breaker_tripped: false,
                accepted: 0,
                quarantine_suppressed: false,
            };
        };
        let obs = Observation {
            channel,
            source: Source::Inference,
            observed_at_ms: now_ms,
            signals: vec![Signal::account(ReasonCode::InferenceSucceeded)],
        };
        self.apply_observation(node_type, node_key, channel, obs, cfg, delta_ring, now_ms)
    }

    pub fn observe_quota_recovery(
        &self,
        node_type: NodeType,
        node_key: &NodeKey,
        scope: Scope,
        cfg: &ConfigSnapshot,
        delta_ring: &DirtyDeltaRing,
        now_ms: u64,
    ) -> ObserveOutcome {
        let Some(channel) = self.node_channel(node_key, node_type, None) else {
            return ObserveOutcome {
                verdict: None,
                breaker_tripped: false,
                accepted: 0,
                quarantine_suppressed: false,
            };
        };
        let obs = Observation {
            channel,
            source: Source::Inference,
            observed_at_ms: now_ms,
            signals: vec![Signal::scoped(ReasonCode::CapacityAvailable, scope, None)],
        };
        self.apply_observation(node_type, node_key, channel, obs, cfg, delta_ring, now_ms)
    }

    pub fn observe_request(
        &self,
        req: &HealthObserveRequest,
        cfg: &ConfigSnapshot,
        delta_ring: &DirtyDeltaRing,
        now_ms: u64,
    ) -> HealthObserveResponse {
        let Some((node_type, _)) = Self::infer_node_type_and_id(req.node_key.as_str()) else {
            return HealthObserveResponse {
                ok: false,
                accepted: 0,
                mode: CredentialHealthMode::Off,
                breaker_tripped: false,
                verdict: None,
            };
        };
        let Some(channel) = self.node_channel(&req.node_key, node_type, req.channel.as_deref())
        else {
            return HealthObserveResponse {
                ok: false,
                accepted: 0,
                mode: CredentialHealthMode::Off,
                breaker_tripped: false,
                verdict: None,
            };
        };
        let mode = cfg.credential_health.mode_for_node_type(node_type);
        if mode == CredentialHealthMode::Off
            && credential_health::adapters::is_identity_drift(
                req.http_status,
                req.error_code.as_deref(),
            )
        {
            return HealthObserveResponse {
                ok: true,
                accepted: 0,
                mode,
                breaker_tripped: false,
                verdict: None,
            };
        }
        if node_type == NodeType::GeminiEnv
            && !self.matches_gemini_generation(
                &req.node_key,
                req.raw_json
                    .as_ref()
                    .and_then(|raw| raw["credential_generation"].as_str()),
            )
        {
            return HealthObserveResponse {
                ok: false,
                accepted: 0,
                mode,
                breaker_tripped: false,
                verdict: None,
            };
        }
        let source = parse_source(&req.source).unwrap_or(Source::Refresh);
        let observed_at_ms = req.observed_at_ms.unwrap_or(now_ms).min(now_ms);
        let origin = Origin {
            channel,
            source,
            observed_at_ms,
        };
        let quota_scope = match req.quota_scope_kind.as_deref() {
            Some("account") => Some(Scope::Account),
            Some("model") => req
                .quota_scope_id
                .as_ref()
                .map(|id| Scope::Model(id.to_string())),
            Some("quota_group") => req
                .quota_scope_id
                .as_ref()
                .map(|id| Scope::QuotaGroup(id.to_string())),
            _ => None,
        };
        let http = credential_health::adapters::HttpEvidence {
            http_status: req.http_status,
            error_code: req.error_code.as_ref().map(|s| s.to_string()),
            retry_at_ms: req.retry_at_ms,
            quota_scope,
            wording_only_ban: req.wording_only_ban,
            message: req.message.clone(),
            html_or_edge_403: req.html_or_edge_403,
            quota_exhausted_confirmed: req.quota_exhausted_confirmed,
        };
        let obs = match channel.platform() {
            Platform::Claude => {
                let raw = claude::Evidence {
                    http,
                    quota_headers: Vec::new(),
                };
                claude::observe(origin, &raw)
            }
            Platform::Codex => {
                let health = req
                    .raw_json
                    .as_ref()
                    .and_then(|v| v.get("health"))
                    .and_then(|v| serde_json::from_value::<codex::Health>(v.clone()).ok());
                let raw = codex::Evidence {
                    http,
                    health,
                    codex_limited_until_ms: req.codex_limited_until_ms,
                    grant_dead: req.grant_dead,
                };
                codex::observe(origin, &raw)
            }
            Platform::Gemini => {
                let raw = gemini::Evidence {
                    eligibility: req.eligibility.as_deref().map(str::to_owned),
                    http,
                    model: req
                        .raw_json
                        .as_ref()
                        .and_then(|raw| raw["model"].as_str())
                        .map(str::to_owned),
                    upstream_reason: req.upstream_reason.as_ref().map(|s| s.to_string()),
                    validation_url: req.validation_url.clone(),
                    appeal_url: req.appeal_url.clone(),
                };
                gemini::observe(origin, &raw)
            }
        };
        let out = self.apply_observation(
            node_type,
            &req.node_key,
            channel,
            obs,
            cfg,
            delta_ring,
            now_ms,
        );
        HealthObserveResponse {
            ok: true,
            accepted: out.accepted,
            mode,
            breaker_tripped: out.breaker_tripped,
            verdict: out.verdict.and_then(|v| serde_json::to_value(v).ok()),
        }
    }

    pub fn credential_replaced_request(
        &self,
        req: &HealthCredentialReplacedRequest,
        delta_ring: &DirtyDeltaRing,
        now_ms: u64,
    ) -> HealthCredentialReplacedResponse {
        let Some((node_type, node_id)) = Self::infer_node_type_and_id(req.node_key.as_str()) else {
            return HealthCredentialReplacedResponse {
                ok: false,
                cleared: false,
                verdict: None,
            };
        };
        let Some(channel) = self.node_channel(&req.node_key, node_type, req.channel.as_deref())
        else {
            return HealthCredentialReplacedResponse {
                ok: false,
                cleared: false,
                verdict: None,
            };
        };
        let source = req
            .source
            .as_deref()
            .and_then(parse_source)
            .filter(|s| matches!(s, Source::Refresh | Source::Inference))
            .unwrap_or(Source::Refresh);
        let observed_at_ms = req.observed_at_ms.unwrap_or(now_ms).min(now_ms);
        let tr = reset_for_new_credential(channel, source, observed_at_ms, now_ms);
        let cleared = channel == Channel::GeminiHost || !tr.events.is_empty();
        let v = verdict(&tr.state, now_ms);
        self.states.insert(req.node_key.clone(), tr.state);
        self.clear_all_persisted_for_node(node_type, &req.node_key, node_id.as_str(), delta_ring);
        HealthCredentialReplacedResponse {
            ok: true,
            cleared,
            verdict: serde_json::to_value(v).ok(),
        }
    }

    pub fn clear_recoverable_node(
        &self,
        node_key: &NodeKey,
        clear_ban: bool,
        delta_ring: &DirtyDeltaRing,
        now_ms: u64,
    ) -> bool {
        let Some((node_type, node_id)) = Self::infer_node_type_and_id(node_key.as_str()) else {
            return false;
        };
        let Some(channel) = self.node_channel(node_key, node_type, None) else {
            return false;
        };
        let prev = self
            .states
            .get(node_key)
            .map(|e| e.value().clone())
            .unwrap_or_else(|| HealthState::new(channel));
        let tr = clear_recoverable(prev.clone(), clear_ban, now_ms, now_ms);
        let changed = !tr.events.is_empty() || tr.state != prev;
        if changed {
            self.sync_persisted_slots(
                node_type,
                node_key,
                node_id.as_str(),
                &tr.state,
                delta_ring,
                now_ms,
                true,
                |_| true,
            );
            self.states.insert(node_key.clone(), tr.state);
        }
        changed
    }

    pub fn record_control_plane_enable_shadow_diff(
        &self,
        node_type: NodeType,
        node_key: &NodeKey,
        now_ms: u64,
    ) {
        let Some(platform) = Self::platform_for_node_type(node_type) else {
            return;
        };
        if let Some(v) = self.verdict_for(node_key.as_str(), now_ms) {
            if v.quarantined {
                self.maybe_record_shadow_diff(
                    platform,
                    node_key,
                    now_ms,
                    true,
                    Some(CompactString::const_new("control_plane_enable")),
                    &v,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_observation(
        &self,
        node_type: NodeType,
        node_key: &NodeKey,
        channel: Channel,
        observation: Observation,
        cfg: &ConfigSnapshot,
        delta_ring: &DirtyDeltaRing,
        now_ms: u64,
    ) -> ObserveOutcome {
        let platform = channel.platform();
        self.count_obs(platform);
        // Serialize read/reduce/persist per node so a recheck never overwrites a concurrent inference rejection.
        let entry = self.states.entry(node_key.clone());
        let prev = match &entry {
            dashmap::mapref::entry::Entry::Occupied(e) => e.get().clone(),
            dashmap::mapref::entry::Entry::Vacant(_) => HealthState::new(channel),
        };
        // Re-confirming an inherited revocation keeps terminal state without double-counting the fleet breaker.
        let inherited = node_type == NodeType::CodexVm && self.inherited.contains(node_key);
        let confirmed = inherited
            && observation
                .signals
                .iter()
                .any(|s| s.code == ReasonCode::CredentialRevoked)
            && export_long_lived_slots(&prev, now_ms).iter().any(|s| {
                s.code == ReasonCode::CredentialRevoked
                    && s.observed_at_ms <= observation.observed_at_ms
                    && observation.observed_at_ms <= now_ms
            });
        let tr = apply(prev, observation, now_ms);
        let accepted = tr.events.len().max(usize::from(confirmed));
        let entered_quarantine = tr.events.iter().any(|ev| {
            matches!(
                ev.evidence.code,
                ReasonCode::AccountBanned
                    | ReasonCode::CredentialRevoked
                    | ReasonCode::BanSuspected
                    | ReasonCode::Reauth
                    | ReasonCode::IdentityDrift
                    | ReasonCode::VerifyAccount
                    | ReasonCode::LocationUnsupported
                    | ReasonCode::ClientUnsupported
                    | ReasonCode::AccountIneligible
            )
        });
        let total_nodes = cfg
            .nodes
            .iter()
            .filter(|n| Self::platform_for_node_type(n.node_type) == Some(platform))
            .count()
            .max(1);
        let breaker_tripped = {
            let mut b = self.breaker.lock();
            if entered_quarantine {
                b.record_incident(platform, node_key.as_str(), now_ms, total_nodes)
            } else {
                b.is_tripped(platform)
            }
        };
        let mode = cfg.credential_health.mode_for_node_type(node_type);
        if (mode == CredentialHealthMode::Enforce || channel == Channel::GeminiHost)
            && entered_quarantine
            && breaker_tripped
        {
            drop(entry);
            return ObserveOutcome {
                verdict: self.verdict_for(node_key.as_str(), now_ms),
                breaker_tripped: true,
                accepted: 0,
                quarantine_suppressed: true,
            };
        }
        let v = verdict(&tr.state, now_ms);
        if let Some((_, node_id)) = Self::infer_node_type_and_id(node_key.as_str()) {
            if inherited && accepted > 0 {
                self.inherited.remove(node_key);
            }
            // Host path faults are transient; renewing their probe must not overwrite an earlier test or held quota.
            let path_only =
                channel == Channel::GeminiHost && tr.events.iter().all(|e| e.axis == Axis::Path);
            self.sync_persisted_slots(
                node_type,
                node_key,
                node_id.as_str(),
                &tr.state,
                delta_ring,
                now_ms,
                accepted > 0 && !path_only,
                |slot| {
                    !inherited
                        || (confirmed && slot.code == ReasonCode::CredentialRevoked)
                        || tr
                            .events
                            .iter()
                            .any(|e| e.axis == slot.axis && e.scope == slot.scope)
                },
            );
        }
        entry.insert(tr.state);
        ObserveOutcome {
            verdict: Some(v),
            breaker_tripped,
            accepted,
            quarantine_suppressed: false,
        }
    }

    fn clear_all_persisted_for_node(
        &self,
        node_type: NodeType,
        node_key: &NodeKey,
        node_id: &str,
        delta_ring: &DirtyDeltaRing,
    ) {
        self.inherited.remove(node_key);
        if let Some((_, prev_keys)) = self.persisted_keys.remove(node_key) {
            for (axis, scope_kind, scope_id) in prev_keys {
                delta_ring.record_credential_health_delete(CredentialHealthDeleteKeyDto {
                    codex_grant: self.grant(node_key),
                    node_key: node_key.clone(),
                    node_type,
                    node_id: CompactString::from(node_id),
                    axis,
                    scope_kind,
                    scope_id,
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_persisted_slots(
        &self,
        node_type: NodeType,
        node_key: &NodeKey,
        node_id: &str,
        state: &HealthState,
        delta_ring: &DirtyDeltaRing,
        now_ms: u64,
        emit_upserts: bool,
        observed: impl Fn(&PersistedHealthSlot) -> bool,
    ) {
        let slots = export_long_lived_slots(state, now_ms);
        let mut next_keys = HashSet::with_capacity(slots.len());
        let mut next_dtos = Vec::with_capacity(slots.len());
        for s in &slots {
            next_keys.insert(slot_key(s));
            if !observed(s) {
                continue;
            }
            next_dtos.push(slot_to_dto(
                node_type,
                node_key,
                node_id,
                s,
                now_ms,
                self.grant(node_key),
                self.gemini_generations
                    .get(node_key)
                    .as_ref()
                    .and_then(|g| g.as_deref()),
            ));
        }

        let prev_keys = self
            .persisted_keys
            .get(node_key)
            .map(|r| r.value().clone())
            .unwrap_or_default();
        for old_key in prev_keys.difference(&next_keys) {
            delta_ring.record_credential_health_delete(CredentialHealthDeleteKeyDto {
                codex_grant: self.grant(node_key),
                node_key: node_key.clone(),
                node_type,
                node_id: CompactString::from(node_id),
                axis: old_key.0.clone(),
                scope_kind: old_key.1.clone(),
                scope_id: old_key.2.clone(),
            });
        }
        if emit_upserts || next_keys != prev_keys {
            for dto in next_dtos {
                delta_ring.record_credential_health_upsert(dto);
            }
        }
        if next_keys.is_empty() {
            self.persisted_keys.remove(node_key);
        } else {
            self.persisted_keys.insert(node_key.clone(), next_keys);
        }
    }

    fn maybe_record_shadow_diff(
        &self,
        platform: Platform,
        node_key: &NodeKey,
        now_ms: u64,
        legacy_schedulable: bool,
        legacy_reason: Option<CompactString>,
        v: &Verdict,
    ) {
        let shadow_sched = match v.schedulability {
            Schedulability::Eligible => "eligible",
            Schedulability::Restricted { .. } => "restricted",
            Schedulability::Blocked => "blocked",
        };
        let shadow_blocked = matches!(v.schedulability, Schedulability::Blocked) || v.quarantined;
        let legacy_blocked = !legacy_schedulable;
        if shadow_blocked == legacy_blocked {
            return;
        }
        self.count_diff(platform);
        let shadow_cred = match v.credential {
            CredentialState::Unknown => "unknown",
            CredentialState::Valid => "valid",
            CredentialState::SuspectedBan { .. } => "suspected_ban",
            CredentialState::NeedsUserAction { .. } => "needs_user_action",
            CredentialState::Revoked => "revoked",
            CredentialState::Banned => "banned",
        };
        let shadow_reason = v
            .findings
            .first()
            .and_then(|f| enum_snake(&f.code))
            .map(CompactString::from);
        let entry = HealthShadowDiffEntry {
            observed_at_ms: now_ms,
            node_key: node_key.clone(),
            platform: CompactString::const_new(Self::platform_str(platform)),
            legacy_schedulable,
            legacy_reason,
            shadow_schedulability: CompactString::const_new(shadow_sched),
            shadow_credential: CompactString::const_new(shadow_cred),
            shadow_quarantined: v.quarantined,
            shadow_reason,
        };
        let mut q = self.recent_diffs.lock();
        if q.len() >= RECENT_DIFF_CAP {
            q.pop_front();
        }
        q.push_back(entry);
    }
}

fn enum_snake<T: serde::Serialize>(val: &T) -> Option<String> {
    serde_json::to_string(val)
        .ok()
        .map(|s| s.trim_matches('"').to_owned())
}

fn de_enum_snake<T: serde::de::DeserializeOwned>(raw: &str) -> Option<T> {
    let quoted = serde_json::to_string(raw.trim()).ok()?;
    serde_json::from_str(&quoted).ok()
}

fn parse_source(raw: &str) -> Option<Source> {
    de_enum_snake(raw)
}

fn scope_parts(scope: &Scope) -> (CompactString, CompactString) {
    match scope {
        Scope::Account => (
            CompactString::const_new("account"),
            CompactString::default(),
        ),
        Scope::Model(m) => (
            CompactString::const_new("model"),
            CompactString::from(m.as_str()),
        ),
        Scope::QuotaGroup(g) => (
            CompactString::const_new("quota_group"),
            CompactString::from(g.as_str()),
        ),
    }
}

fn parse_scope(kind: &str, id: &str) -> Option<Scope> {
    match kind.trim() {
        "account" | "" => Some(Scope::Account),
        "model" => Some(Scope::Model(id.to_owned())),
        "quota_group" => Some(Scope::QuotaGroup(id.to_owned())),
        _ => None,
    }
}

fn slot_key(slot: &PersistedHealthSlot) -> PersistedSlotKey {
    let axis = enum_snake(&slot.axis).unwrap_or_else(|| "credential".to_owned());
    let (sk, sid) = scope_parts(&slot.scope);
    (CompactString::from(axis), sk, sid)
}

fn slot_to_dto(
    node_type: NodeType,
    node_key: &NodeKey,
    node_id: &str,
    slot: &PersistedHealthSlot,
    now_ms: u64,
    codex_grant: CodexGrant,
    generation: Option<&str>,
) -> PersistedCredentialHealthDto {
    let (scope_kind, scope_id) = scope_parts(&slot.scope);
    PersistedCredentialHealthDto {
        codex_grant,
        node_key: node_key.clone(),
        node_type,
        node_id: CompactString::from(node_id),
        channel: CompactString::from(enum_snake(&slot.channel).unwrap_or_default()),
        axis: CompactString::from(enum_snake(&slot.axis).unwrap_or_default()),
        scope_kind,
        scope_id,
        code: CompactString::from(enum_snake(&slot.code).unwrap_or_default()),
        source: CompactString::from(enum_snake(&slot.source).unwrap_or_default()),
        observed_at_ms: slot.observed_at_ms,
        until_ms: slot.until_ms,
        confirm_deadline_ms: slot.confirm_deadline_ms,
        history_json: if node_type == NodeType::GeminiEnv {
            serde_json::json!({"credential_generation":generation,"last_test":slot.last_test,"history":slot.history,"message":slot.message,"action_url":slot.action_url,"http_status":slot.http_status}).to_string()
        } else {
            serde_json::to_string(&slot.history).unwrap_or_else(|_| "[]".to_owned())
        },
        updated_at_ms: now_ms,
    }
}

fn dto_to_slot(
    dto: &PersistedCredentialHealthDto,
    generation: Option<&str>,
) -> Option<PersistedHealthSlot> {
    let channel: Channel = de_enum_snake(dto.channel.as_str())?;
    let axis: Axis = de_enum_snake(dto.axis.as_str())?;
    let scope = parse_scope(dto.scope_kind.as_str(), dto.scope_id.as_str())?;
    let code: ReasonCode = de_enum_snake(dto.code.as_str())?;
    let source: Source = de_enum_snake(dto.source.as_str())?;
    let detail = serde_json::from_str::<Value>(&dto.history_json).unwrap_or_default();
    if dto.node_type == NodeType::GeminiEnv
        && detail["credential_generation"].as_str() != generation
    {
        return None;
    }
    let history: Vec<Evidence> =
        serde_json::from_value(detail.get("history").unwrap_or(&detail).clone())
            .unwrap_or_default();
    Some(PersistedHealthSlot {
        last_test: serde_json::from_value(detail["last_test"].clone()).ok(),
        http_status: detail["http_status"]
            .as_u64()
            .and_then(|v| u16::try_from(v).ok()),
        message: detail["message"].as_str().map(str::to_owned),
        action_url: detail["action_url"].as_str().map(str::to_owned),
        channel,
        axis,
        scope,
        code,
        source,
        observed_at_ms: dto.observed_at_ms,
        until_ms: dto.until_ms,
        confirm_deadline_ms: dto.confirm_deadline_ms,
        history,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use compact_str::CompactString;
    use scheduler_proto::{
        AcquireRequest, BackendNodeConfig, BootstrapRequest, ConfigSnapshot, CredentialHealthMode,
        CredentialHealthPolicy, DrainRequest, ErrorClass, HealthBreakerResetRequest,
        HealthCredentialReplacedRequest, HealthObserveRequest, MainPoolKind, NodeCapacityConfig,
        NodeKey, NodeTelemetryUpdate, NodeType, PoolConfig, PoolId, PoolMemberConfig, Provider,
        ProviderScope, ReleaseOutcome, ReleaseRequest, Role, TelemetryBatchRequest,
        TelemetrySource, UnavailableReason, UnrestRequest,
    };

    use crate::{EngineOptions, ManualClock, SchedulerEngine};

    fn test_node(id: &str, node_type: NodeType, provider: Provider) -> BackendNodeConfig {
        let prefix = node_type.as_str();
        BackendNodeConfig {
            node_key: NodeKey::from(format!("{prefix}:{id}")),
            node_type,
            node_id: CompactString::from(id),
            provider,
            protocol: None,
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: Default::default(),
            weight_tier: 5,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: NodeCapacityConfig {
                max_concurrency: 4,
                max_sessions: 4,
                ..Default::default()
            },
            enabled: true,
            temp_unschedulable_until_ms: None,
            temp_unschedulable_reason: None,
            quota_override: None,
            model_allowlist: vec![],
            active_hours_window: None,
            account_session_key: None,
            has_spendable_credits: None,
            codex_credits_expires_at_ms: None,
            codex_credits_balance: None,
        }
    }

    fn setup_engine(
        clock: Arc<ManualClock>,
        policy: CredentialHealthPolicy,
        nodes: Vec<BackendNodeConfig>,
    ) -> SchedulerEngine {
        let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock);
        let members: Vec<PoolMemberConfig> = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| PoolMemberConfig {
                node_key: n.node_key.clone(),
                node_type: n.node_type,
                node_id: n.node_id.clone(),
                enabled: true,
                member_role: Default::default(),
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: i as i32,
            })
            .collect();
        let pool = PoolConfig {
            id: PoolId::from("pool_1"),
            slug: CompactString::const_new("pool-1"),
            name: CompactString::const_new("Pool 1"),
            provider_scope: ProviderScope::Anthropic,
            main_pool: Some(MainPoolKind::Anthropic),
            members,
            ..Default::default()
        };
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep1"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                pools: vec![pool],
                nodes: nodes.clone(),
                gemini_turn_bindings: nodes
                    .iter()
                    .filter(|n| n.node_type == NodeType::GeminiEnv)
                    .map(|n| (n.node_key.clone(), Default::default()))
                    .collect(),
                credential_health: policy,
                ..Default::default()
            },
            initial_telemetry: nodes
                .iter()
                .map(|n| NodeTelemetryUpdate {
                    node_key: n.node_key.clone(),
                    schedulable: Some(true),
                    proxy_ready: Some(true),
                    crag_license_ok: Some(true),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        });
        engine
    }

    fn acq_req(req_id: &str) -> AcquireRequest {
        serde_json::from_value(serde_json::json!({
            "request_id": req_id,
            "attempt_no": 1,
            "controller_epoch": "ep1",
            "min_config_version": 1,
            "origin_pool_id": "pool_1",
            "api_key_scope": {
                "api_key_id": "ak_test",
                "pool_binding_mode": "legacy_scope",
                "allowed_pool_ids": ["pool_1"]
            },
            "model": "claude-sonnet-4",
            "model_family": "claude",
            "protocol": "anthropic",
            "session_id": format!("sess-{req_id}"),
            "no_queue": true,
        }))
        .expect("valid AcquireRequest")
    }

    #[tokio::test]
    async fn identity_drift_requires_replacement_and_only_enforce_blocks_dispatch() {
        for mode in [
            CredentialHealthMode::Enforce,
            CredentialHealthMode::Shadow,
            CredentialHealthMode::Off,
        ] {
            let clock = Arc::new(ManualClock::new(10_000));
            let make_engine = || {
                setup_engine(
                    clock.clone(),
                    CredentialHealthPolicy {
                        claude: mode,
                        ..Default::default()
                    },
                    vec![test_node("vm1", NodeType::ClaudeVm, Provider::Anthropic)],
                )
            };
            let engine = make_engine();
            let lease = engine.acquire(acq_req("drift")).await.unwrap();
            engine.release(ReleaseRequest {
                lease_id: lease.lease_id,
                outcome: ReleaseOutcome::Error,
                http_status: Some(409),
                error_class: Some(ErrorClass::AuthError),
                error_signature: Some("principal_identity_drift".into()),
                ..Default::default()
            });
            let enforce = mode == CredentialHealthMode::Enforce;
            let live = engine.live_snapshot();
            let node = &live.nodes[0];
            assert_eq!(node.schedulable, !enforce, "{mode:?}");
            assert!(!node.permanent_unschedulable);
            let drain = engine.drain_persistence(DrainRequest::default()).unwrap();
            let rows = &drain.credential_health_upserts;
            assert!(engine.acquire(acq_req("next")).await.is_err(), "{mode:?}");
            if enforce {
                assert_eq!(node.node_cooldown_until_ms, 0);
            }
            if mode == CredentialHealthMode::Off {
                assert!(rows.is_empty());
                continue;
            }
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].code, "identity_drift");
            assert_eq!(rows[0].until_ms, 0);
            assert_eq!(
                node.health_verdict.as_ref().unwrap()["findings"][0]["recovery"],
                serde_json::json!({"kind":"user_action","action":"reauth"})
            );
            assert_eq!(
                node.health_verdict.as_ref().unwrap()["findings"][0]["code"],
                "identity_drift"
            );
            assert_eq!(
                node.unschedulable_reason.as_deref(),
                enforce.then_some("identity_drift")
            );
            clock.advance_ms(7 * 86_400_000);
            let restored = make_engine();
            assert_eq!(restored.hydrate_credential_health_states(rows), 1);
            let key = NodeKey::from("claude_vm:vm1");
            for source in ["refresh", "inference"] {
                restored.observe_health(HealthObserveRequest {
                    node_key: key.clone(),
                    source: source.into(),
                    http_status: Some(200),
                    ..Default::default()
                });
            }
            for source in [TelemetrySource::ControlPlane, TelemetrySource::DataPlane] {
                restored.update_telemetry_from(
                    source,
                    TelemetryBatchRequest {
                        source,
                        nodes: vec![NodeTelemetryUpdate {
                            node_key: key.clone(),
                            schedulable: Some(true),
                            unschedulable_reason: Some(None),
                            ..Default::default()
                        }],
                    },
                );
                assert_eq!(restored.live_snapshot().nodes[0].schedulable, !enforce);
            }
            restored.unrest(UnrestRequest {
                node_key: key.clone(),
                clear_ban: true,
                ..Default::default()
            });
            let live = restored.live_snapshot();
            assert_eq!(live.nodes[0].schedulable, !enforce);
            assert_eq!(
                live.nodes[0].health_verdict.as_ref().unwrap()["findings"][0]["code"],
                "identity_drift"
            );
            assert_eq!(
                restored.acquire(acq_req("after-restart")).await.is_err(),
                enforce
            );
            for (config_version, next) in [
                (2, CredentialHealthMode::Shadow),
                (3, CredentialHealthMode::Enforce),
            ] {
                let mut config_snapshot = restored.config_snapshot().raw.clone();
                config_snapshot.credential_health.claude = next;
                restored.sync_config(scheduler_proto::ConfigSyncRequest {
                    config_version,
                    config_snapshot,
                });
                assert_eq!(
                    restored.live_snapshot().nodes[0].schedulable,
                    next == CredentialHealthMode::Shadow
                );
            }
            assert!(
                restored
                    .credential_replaced(HealthCredentialReplacedRequest {
                        node_key: key,
                        ..Default::default()
                    })
                    .cleared
            );
            assert!(restored.acquire(acq_req("relogin")).await.is_ok());
            assert_eq!(
                restored
                    .drain_persistence(DrainRequest::default())
                    .unwrap()
                    .credential_health_deletes
                    .len(),
                1
            );
        }
    }

    #[test]
    fn identity_drift_excludes_expiry_throttling_outages_and_unrelated_conflicts() {
        for (kind, provider) in [
            (NodeType::CodexVm, Provider::Openai),
            (NodeType::ClaudeVm, Provider::Anthropic),
        ] {
            for (status, code) in [
                (401, "token_expired"),
                (429, "rate_limited"),
                (503, "overloaded"),
                (502, "principal_identity_drift"),
                (409, "account_generation_mismatch"),
                (409, "principal_identity_drift"),
            ] {
                let engine = setup_engine(
                    Arc::new(ManualClock::new(10_000)),
                    CredentialHealthPolicy::default(),
                    vec![test_node("vm1", kind, provider)],
                );
                let response = engine.observe_health(HealthObserveRequest {
                    node_key: format!("{}:vm1", kind.as_str()).into(),
                    source: "inference".into(),
                    http_status: Some(status),
                    error_code: Some(code.into()),
                    message: Some("principal_identity_drift".into()),
                    ..Default::default()
                });
                assert!(response.ok);
                let drift = status == 409 && code == "principal_identity_drift";
                let live = engine.live_snapshot();
                assert_eq!(
                    live.nodes[0].unschedulable_reason.as_deref() == Some("identity_drift"),
                    drift,
                    "{kind:?} {status} {code}"
                );
                assert_eq!(
                    engine
                        .drain_persistence(DrainRequest::default())
                        .unwrap()
                        .credential_health_upserts
                        .iter()
                        .any(|row| row.code == "identity_drift"),
                    drift
                );
            }
        }
    }

    #[tokio::test]
    async fn identity_drift_keeps_auth_cooldown_and_lock_when_quarantine_is_inactive() {
        for mode in [
            CredentialHealthMode::Shadow,
            CredentialHealthMode::Off,
            CredentialHealthMode::Enforce,
        ] {
            let clock = Arc::new(ManualClock::new(10_000));
            let engine = setup_engine(
                clock.clone(),
                CredentialHealthPolicy {
                    claude: mode,
                    ..Default::default()
                },
                (0..7)
                    .map(|i| test_node(&format!("vm{i}"), NodeType::ClaudeVm, Provider::Anthropic))
                    .collect(),
            );
            if mode == CredentialHealthMode::Enforce {
                for i in 0..6 {
                    let response = engine.observe_health(HealthObserveRequest {
                        node_key: format!("claude_vm:vm{i}").into(),
                        source: "inference".into(),
                        http_status: Some(403),
                        wording_only_ban: true,
                        ..Default::default()
                    });
                    assert_eq!(response.breaker_tripped, i == 5);
                }
            }
            let request = |id: &str| {
                let mut req = acq_req(id);
                req.exclude_nodes = (0..6).map(|i| format!("claude_vm:vm{i}").into()).collect();
                req
            };
            for (i, delay) in [30_000, 60_000, 0].into_iter().enumerate() {
                let lease = engine
                    .acquire(request(&format!("attempt-{i}")))
                    .await
                    .unwrap();
                assert_eq!(lease.selected_node.node_key, "claude_vm:vm6");
                engine.release(ReleaseRequest {
                    lease_id: lease.lease_id,
                    outcome: ReleaseOutcome::Error,
                    http_status: Some(409),
                    error_class: Some(ErrorClass::AuthError),
                    error_signature: Some("principal_identity_drift".into()),
                    ..Default::default()
                });
                let live = engine.live_snapshot();
                let node = live
                    .nodes
                    .iter()
                    .find(|n| n.node_key == "claude_vm:vm6")
                    .unwrap();
                assert!(
                    engine
                        .acquire(request(&format!("immediate-{i}")))
                        .await
                        .is_err(),
                    "{mode:?} {i}"
                );
                assert_eq!(
                    node.node_cooldown_until_ms.saturating_sub(engine.now_ms()),
                    delay,
                    "{mode:?} {i}"
                );
                assert_eq!(
                    node.unschedulable_reason.as_deref(),
                    (delay == 0).then_some("auth_dead")
                );
                if delay > 0 {
                    assert_eq!(node.node_cooldown_reason.as_deref(), Some("auth_error"));
                    clock.advance_ms(delay);
                }
            }
            let mut config_snapshot = engine.config_snapshot().raw.clone();
            config_snapshot.credential_health.claude = CredentialHealthMode::Shadow;
            engine.sync_config(scheduler_proto::ConfigSyncRequest {
                config_version: 2,
                config_snapshot,
            });
            assert!(engine.acquire(request("after-switch")).await.is_err());
            let live = engine.live_snapshot();
            let node = live
                .nodes
                .iter()
                .find(|n| n.node_key == "claude_vm:vm6")
                .unwrap();
            assert_eq!(node.unschedulable_reason.as_deref(), Some("auth_dead"));
        }
    }

    #[test]
    fn identity_drift_mode_change_preserves_a_separate_permanent_ban() {
        let engine = setup_engine(
            Arc::new(ManualClock::new(10_000)),
            CredentialHealthPolicy::default(),
            vec![test_node("vm1", NodeType::ClaudeVm, Provider::Anthropic)],
        );
        let key = NodeKey::from("claude_vm:vm1");
        engine.observe_health(HealthObserveRequest {
            node_key: key.clone(),
            source: "inference".into(),
            http_status: Some(409),
            error_code: Some("principal_identity_drift".into()),
            ..Default::default()
        });
        assert!(engine.identity_drift_locked(&key));
        engine.hydrate_persisted_state(
            &[],
            &[scheduler_proto::NodePenaltyDto {
                node_type: NodeType::ClaudeVm,
                node_key: key.clone(),
                node_id: "vm1".into(),
                permanent: true,
                reason: "permanent_ban".into(),
                model_scope: "*".into(),
                ladder_step: 0,
                cooldown_until_ms: 0,
                updated_at_ms: 10_000,
                codex_grant: Default::default(),
            }],
            &[],
        );
        let mut config_snapshot = engine.config_snapshot().raw.clone();
        config_snapshot.credential_health.claude = CredentialHealthMode::Shadow;
        engine.sync_config(scheduler_proto::ConfigSyncRequest {
            config_version: 2,
            config_snapshot,
        });
        let live = engine.live_snapshot();
        assert!(live.nodes[0].permanent_unschedulable);
        assert!(!live.nodes[0].schedulable);
        assert!(!engine.is_node_effectively_schedulable(&key));
    }

    #[tokio::test]
    async fn shadow_mode_preserves_legacy_behavior_and_records_diffs() {
        let clock = Arc::new(ManualClock::new(10_000));
        let engine = setup_engine(
            clock.clone(),
            CredentialHealthPolicy {
                claude: CredentialHealthMode::Shadow,
                codex: CredentialHealthMode::Off,
                gemini: CredentialHealthMode::Off,
            },
            vec![test_node("vm1", NodeType::ClaudeVm, Provider::Anthropic)],
        );
        let acq = engine.acquire(acq_req("r1")).await.unwrap();
        assert_eq!(acq.selected_node.node_key, "claude_vm:vm1");
        engine.release(ReleaseRequest {
            lease_id: acq.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(403),
            error_class: Some(ErrorClass::PermanentBan),
            wording_only_ban: true,
            ..Default::default()
        });

        let live = engine.live_snapshot();
        let node = &live.nodes[0];
        assert!(node.permanent_unschedulable);
        assert!(
            node.unavailable_reasons
                .contains(&UnavailableReason::PermanentBan)
        );
        assert_eq!(node.health_mode, Some(CredentialHealthMode::Shadow));
        assert!(node.health_verdict.is_some());

        let drain = engine.drain_persistence(DrainRequest::default()).unwrap();
        assert_eq!(drain.credential_health_upserts.len(), 1);
        assert_eq!(drain.credential_health_upserts[0].code, "ban_suspected");

        let report = engine.health_shadow_report();
        assert_eq!(report.platforms[0].observations, 1);
    }

    #[tokio::test]
    async fn enforce_mode_suspected_ban_quarantine_recovery_and_control_plane_guard() {
        let clock = Arc::new(ManualClock::new(10_000));
        let engine = setup_engine(
            clock.clone(),
            CredentialHealthPolicy {
                claude: CredentialHealthMode::Enforce,
                ..Default::default()
            },
            vec![test_node("vm1", NodeType::ClaudeVm, Provider::Anthropic)],
        );

        let acq1 = engine.acquire(acq_req("r1")).await.unwrap();
        engine.release(ReleaseRequest {
            lease_id: acq1.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(403),
            error_class: Some(ErrorClass::PermanentBan),
            wording_only_ban: true,
            ..Default::default()
        });

        let live1 = engine.live_snapshot();
        let node1 = &live1.nodes[0];
        assert!(!node1.permanent_unschedulable);
        assert!(node1.schedulable);
        assert_eq!(node1.node_cooldown_reason.as_deref(), Some("ban_suspected"));
        assert!(
            node1
                .unavailable_reasons
                .contains(&UnavailableReason::BanSuspected)
        );

        engine.update_telemetry_from(
            TelemetrySource::ControlPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: NodeKey::from("claude_vm:vm1"),
                    schedulable: Some(true),
                    ..Default::default()
                }],
            },
        );
        let live_after_cp_suspected = engine.live_snapshot();
        assert!(live_after_cp_suspected.nodes[0].schedulable);
        assert!(
            live_after_cp_suspected.nodes[0]
                .unavailable_reasons
                .contains(&UnavailableReason::BanSuspected)
        );

        clock.advance_ms(305_000);
        let acq2 = engine.acquire(acq_req("r2")).await.unwrap();
        engine.release(ReleaseRequest {
            lease_id: acq2.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(403),
            error_class: Some(ErrorClass::PermanentBan),
            wording_only_ban: true,
            ..Default::default()
        });
        let live2 = engine.live_snapshot();
        assert!(live2.nodes[0].permanent_unschedulable);
        assert!(
            live2.nodes[0]
                .unavailable_reasons
                .contains(&UnavailableReason::PermanentBan)
        );

        engine.update_telemetry_from(
            TelemetrySource::ControlPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: NodeKey::from("claude_vm:vm1"),
                    schedulable: Some(false),
                    ..Default::default()
                }],
            },
        );
        engine.update_telemetry_from(
            TelemetrySource::ControlPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: NodeKey::from("claude_vm:vm1"),
                    schedulable: Some(true),
                    ..Default::default()
                }],
            },
        );
        let live_after_cp_blocked = engine.live_snapshot();
        assert!(!live_after_cp_blocked.nodes[0].schedulable);

        engine.drain_persistence(DrainRequest::default()).unwrap();
        let cr = engine.credential_replaced(HealthCredentialReplacedRequest {
            node_key: NodeKey::from("claude_vm:vm1"),
            ..Default::default()
        });
        assert!(cr.cleared);
        let drain_del = engine.drain_persistence(DrainRequest::default()).unwrap();
        assert_eq!(drain_del.credential_health_deletes.len(), 1);
        let live_after_cr = engine.live_snapshot();
        assert!(!live_after_cr.nodes[0].permanent_unschedulable);
        engine.update_telemetry_from(
            TelemetrySource::ControlPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: NodeKey::from("claude_vm:vm1"),
                    schedulable: Some(true),
                    ..Default::default()
                }],
            },
        );
        assert!(engine.live_snapshot().nodes[0].schedulable);
    }

    #[tokio::test]
    async fn enforce_mode_post_quarantine_ok_clears_and_fleet_breaker_halts_quarantine() {
        let clock = Arc::new(ManualClock::new(10_000));
        let nodes = (0..6)
            .map(|i| test_node(&format!("vm{i}"), NodeType::ClaudeVm, Provider::Anthropic))
            .collect();
        let engine = setup_engine(
            clock.clone(),
            CredentialHealthPolicy {
                claude: CredentialHealthMode::Enforce,
                ..Default::default()
            },
            nodes,
        );

        for i in 0..5 {
            let r = engine.observe_health(HealthObserveRequest {
                node_key: NodeKey::from(format!("claude_vm:vm{i}")),
                source: CompactString::const_new("inference"),
                http_status: Some(403),
                wording_only_ban: true,
                ..Default::default()
            });
            assert!(!r.breaker_tripped);
        }
        let r6 = engine.observe_health(HealthObserveRequest {
            node_key: NodeKey::from("claude_vm:vm5"),
            source: CompactString::const_new("inference"),
            http_status: Some(403),
            wording_only_ban: true,
            ..Default::default()
        });
        assert!(r6.breaker_tripped);
        assert_eq!(r6.accepted, 0);

        let reset = engine.reset_health_breaker(HealthBreakerResetRequest {
            platform: CompactString::const_new("claude"),
        });
        assert!(reset.ok);

        clock.advance_ms(305_000);
        let mut pin_req = acq_req("post-quarantine-ok");
        pin_req.is_admin_diagnostic = true;
        pin_req.pin_node_key = Some(NodeKey::from("claude_vm:vm0"));
        let acq = engine.acquire(pin_req).await.unwrap();
        assert_eq!(acq.selected_node.node_key, "claude_vm:vm0");
        let commit_res = engine.commit(scheduler_proto::CommitRequest {
            lease_id: acq.lease_id.clone(),
        });
        assert!(commit_res.ok && commit_res.committed);
        engine.release(ReleaseRequest {
            lease_id: acq.lease_id,
            outcome: ReleaseOutcome::Ok,
            ..Default::default()
        });
        let live_vm0 = engine
            .live_snapshot()
            .nodes
            .into_iter()
            .find(|n| n.node_key == "claude_vm:vm0")
            .unwrap();
        assert_eq!(live_vm0.node_cooldown_reason, None);
        assert!(
            live_vm0
                .health_verdict
                .as_ref()
                .is_some_and(|v| v["quarantined"] == false)
        );

        engine.unrest(UnrestRequest {
            node_key: NodeKey::from("claude_vm:vm1"),
            clear_ban: true,
            ..Default::default()
        });
        assert!(!engine.health_shadow_report().platforms[0].breaker_tripped);
    }

    #[tokio::test]
    async fn enforce_mode_aligns_claude_fable_codex_strikes_and_gemini_503_and_unrest() {
        let clock = Arc::new(ManualClock::new(10_000));
        let engine = setup_engine(
            clock.clone(),
            CredentialHealthPolicy {
                claude: CredentialHealthMode::Enforce,
                codex: CredentialHealthMode::Enforce,
                gemini: CredentialHealthMode::Enforce,
            },
            vec![
                test_node("c1", NodeType::ClaudeVm, Provider::Anthropic),
                test_node("x1", NodeType::CodexVm, Provider::Openai),
                test_node("g1", NodeType::GeminiEnv, Provider::Google),
            ],
        );
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep1"),
            role: Role::Leader,
            config_version: Some(2),
            config_snapshot: ConfigSnapshot {
                config_version: 2,
                gemini_turn_bindings: [("gemini_env:g1".into(), Default::default())].into(),
                pools: vec![PoolConfig {
                    id: PoolId::from("pool_1"),
                    slug: CompactString::const_new("pool-1"),
                    name: CompactString::const_new("Pool 1"),
                    provider_scope: ProviderScope::Mixed,
                    members: ["claude_vm:c1", "codex_vm:x1", "gemini_env:g1"]
                        .into_iter()
                        .enumerate()
                        .map(|(i, k)| {
                            let (nt, id) =
                                super::CredentialHealthTracker::infer_node_type_and_id(k).unwrap();
                            PoolMemberConfig {
                                node_key: NodeKey::from(k),
                                node_type: nt,
                                node_id: id,
                                enabled: true,
                                member_role: Default::default(),
                                weight_tier_override: None,
                                sub_weight_override: None,
                                prompt_mask_override: None,
                                member_order: i as i32,
                            }
                        })
                        .collect(),
                    ..Default::default()
                }],
                nodes: vec![
                    test_node("c1", NodeType::ClaudeVm, Provider::Anthropic),
                    test_node("x1", NodeType::CodexVm, Provider::Openai),
                    test_node("g1", NodeType::GeminiEnv, Provider::Google),
                ],
                credential_health: CredentialHealthPolicy {
                    claude: CredentialHealthMode::Enforce,
                    codex: CredentialHealthMode::Enforce,
                    gemini: CredentialHealthMode::Enforce,
                },
                ..Default::default()
            },
            initial_telemetry: ["claude_vm:c1", "codex_vm:x1", "gemini_env:g1"]
                .into_iter()
                .map(|k| NodeTelemetryUpdate {
                    node_key: NodeKey::from(k),
                    schedulable: Some(true),
                    proxy_ready: Some(true),
                    crag_license_ok: Some(true),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        });

        let r402 = engine.observe_health(HealthObserveRequest {
            node_key: NodeKey::from("codex_vm:x1"),
            source: CompactString::const_new("inference"),
            http_status: Some(402),
            error_code: Some(CompactString::const_new("deactivated_workspace")),
            message: Some("workspace deactivated".to_owned()),
            ..Default::default()
        });
        assert_eq!(r402.accepted, 1);
        assert_eq!(
            r402.verdict.as_ref().unwrap()["credential"]["kind"],
            "banned"
        );
        engine.unrest(UnrestRequest {
            node_key: NodeKey::from("codex_vm:x1"),
            clear_ban: false,
            ..Default::default()
        });
        assert_eq!(
            engine
                .live_snapshot()
                .nodes
                .iter()
                .find(|n| n.node_key == "codex_vm:x1")
                .unwrap()
                .health_verdict
                .as_ref()
                .unwrap()["credential"]["kind"],
            "banned"
        );
        engine.unrest(UnrestRequest {
            node_key: NodeKey::from("codex_vm:x1"),
            clear_ban: true,
            ..Default::default()
        });
        assert_eq!(
            engine
                .live_snapshot()
                .nodes
                .iter()
                .find(|n| n.node_key == "codex_vm:x1")
                .unwrap()
                .health_verdict
                .as_ref()
                .unwrap()["credential"]["kind"],
            "valid"
        );

        for strike in 1..=3u64 {
            let mut req = acq_req(&format!("codex-strike-{strike}"));
            req.model = CompactString::const_new("gpt-5.3-codex");
            req.model_family = scheduler_proto::ModelFamily::Openai;
            req.protocol = CompactString::const_new("openai.responses");
            req.pin_node_key = Some(NodeKey::from("codex_vm:x1"));
            req.is_admin_diagnostic = true;
            let acq = engine.acquire(req).await.unwrap();
            clock.advance_ms(1_000);
            engine.release(ReleaseRequest {
                lease_id: acq.lease_id,
                outcome: ReleaseOutcome::Error,
                http_status: Some(403),
                error_class: Some(ErrorClass::AuthError),
                error_signature: Some("upstream_403".to_owned()),
                error_message: Some("Forbidden".to_owned()),
                ..Default::default()
            });
            let node = engine
                .live_snapshot()
                .nodes
                .into_iter()
                .find(|n| n.node_key == "codex_vm:x1")
                .unwrap();
            if strike < 3 {
                assert!(!node.permanent_unschedulable);
                assert_eq!(node.node_cooldown_reason.as_deref(), Some("ban_suspected"));
                assert_eq!(
                    node.health_verdict.as_ref().unwrap()["findings"][0]["strikes"]["count"],
                    strike
                );
                clock.advance_ms(601_000);
            } else {
                assert!(node.permanent_unschedulable);
                assert_eq!(
                    node.health_verdict.as_ref().unwrap()["credential"]["kind"],
                    "banned"
                );
            }
        }

        let req = HealthObserveRequest {
            node_key: "gemini_env:g1".into(),
            source: "inference".into(),
            http_status: Some(403),
            upstream_reason: Some("VALIDATION_REQUIRED".into()),
            ..Default::default()
        };
        assert_eq!(engine.observe_health(req).accepted, 0);

        let cl_acq = engine.acquire(acq_req("cl-fable")).await.unwrap();
        engine.release(ReleaseRequest {
            lease_id: cl_acq.lease_id,
            outcome: ReleaseOutcome::Error,
            http_status: Some(429),
            error_class: Some(ErrorClass::QuotaExhausted),
            error_signature: Some("fable_rate_limited".to_owned()),
            cooldown_scope: Some(CompactString::const_new("group:fable")),
            quota_headers: Some(scheduler_proto::QuotaHeaders {
                rejected_fable_7d: true,
                reset_fable_7d_at_ms: Some(engine.now_ms() + 120_000),
                ..Default::default()
            }),
            ..Default::default()
        });
        let cnode = engine
            .live_snapshot()
            .nodes
            .into_iter()
            .find(|n| n.node_key == "claude_vm:c1")
            .unwrap();
        assert_eq!(
            cnode.health_verdict.as_ref().unwrap()["capacity"][0]["scope"]["id"],
            "claude-fable-5"
        );
    }

    #[tokio::test]
    async fn gemini_proxy_fault_preserves_last_test_and_recovers_on_200() {
        let clock = Arc::new(ManualClock::new(10_000));
        let node = test_node("host", NodeType::GeminiEnv, Provider::Google);
        let engine = setup_engine(
            clock.clone(),
            CredentialHealthPolicy::default(),
            vec![node.clone()],
        );
        for previously_valid in [false, true] {
            let now = engine.now_ms();
            let fault = HealthObserveRequest {
                node_key: node.node_key.clone(),
                source: "refresh".into(),
                error_code: Some("gemini_proxy_unavailable".into()),
                ..Default::default()
            };
            assert_eq!(engine.observe_health(fault.clone()).accepted, 1);
            clock.advance_ms(10_000);
            assert_eq!(engine.observe_health(fault).accepted, 0);
            let snapshot = engine.live_snapshot();
            let live = &snapshot.nodes[0];
            let health = &live.health_verdict.as_ref().unwrap()["gemini"];
            assert!(!live.schedulable);
            assert_eq!(health["runtime_fault"], "gemini_proxy_unavailable");
            assert_eq!(health["next_probe_at_ms"], now + 600_000);
            assert_eq!(health["last_test"]["http_status"] == 200, previously_valid);
            assert!(
                engine
                    .drain_persistence(DrainRequest::default())
                    .unwrap()
                    .credential_health_upserts
                    .is_empty()
            );
            clock.advance_ms(590_000);
            assert!(!engine.live_snapshot().nodes[0].schedulable);
            engine.observe_health(HealthObserveRequest {
                node_key: node.node_key.clone(),
                source: "model_test".into(),
                raw_json: Some(serde_json::json!({"model":"gemini-flash"})),
                http_status: Some(200),
                ..Default::default()
            });
            let snapshot = engine.live_snapshot();
            let live = &snapshot.nodes[0];
            let health = &live.health_verdict.as_ref().unwrap()["gemini"];
            assert!(live.schedulable && health["runtime_fault"].is_null());
            assert_eq!(health["status"], "available");
            let saved = engine.drain_persistence(DrainRequest::default()).unwrap();
            assert_eq!(saved.credential_health_upserts.len(), 1);
            engine
                .drain_persistence(DrainRequest {
                    ack_batch_id: saved.batch_id,
                    ack_only: true,
                    ..Default::default()
                })
                .unwrap();
            clock.advance_ms(1);
        }
    }

    #[tokio::test]
    async fn gemini_requires_model_test_after_capacity_deadline() {
        let clock = Arc::new(ManualClock::new(10_000));
        let node = test_node("host", NodeType::GeminiEnv, Provider::Google);
        let engine = setup_engine(
            clock.clone(),
            CredentialHealthPolicy::default(),
            vec![node.clone()],
        );
        let telemetry = || {
            engine.update_telemetry(TelemetryBatchRequest {
                source: TelemetrySource::Full,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: node.node_key.clone(),
                    schedulable: Some(true),
                    unschedulable_reason: Some(None),
                    ..Default::default()
                }],
            });
        };
        let mut probe = HealthObserveRequest {
            node_key: node.node_key.clone(),
            source: CompactString::const_new("model_test"),
            http_status: Some(503),
            error_code: Some(CompactString::const_new("MODEL_CAPACITY_EXHAUSTED")),
            ..Default::default()
        };
        assert_eq!(engine.observe_health(probe.clone()).accepted, 2);
        telemetry();
        assert!(!engine.live_snapshot().nodes[0].schedulable);
        clock.advance_ms(30_001);
        assert!(!engine.live_snapshot().nodes[0].schedulable);
        probe.http_status = Some(200);
        probe.error_code = None;
        probe.eligibility = Some(CompactString::const_new("eligible"));
        probe.observed_at_ms = Some(40_001);
        probe.raw_json = Some(serde_json::json!({"model":"gemini-flash"}));
        probe.source = "kernel_health".into();
        assert_eq!(engine.observe_health(probe.clone()).accepted, 0);
        assert!(!engine.live_snapshot().nodes[0].schedulable);
        probe.source = "model_test".into();
        assert_eq!(engine.observe_health(probe).accepted, 3);
        telemetry();
        assert!(engine.live_snapshot().nodes[0].schedulable);
        let persisted = engine
            .drain_persistence(DrainRequest::default())
            .unwrap()
            .credential_health_upserts;
        clock.advance_ms(75_000);
        let restarted = setup_engine(clock, CredentialHealthPolicy::default(), vec![node]);
        assert!(restarted.hydrate_credential_health_states(&persisted) > 0);
        let snapshot = restarted.live_snapshot();
        let live = &snapshot.nodes[0];
        let health = &live.health_verdict.as_ref().unwrap()["gemini"];
        assert_eq!(health["status"], "available");
        assert_eq!(health["last_test"]["model"], "gemini-flash");
        assert_eq!(health["last_test"]["observed_at_ms"], 40_001);
        assert_eq!(health["last_test"]["http_status"], 200);
        assert!(live.schedulable);
    }

    #[tokio::test]
    async fn observe_health_and_hydration_lock_verification_required_against_control_plane_overwrite()
     {
        let clock = Arc::new(ManualClock::new(10_000));
        let g1 = test_node("g_verify", NodeType::GeminiEnv, Provider::Google);
        let gpool = PoolConfig {
            id: PoolId::from("__virtual_gemini__"),
            slug: CompactString::const_new("virtual-gemini"),
            name: CompactString::const_new("Google"),
            main_pool: Some(MainPoolKind::Google),
            provider_scope: ProviderScope::Google,
            members: vec![PoolMemberConfig {
                node_key: g1.node_key.clone(),
                node_type: NodeType::GeminiEnv,
                node_id: g1.node_id.clone(),
                enabled: true,
                member_role: Default::default(),
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: 1,
            }],
            ..Default::default()
        };
        let policy = CredentialHealthPolicy {
            gemini: CredentialHealthMode::Enforce,
            ..Default::default()
        };
        let init_tel = vec![NodeTelemetryUpdate {
            node_key: g1.node_key.clone(),
            schedulable: Some(true),
            proxy_ready: Some(true),
            crag_license_ok: Some(true),
            ..Default::default()
        }];
        let engine = SchedulerEngine::with_clock(EngineOptions::default(), clock.clone());
        engine.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep1"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: vec![g1.clone()],
                gemini_turn_bindings: [(g1.node_key.clone(), Default::default())].into(),
                pools: vec![gpool.clone()],
                credential_health: policy,
                ..Default::default()
            },
            initial_telemetry: init_tel.clone(),
            ..Default::default()
        });
        engine.set_dataplane_owned_node_types(&[NodeType::GeminiEnv]);

        let resp = engine.observe_health(HealthObserveRequest {
            node_key: NodeKey::from("gemini_env:g_verify"),
            source: CompactString::const_new("model_test"),
            http_status: Some(403),
            error_code: Some(CompactString::const_new(
                "gemini_account_verification_required",
            )),
            eligibility: Some(CompactString::const_new("verification_required")),
            upstream_reason: Some(CompactString::const_new("VALIDATION_REQUIRED")),
            ..Default::default()
        });
        assert_eq!(resp.accepted, 2);

        engine.update_telemetry_from(
            TelemetrySource::ControlPlane,
            TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: vec![NodeTelemetryUpdate {
                    node_key: NodeKey::from("gemini_env:g_verify"),
                    schedulable: Some(true),
                    unschedulable_reason: Some(None),
                    ..Default::default()
                }],
            },
        );

        let snap = engine.live_snapshot();
        let node = snap
            .nodes
            .iter()
            .find(|n| n.node_key == "gemini_env:g_verify")
            .unwrap();
        assert!(!node.schedulable);
        assert_eq!(
            node.unschedulable_reason.as_deref(),
            Some("VALIDATION_REQUIRED")
        );

        let mut acq = acq_req("verify-lock");
        acq.origin_pool_id = PoolId::from("__virtual_gemini__");
        acq.api_key_scope.allowed_pool_ids = vec![PoolId::from("__virtual_gemini__")];
        acq.model = CompactString::const_new("gemini-2.5-pro");
        acq.model_family = scheduler_proto::ModelFamily::Gemini;
        acq.protocol = CompactString::const_new("gemini");
        assert!(engine.acquire(acq.clone()).await.is_err());

        let persisted = engine
            .drain_persistence(DrainRequest::default())
            .unwrap()
            .credential_health_upserts;
        assert!(!persisted.is_empty());
        let engine2 = SchedulerEngine::with_clock(EngineOptions::default(), clock);
        let raw_snap = engine.config_snapshot().raw.clone();
        engine2.bootstrap(BootstrapRequest {
            controller_epoch: CompactString::const_new("ep1"),
            role: Role::Leader,
            config_version: Some(1),
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                nodes: raw_snap.nodes.clone(),
                pools: raw_snap.pools.clone(),
                gemini_turn_bindings: raw_snap.gemini_turn_bindings.clone(),
                credential_health: policy,
                ..Default::default()
            },
            initial_telemetry: init_tel,
            ..Default::default()
        });
        assert!(engine2.hydrate_credential_health_states(&persisted) > 0);
        let node2 = engine2
            .live_snapshot()
            .nodes
            .into_iter()
            .find(|n| n.node_key == "gemini_env:g_verify")
            .unwrap();
        assert!(!node2.schedulable);
        assert_eq!(
            node2.unschedulable_reason.as_deref(),
            Some("VALIDATION_REQUIRED")
        );
        assert!(engine2.acquire(acq).await.is_err());
    }
}
