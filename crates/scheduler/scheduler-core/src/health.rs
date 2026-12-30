//! Error attribution, dual-granularity (node + node/model) cooldowns, 429 Sink,
//! poison-request multi-node rollback (`poison_tracker`, 120s TTL), and manual `/admin/unrest`.

use crate::admission::{
    applicable_cooldown_scopes, format_quota_group_scope, is_quota_near_limit_for_cooldown,
};
use crate::delta::DirtyDeltaRing;
use crate::events::EventRingBuffer;
use crate::lease::ActiveLease;
use crate::node_state::{
    ModelCooldownEntry, NodeRuntimeState, TRANSIENT_BAN_MS, TransientBanHold,
    is_dataplane_hard_unschedulable_reason,
};
use crate::snapshot::IndexedSnapshot;
use compact_str::CompactString;
pub use credential_health::adapters::codex::CODEX_KERNEL_REAUTH_SIGNATURE;
use dashmap::DashMap;
use scheduler_proto::{
    ErrorClass, FailureReport, LeaseId, NodeKey, NodePenaltyDto, NodeType, PenaltyDeleteKeyDto,
    Provider, QuotaHeaders, RequestId, SchedulerEventKind, TransientBanCause, UnrestResponse,
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub const POISON_WINDOW_TTL_MS: u64 = 120_000;
pub const PROVIDER_HEALTHY_RECENT_MS: u64 = 300_000;
pub const LONG_COOLDOWN_PERSIST_THRESHOLD_MS: u64 = 60_000;
pub const PRE_COMMIT_TIMEOUT_NODE_ESCALATION_THRESHOLD: u32 = 3;
/// Consecutive `ErrorClass::AuthError` hits (without an intervening confirmed 200) after which
/// the node is immediately locked out of the DataPlane pool (`schedulable = false`) instead of
/// cycling 30s~600s temporary cooldowns indefinitely.
pub const CONSECUTIVE_AUTH_ERROR_LOCK_THRESHOLD: u32 = 3;
pub const PRE_COMMIT_TIMEOUT_MODEL_COOLDOWN_MS: u64 = 10_000;
pub const TRANSIENT_SINK_RECOVERY_WINDOW_MS: u64 = 300_000;
/// Lightweight expiring sink backoff (10s) for `KernelBusy` (`runtime_queue_full` / `slot_busy`)
/// so congested VMs stop absorbing fresh traffic without triggering bans or unbinding stickies.
pub const KERNEL_BUSY_LIGHT_BACKOFF_MS: u64 = 10_000;
const ANTI_AVALANCHE_LONG_RETRY_AFTER_SEC: u64 = 30;
/// Consecutive anti-avalanche soft sinks (429/529 downgraded to sink-only because the node was
/// the last dispatchable one in its pool) after which the next one takes a bounded break.
const ANTI_AVALANCHE_SOFT_SINK_BREAK_THRESHOLD: u32 = 3;
/// Upper bound for the bounded anti-avalanche break. Kept below the default pool
/// `recovery_wait_ms` (30s) so Pass 2 waits the break out instead of returning `pool_exhausted`.
pub(crate) const ANTI_AVALANCHE_BREAK_MS: u64 = 15_000;

const MODEL_COOLDOWN_LADDER_MS: &[u64] = &[15_000, 30_000, 60_000, 120_000, 300_000];
const RATE_LIMIT_429_LADDER_MS: &[u64] = &[8_000, 15_000, 30_000, 60_000];
const NODE_COOLDOWN_LADDER_MS: &[u64] = &[30_000, 60_000, 120_000, 300_000, 600_000];
pub const C_CLASS_BACKOFF_LADDER_MS: &[u64] = &[15_000, 30_000, 120_000, 600_000];

/// Returns `true` when `lease.node_key` has no other currently dispatchable same-type peer in
/// `lease.resolved_pool_id`. Locks peer states one at a time and MUST be called without holding
/// `lease.node_key`'s `NodeMutable` lock.
pub(crate) fn is_last_dispatchable_node_in_pool(
    lease: &ActiveLease,
    snap: Option<&IndexedSnapshot>,
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    now_ms: u64,
) -> bool {
    let Some(s) = snap else {
        return false;
    };
    let Some(pool) = s.get_pool(&lease.resolved_pool_id) else {
        return false;
    };
    let group_keys = crate::admission::applicable_gemini_group_keys(
        lease.model_group.as_deref(),
        lease.quota_group.as_deref(),
    );
    for member in &pool.members {
        if !member.enabled || member.node_key == lease.node_key {
            continue;
        }
        let Some(peer_cfg) = s.get_node(&member.node_key) else {
            continue;
        };
        if !peer_cfg.enabled || peer_cfg.node_type != lease.node_type {
            continue;
        }
        let peer_dispatchable = match nodes.get(&member.node_key) {
            Some(rt) => {
                let st = rt.inner.lock();
                !st.permanent_unschedulable
                    && st.effective_schedulable()
                    && st.active_hours_ok
                    && st.proxy_ready
                    && st.effective_crag_license_ok()
                    && !(peer_cfg.node_type == NodeType::CodexVm && st.openai_degraded_restricted)
                    && !st.transient_ban_blocks_dispatch(now_ms)
                    && st.node_cooldown_until_ms <= now_ms
                    && !st
                        .temp_unschedulable_until_ms
                        .is_some_and(|until| until > now_ms)
                    && crate::admission::active_model_cooldown(
                        &st,
                        &lease.model,
                        lease.model_group.as_deref(),
                        lease.quota_group.as_deref(),
                        now_ms,
                    )
                    .is_none()
                    && !group_keys.iter().any(|&g| {
                        st.model_group_cooldowns
                            .get(g)
                            .is_some_and(|mc| mc.until_ms > now_ms)
                            || st.model_group_quotas.get(g).is_some_and(|q| {
                                q.exhausted
                                    || q.remaining_fraction.is_some_and(|r| r <= 0.0)
                                    || q.paused_until_ms.is_some_and(|until| until > now_ms)
                            })
                    })
            }
            None => true,
        };
        if peer_dispatchable {
            return false;
        }
    }
    true
}

/// Duration of the bounded anti-avalanche break: what the normal cooldown path would choose
/// (Retry-After / header reset when present, else the first ladder step), capped at
/// `ANTI_AVALANCHE_BREAK_MS`. A zero Retry-After counts as absent.
fn anti_avalanche_break_ms(normal_dur_ms: Option<u64>, first_ladder_step_ms: u64) -> u64 {
    normal_dur_ms
        .filter(|&ms| ms > 0)
        .unwrap_or(first_ladder_step_ms)
        .min(ANTI_AVALANCHE_BREAK_MS)
}

fn resolve_cooldown_scope(
    lease: &ActiveLease,
    failure: &FailureReport,
    default_model_scoped: bool,
) -> CompactString {
    if let Some(explicit) = failure
        .cooldown_scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if explicit.eq_ignore_ascii_case("fable") || explicit.eq_ignore_ascii_case("group:fable") {
            return CompactString::const_new("group:fable");
        }
        return CompactString::from(explicit);
    }
    if failure
        .error_signature
        .as_deref()
        .is_some_and(|sig| sig.trim().eq_ignore_ascii_case("fable_rate_limited"))
    {
        return CompactString::const_new("group:fable");
    }
    if lease.node_type == NodeType::GeminiEnv {
        if let Some(group_scope) = lease
            .quota_group
            .as_deref()
            .and_then(format_quota_group_scope)
        {
            return group_scope;
        }
    }
    if default_model_scoped {
        lease.model.clone()
    } else {
        CompactString::const_new("*")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FailureVerdict {
    Recorded,
    PoisonAbort(String),
}

#[derive(Clone, Debug)]
pub struct PoisonNodeSnapshot {
    pub codex_grant: scheduler_proto::CodexGrant,
    pub node_key: NodeKey,
    pub exit_id: Option<String>,
    pub model: CompactString,
    pub prev_node_cooldown_until_ms: u64,
    pub prev_node_cooldown_reason: Option<CompactString>,
    pub prev_node_cooldown_step: u32,
    pub prev_consecutive_failures: u32,
    pub prev_consecutive_auth_failures: u32,
    pub prev_sink_seq: u64,
    pub prev_sink_is_rate_limit: bool,
    pub prev_sink_expires_at_ms: u64,
    pub prev_transient_ban_until_ms: u64,
    pub prev_transient_ban_cause: Option<TransientBanCause>,
    pub prev_transient_ban_hold: Option<TransientBanHold>,
    pub prev_model_cooldown: Option<ModelCooldownEntry>,
    pub persisted_node_penalty: bool,
    pub persisted_model_penalty: bool,
}

#[derive(Clone, Debug)]
pub struct PoisonWindow {
    pub signature: String,
    pub hits: Vec<PoisonNodeSnapshot>,
    pub expires_at_ms: u64,
}

fn normalize_exit_id(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Require >=2 distinct `node_key` hits with independent exits when `exit_id` is supplied.
/// When `exit_id` is `None` on both hits, preserve the original `>=2` distinct nodes rule.
fn has_independent_poison_hits(hits: &[PoisonNodeSnapshot]) -> bool {
    for (i, a) in hits.iter().enumerate() {
        for b in &hits[i + 1..] {
            if a.node_key == b.node_key {
                continue;
            }
            let independent = match (a.exit_id.as_deref(), b.exit_id.as_deref()) {
                (Some(ea), Some(eb)) => ea != eb,
                (None, None) => true,
                (Some(_), None) | (None, Some(_)) => false,
            };
            if independent {
                return true;
            }
        }
    }
    false
}

/// Returns `true` when an HTTP 403 `ErrorClass::AuthError` carries account/credential-level
/// evidence (or no specific payload signature at all), so multiple broken/banned/unauthorized
/// credentials fail over cleanly without triggering `PoisonAbort` cooldown rollback (#3526).
///
/// Generic non-account 403 rejections (e.g., request-payload rejections classified as `AuthError`
/// by HTTP 403 callers) remain eligible for multi-node `PoisonAbort` detection across `>= 2`
/// independent healthy nodes.
fn is_account_level_403_auth_error(failure: &FailureReport) -> bool {
    if failure.wording_only_ban
        || failure
            .upstream_reason
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || failure
            .action_url
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    {
        return true;
    }

    let sig = failure
        .error_signature
        .as_deref()
        .map(str::trim)
        .unwrap_or("");
    let msg = failure
        .error_message
        .as_deref()
        .map(str::trim)
        .unwrap_or("");
    if sig.is_empty() && msg.is_empty() {
        return true;
    }

    let sig_lower = sig.to_ascii_lowercase();
    if matches!(
        sig_lower.as_str(),
        "upstream_403"
            | "upstream_403_empty"
            | "permission_denied"
            | "permission_error"
            | "auth_error"
            | "authentication_error"
            | "unauthorized"
            | "unauthenticated"
    ) {
        return true;
    }

    let hay = format!("{sig_lower} {}", msg.to_ascii_lowercase());
    const ACCOUNT_AUTH_TOKENS: &[&str] = &[
        "auth_error",
        "authentication",
        "unauthorized",
        "unauthenticated",
        "not authorized",
        "invalid_api_key",
        "invalid api key",
        "oauth",
        "token_revoked",
        "token_invalidated",
        "invalid_grant",
        "refresh_failed",
        "credential",
        "reauth",
        "account",
        "organization",
        "workspace",
        "verification_required",
        "validation_required",
        "verify your account",
        "location_unsupported",
        "unsupported_region",
        "terms of service",
        "tos_violation",
        "suspended",
        "banned",
        "ban_suspected",
        "permanent_ban",
        "ineligible",
        "billing",
        "subscription",
        "principal_identity_drift",
        "service has been disabled",
    ];
    ACCOUNT_AUTH_TOKENS.iter().any(|tok| hay.contains(tok))
}

/// Return `resets_at_ms` when it represents a rate-limit / rejected-window reset rather than an
/// allowed 5h/7d/7d_oi rolling window reset timestamp that leaked into `resets_at_ms`.
fn effective_rate_limit_reset_ms(q: &QuotaHeaders) -> Option<u64> {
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
}

/// Apply upstream quota response headers to a node's runtime state.
pub fn apply_quota_headers(node_rt: &NodeRuntimeState, headers: &QuotaHeaders) {
    let mut st = node_rt.inner.lock();
    if let Some(p5) = headers.quota_util_5h_pct {
        st.quota_util_5h_pct = p5.clamp(0.0, 100.0);
        st.quota_5h_fallback_expires_at_ms = None;
        st.dataplane_reported_quota_5h = true;
    }
    if let Some(p7) = headers.quota_util_7d_pct {
        st.quota_util_7d_pct = p7.clamp(0.0, 100.0);
        st.quota_7d_fallback_expires_at_ms = None;
        st.dataplane_reported_quota_7d = true;
    }
    if let Some(r5) = headers.reset_5h_at_ms.filter(|&ts| ts > 0) {
        st.quota_reset_5h_at_ms = Some(r5);
        st.quota_5h_fallback_expires_at_ms = None;
        st.dataplane_reported_quota_5h = true;
    }
    if let Some(r7) = headers.reset_7d_at_ms.filter(|&ts| ts > 0) {
        st.quota_reset_7d_at_ms = Some(r7);
        st.quota_7d_fallback_expires_at_ms = None;
        st.dataplane_reported_quota_7d = true;
    }
    if let Some(pf) = headers.quota_util_fable_7d_pct {
        st.quota_fable_util_7d_pct = pf.clamp(0.0, 100.0);
        st.quota_fable_7d_fallback_expires_at_ms = None;
        st.dataplane_reported_quota_fable = true;
    }
    if let Some(rf) = headers.reset_fable_7d_at_ms.filter(|&ts| ts > 0) {
        st.quota_reset_fable_7d_at_ms = Some(rf);
        st.quota_fable_7d_fallback_expires_at_ms = None;
        st.dataplane_reported_quota_fable = true;
    }
    st.sync_fast(&node_rt.fast);
}

/// Inspect the soonest future cooldown / temporary park / quota reset timestamp on `node_rt`
/// for registering event-driven `CooldownWakeupHeap` triggers.
pub fn earliest_wakeup_for_node(node_rt: &NodeRuntimeState, now_ms: u64) -> Option<u64> {
    let st = node_rt.inner.lock();
    let mut best: Option<u64> = None;
    let mut consider = |ts: u64| {
        if ts > now_ms {
            best = Some(match best {
                Some(prev) => prev.min(ts),
                None => ts,
            });
        }
    };
    consider(st.node_cooldown_until_ms);
    consider(st.kernel_full_until_ms());
    // Expiry of the fixed transient ban window: wake RecoveryWait tickets and resolve it.
    consider(st.transient_ban_until_ms);
    if let Some(tu) = st.temp_unschedulable_until_ms {
        consider(tu);
    }
    for mc in st.model_cooldowns.values() {
        consider(mc.until_ms);
    }
    for mc in st.model_group_cooldowns.values() {
        consider(mc.until_ms);
    }
    if let Some(r5) = st.effective_quota_5h_reset_at_ms() {
        consider(r5);
    }
    if let Some(r7) = st.effective_quota_7d_reset_at_ms() {
        consider(r7);
    }
    if let Some(rf) = st.effective_quota_fable_7d_reset_at_ms() {
        consider(rf);
    }
    for q in st.model_group_quotas.values() {
        if let Some(p) = q.paused_until_ms {
            consider(p);
        }
        if let Some(r) = q.reset_at_ms {
            consider(r);
        }
    }
    best
}

/// Compute normalized SHA-256 error signature stripping UUIDs, request IDs, timestamps,
/// long numeric IDs, and emails from the first 256 bytes of error text.
pub fn normalize_error_signature(
    http_status: u16,
    explicit_sig: Option<&str>,
    error_message: Option<&str>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(http_status.to_string().as_bytes());
    hasher.update(b":");

    if let Some(sig) = explicit_sig.map(str::trim).filter(|s| !s.is_empty()) {
        hasher.update(sig.as_bytes());
    } else if let Some(msg) = error_message {
        let normalized = strip_volatile_tokens(msg);
        let limit = floor_char_boundary(&normalized, 256);
        hasher.update(&normalized.as_bytes()[..limit]);
    }
    hex::encode(hasher.finalize())
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if s.len() <= max_bytes {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn strip_volatile_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(300));
    let mut first = true;
    for raw_tok in input.split_whitespace() {
        let tok = raw_tok.trim_matches(|c: char| {
            matches!(
                c,
                ',' | ';' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}'
            )
        });
        if tok.is_empty() {
            continue;
        }
        if !first {
            out.push(' ');
        }
        first = false;

        if is_uuid_like(tok) {
            out.push_str("<uuid>");
        } else if is_email_like(tok) {
            out.push_str("<email>");
        } else if is_request_id_like(tok) {
            out.push_str("<reqid>");
        } else if is_iso_timestamp_like(tok) {
            out.push_str("<ts>");
        } else if tok.len() >= 6 && tok.bytes().all(|b| b.is_ascii_digit()) {
            out.push_str("<num>");
        } else {
            out.push_str(&tok.to_ascii_lowercase());
        }
        if out.len() >= 280 {
            break;
        }
    }
    out
}

fn is_uuid_like(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, &c)| matches!(i, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit())
}

fn is_email_like(s: &str) -> bool {
    if let Some((user, dom)) = s.split_once('@') {
        !user.is_empty() && dom.contains('.') && !dom.starts_with('.') && !dom.ends_with('.')
    } else {
        false
    }
}

fn is_request_id_like(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    (lower.starts_with("req_") || lower.starts_with("msg_") || lower.starts_with("resp_"))
        && lower.len() >= 8
}

fn is_iso_timestamp_like(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 19
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[7] == b'-'
        && (b[10] == b'T' || b[10] == b't')
}

/// Apply failure attribution for a lease, updating cooldown/sink and running poison detection.
#[allow(clippy::too_many_arguments)]
pub fn apply_failure(
    lease: &ActiveLease,
    failure: &FailureReport,
    snap: Option<&IndexedSnapshot>,
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    poison_tracker: &DashMap<RequestId, PoisonWindow>,
    provider_last_healthy: &DashMap<Provider, AtomicU64>,
    sink_counter: &AtomicU64,
    delta_ring: &DirtyDeltaRing,
    events: &EventRingBuffer,
    now_ms: u64,
) -> FailureVerdict {
    // 1. Classify non-node faults that MUST NOT penalize or cool down the node.
    //    Infer first so callers that omit `error_class` (e.g. plain 400/404/413/422) are exempt too.
    let effective_class = infer_error_class(failure);
    // Keep this a request fault for quality, credential health and sticky bindings.
    // A successful text request on the same model cannot prove audio recovered.
    if lease.node_type == NodeType::CodexVm
        && lease.input_audio
        && !lease.committed
        && failure.http_status == 400
        && failure.error_signature.as_deref() == Some(CODEX_AUDIO_UNSUPPORTED_SIGNATURE)
        && let Some(node) = nodes.get(&lease.node_key)
    {
        let mut state = node.inner.lock();
        let marks = &mut state.codex_audio_unsupported_until;
        marks.retain(|_, until| *until > now_ms);
        let until = marks.entry(lease.model.clone()).or_default();
        *until = (*until).max(now_ms.saturating_add(CODEX_AUDIO_UNSUPPORTED_TTL_MS));
        return FailureVerdict::Recorded;
    }
    if effective_class == ErrorClass::KernelBusy
        && !gemini_environment_conflict(lease.node_type, failure)
    {
        if let Some(node_rt) = nodes.get(&lease.node_key) {
            let mut st = node_rt.inner.lock();
            if lease.node_type == NodeType::CodexVm
                && st
                    .codex_grant
                    .as_ref()
                    .is_some_and(|g| g != &lease.codex_grant)
            {
                return FailureVerdict::Recorded;
            }
            let seq = sink_counter.fetch_add(1, Ordering::Relaxed) + 1;
            st.sink_seq = seq;
            if !st.sink_is_rate_limit {
                st.sink_expires_at_ms = st
                    .sink_expires_at_ms
                    .max(now_ms.saturating_add(KERNEL_BUSY_LIGHT_BACKOFF_MS));
            }
            st.sync_fast(&node_rt.fast);
            drop(st);
            events.emit(
                SchedulerEventKind::NodeSunk,
                Some(lease.resolved_pool_id.clone()),
                Some(lease.node_key.clone()),
                Some(lease.request_id.clone()),
                Some("kernel_busy_backoff".to_owned()),
            );
        }
        return FailureVerdict::Recorded;
    }
    if is_request_scoped_failure(lease.node_type, failure) {
        return FailureVerdict::Recorded;
    }

    // 1b. Post-commit stream timeouts (HTTP 200 already streaming) must NEVER cool down
    //     the node/model, increment `node_cooldown_step`, or penalize `consecutive_failures`.
    if lease.committed && effective_class == ErrorClass::Timeout {
        return FailureVerdict::Recorded;
    }

    let Some(node_rt) = nodes.get(&lease.node_key) else {
        return FailureVerdict::Recorded;
    };

    // 1b2. C-class transient soft backoff (`first_byte_timeout` starting at 2nd consecutive hit;
    //      `gemini_admission_unavailable`, `gemini_submission_uncertain`,
    //      `gemini_environment_warming` from 1st hit) using `[15s, 30s, 120s, 600s]`.
    //      Resets on success, never bans the account, never unbinds sticky sessions.
    if is_c_class_soft_backoff_failure(lease.node_type, failure) {
        let is_last_dispatchable =
            !lease.is_probe_one && is_last_dispatchable_node_in_pool(lease, snap, nodes, now_ms);
        apply_c_class_stepped_backoff(
            lease,
            failure,
            &node_rt,
            events,
            now_ms,
            is_last_dispatchable,
        );
        return FailureVerdict::Recorded;
    }

    // Kernel-local cooldown: park the slot until it lifts. No model or node cooldown, no Sink,
    // no `consecutive_failures`.
    if is_kernel_local_cooldown(lease.node_type, failure)
        && let Some(secs) = failure.retry_after_sec
    {
        let secs = secs.min(KERNEL_LOCAL_COOLDOWN_MAX_SEC);
        let until = now_ms.saturating_add(secs * 1000);
        let node_cfg = snap.and_then(|s| s.get_node(&lease.node_key));
        let mut st = node_rt.inner.lock();
        // Never shorten a running park or relabel a hard one.
        let keep_running = crate::admission::temp_park_until_live(&st, node_cfg, now_ms)
            .is_some_and(|(running, reason)| {
                running >= until || crate::admission::is_hard_non_quota_park_reason(reason)
            });
        if !keep_running {
            st.temp_unschedulable_until_ms = Some(until);
            st.temp_unschedulable_reason =
                Some(CompactString::const_new(KERNEL_LOCAL_COOLDOWN_SIGNATURE));
            st.sync_fast(&node_rt.fast);
        }
        drop(st);
        events.emit(
            SchedulerEventKind::NodeCooldown,
            Some(lease.resolved_pool_id.clone()),
            Some(lease.node_key.clone()),
            Some(lease.request_id.clone()),
            Some(format!(
                "park_sec={secs} reason={KERNEL_LOCAL_COOLDOWN_SIGNATURE}"
            )),
        );
        return FailureVerdict::Recorded;
    }

    if gemini_environment_conflict(lease.node_type, failure) {
        // A stale host snapshot can advertise a removed or onboarding environment.
        // Give discovery time to catch up without treating it as a revoked account.
        let mut st = node_rt.inner.lock();
        if lease.node_type == NodeType::CodexVm
            && st
                .codex_grant
                .as_ref()
                .is_some_and(|g| g != &lease.codex_grant)
        {
            return FailureVerdict::Recorded;
        }
        let until = now_ms.saturating_add(3_000);
        if st.node_cooldown_until_ms < until {
            st.node_cooldown_until_ms = until;
            st.node_cooldown_reason = Some(CompactString::const_new("gemini_environment_conflict"));
            st.sync_fast(&node_rt.fast);
        }
        return FailureVerdict::Recorded;
    }

    // 1c. Single-model capacity / turn rate-limit (e.g. OpenAI/Codex `turn_rate_limit_exceeded`
    //     / `"Codex is at capacity"`): cool ONLY `lease.model` on this node with a bounded short
    //     backoff. Never trigger whole-node `node_cooldown:quota_exhausted`, never arm the
    //     node-wide 429 sink, never overwrite account-level quota headers, and never penalize
    //     `consecutive_failures` so healthy models on the same account (e.g. `gpt-6.3-astra`)
    //     remain schedulable without restriction.
    if lease.node_type != NodeType::GeminiEnv
        && is_single_model_capacity_rate_limit_failure(failure)
    {
        let scope = lease.model.clone();
        if scope.is_empty() || scope.as_str() == "*" {
            return FailureVerdict::Recorded;
        }
        let dur_ms = {
            let mut st = node_rt.inner.lock();
            if lease.node_type == NodeType::CodexVm
                && st
                    .codex_grant
                    .as_ref()
                    .is_some_and(|g| g != &lease.codex_grant)
            {
                return FailureVerdict::Recorded;
            }
            let entry = st
                .model_cooldowns
                .entry(scope.clone())
                .or_insert(ModelCooldownEntry {
                    until_ms: 0,
                    reason: CompactString::const_new(MODEL_CAPACITY_RATE_LIMIT_SIGNATURE),
                    ladder_step: 0,
                });
            let step = if lease.is_probe_one {
                entry.ladder_step
            } else {
                let s = entry.ladder_step;
                entry.ladder_step =
                    (entry.ladder_step + 1).min(MODEL_COOLDOWN_LADDER_MS.len() as u32 - 1);
                s
            };
            let dur_ms = failure
                .retry_after_sec
                .filter(|&s| s > 0)
                .map(|s| s.saturating_mul(1000).min(MODEL_CAPACITY_COOLDOWN_CAP_MS))
                .unwrap_or(
                    MODEL_COOLDOWN_LADDER_MS
                        [(step as usize).min(MODEL_COOLDOWN_LADDER_MS.len() - 1)],
                );
            let target_until = now_ms.saturating_add(dur_ms);
            let keep_quota_reason =
                entry.until_ms > now_ms && entry.reason.as_str() == "quota_exhausted";
            if entry.until_ms <= now_ms || target_until >= entry.until_ms {
                entry.until_ms = target_until;
                if !keep_quota_reason {
                    entry.reason = CompactString::const_new(MODEL_CAPACITY_RATE_LIMIT_SIGNATURE);
                }
            }
            st.sync_fast(&node_rt.fast);
            dur_ms
        };
        events.emit(
            SchedulerEventKind::NodeCooldown,
            Some(lease.resolved_pool_id.clone()),
            Some(lease.node_key.clone()),
            Some(lease.request_id.clone()),
            Some(format!(
                "model={scope} dur_ms={dur_ms} reason={MODEL_CAPACITY_RATE_LIMIT_SIGNATURE}"
            )),
        );
        return FailureVerdict::Recorded;
    }

    if lease.node_type != NodeType::CodexVm
        && let Some(qh) = &failure.quota_headers
        && !qh.skip_live_telemetry
    {
        apply_quota_headers(&node_rt, qh);
    }

    // 1d. Codex account that cannot serve the requested model (`400 ... is not supported when
    //     using Codex with a ChatGPT account`): the account is alive, this model is just missing
    //     from it. Cool this model on this node so the retry lands on another node; repeated hits
    //     back off along the model ladder, so a persistently missing model (revoked seat, free
    //     account) is not retried every 15s. No node cooldown, no Sink, no `consecutive_failures`.
    if lease.node_type == NodeType::CodexVm && is_account_model_unsupported_failure(failure) {
        let scope = lease.model.clone();
        let dur_ms = {
            let mut st = node_rt.inner.lock();
            if lease.node_type == NodeType::CodexVm
                && st
                    .codex_grant
                    .as_ref()
                    .is_some_and(|g| g != &lease.codex_grant)
            {
                return FailureVerdict::Recorded;
            }
            let entry = st
                .model_cooldowns
                .entry(scope.clone())
                .or_insert(ModelCooldownEntry {
                    until_ms: 0,
                    reason: CompactString::const_new(ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE),
                    ladder_step: 0,
                });
            let step = if lease.is_probe_one {
                entry.ladder_step
            } else {
                let s = entry.ladder_step;
                entry.ladder_step =
                    (entry.ladder_step + 1).min(MODEL_COOLDOWN_LADDER_MS.len() as u32 - 1);
                s
            };
            let dur_ms =
                MODEL_COOLDOWN_LADDER_MS[(step as usize).min(MODEL_COOLDOWN_LADDER_MS.len() - 1)];
            let target_until = now_ms.saturating_add(dur_ms);
            if entry.until_ms <= now_ms || target_until >= entry.until_ms {
                entry.until_ms = target_until;
                entry.reason = CompactString::const_new(ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE);
            }
            st.sync_fast(&node_rt.fast);
            dur_ms
        };
        events.emit(
            SchedulerEventKind::NodeCooldown,
            Some(lease.resolved_pool_id.clone()),
            Some(lease.node_key.clone()),
            Some(lease.request_id.clone()),
            Some(format!(
                "model={scope} dur_ms={dur_ms} reason={ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE}"
            )),
        );
        return FailureVerdict::Recorded;
    }

    // 2. Permanent account ban / unrecoverable fault
    if effective_class == ErrorClass::PermanentBan {
        let mut st = node_rt.inner.lock();
        if lease.node_type == NodeType::CodexVm
            && st
                .codex_grant
                .as_ref()
                .is_some_and(|g| g != &lease.codex_grant)
        {
            return FailureVerdict::Recorded;
        }
        st.permanent_unschedulable = true;
        st.permanent_reason = Some(CompactString::from(
            failure.error_message.as_deref().unwrap_or("permanent_ban"),
        ));
        st.sync_fast(&node_rt.fast);
        drop(st);
        delta_ring.record_penalty_upsert(NodePenaltyDto {
            codex_grant: lease.codex_grant.clone(),
            node_key: lease.node_key.clone(),
            node_type: lease.node_type,
            node_id: lease.node_id.clone(),
            model_scope: CompactString::const_new("*"),
            reason: CompactString::const_new("permanent_ban"),
            cooldown_until_ms: u64::MAX / 2,
            ladder_step: 0,
            permanent: true,
            updated_at_ms: now_ms,
        });
        events.emit(
            SchedulerEventKind::NodeCooldown,
            Some(lease.resolved_pool_id.clone()),
            Some(lease.node_key.clone()),
            Some(lease.request_id.clone()),
            Some("permanent_ban".to_owned()),
        );
        return FailureVerdict::Recorded;
    }

    // Snapshot pre-failure state for potential poison rollback.
    let snap_scope = resolve_cooldown_scope(
        lease,
        failure,
        matches!(
            effective_class,
            ErrorClass::RateLimit429 | ErrorClass::Overloaded529 | ErrorClass::Timeout
        ),
    );
    let model_snap_key = if snap_scope.as_str() == "*" {
        lease.model.clone()
    } else {
        snap_scope
    };
    let (pre_snap, was_healthy_node) = {
        let st = node_rt.inner.lock();
        let healthy_before = st.consecutive_failures == 0
            && st.node_cooldown_until_ms <= now_ms
            && st
                .model_cooldowns
                .get(&model_snap_key)
                .is_none_or(|m| m.until_ms <= now_ms);
        (
            PoisonNodeSnapshot {
                codex_grant: lease.codex_grant.clone(),
                node_key: lease.node_key.clone(),
                exit_id: normalize_exit_id(failure.exit_id.as_deref()),
                model: model_snap_key.clone(),
                prev_node_cooldown_until_ms: st.node_cooldown_until_ms,
                prev_node_cooldown_reason: st.node_cooldown_reason.clone(),
                prev_node_cooldown_step: st.node_cooldown_step,
                prev_consecutive_failures: st.consecutive_failures,
                prev_consecutive_auth_failures: st.consecutive_auth_failures,
                prev_sink_seq: st.sink_seq,
                prev_sink_is_rate_limit: st.sink_is_rate_limit,
                prev_sink_expires_at_ms: st.sink_expires_at_ms,
                prev_transient_ban_until_ms: st.transient_ban_until_ms,
                prev_transient_ban_cause: st.transient_ban_cause,
                prev_transient_ban_hold: st.transient_ban_hold.clone(),
                prev_model_cooldown: st.model_cooldowns.get(&model_snap_key).cloned(),
                persisted_node_penalty: false,
                persisted_model_penalty: false,
            },
            healthy_before,
        )
    };

    let mut pre_snap = pre_snap;

    // Pool-wide anti-avalanche guard (computed BEFORE taking `node_rt.inner.lock()` to avoid nested locks):
    // when non-deterministic transient congestion (RateLimit429 / Overloaded529 without explicit long
    // Retry-After / QuotaExhausted) would cool the last remaining dispatchable node in the pool, degrade
    // hard cooldown (restricted_band = 2) to soft sink (restricted_band = 1) so the pool never deadlocks.
    let is_last_dispatchable_in_pool = matches!(
        effective_class,
        ErrorClass::RateLimit429 | ErrorClass::Overloaded529
    ) && !lease.is_probe_one
        && is_last_dispatchable_node_in_pool(lease, snap, nodes, now_ms);

    // 3. Apply cooldown / Sink state transitions under single non-nested NodeMutable lock.
    let mut emit_sunk = false;
    let mut emit_ban: Option<TransientBanCause> = None;
    let mut emit_cooldown_detail: Option<String> = None;
    let mut penalty_to_persist: Option<NodePenaltyDto> = None;

    {
        let mut st = node_rt.inner.lock();
        if lease.node_type == NodeType::CodexVm
            && st
                .codex_grant
                .as_ref()
                .is_some_and(|g| g != &lease.codex_grant)
        {
            return FailureVerdict::Recorded;
        }
        let was_ban_probe = st.is_half_open_probe_lease(&lease.lease_id);
        match effective_class {
            ErrorClass::RateLimit429 => {
                let scope = resolve_cooldown_scope(lease, failure, true);
                let header_reset_ms = failure
                    .quota_headers
                    .as_ref()
                    .and_then(effective_rate_limit_reset_ms)
                    .filter(|&r| r > now_ms)
                    .map(|r| r.saturating_sub(now_ms).max(1_000));
                let retry_ms = header_reset_ms
                    .or_else(|| failure.retry_after_sec.map(|s| s.saturating_mul(1000)));
                let quota_near_limit = snap
                    .and_then(|s| s.get_node(&lease.node_key).map(|node| (s, node)))
                    .map(|(s, node)| is_quota_near_limit_for_cooldown(s, node, &st, now_ms))
                    .unwrap_or_else(|| st.effective_max_quota_pct(now_ms) >= 90.0);
                let api_endpoint_timed_cooldown =
                    lease.node_type == NodeType::ApiEndpoint && failure.retry_after_sec != Some(0);
                let deterministic_rate_limit = api_endpoint_timed_cooldown
                    || header_reset_ms.is_some()
                    || quota_near_limit
                    || failure
                        .retry_after_sec
                        .is_some_and(|s| s >= ANTI_AVALANCHE_LONG_RETRY_AFTER_SEC);
                // A Gemini group suppresses the node-wide sink even when Google
                // supplies neither RetryInfo nor a reset. Use its scoped ladder.
                let gemini_group = lease.node_type == NodeType::GeminiEnv
                    && lease
                        .quota_group
                        .as_deref()
                        .and_then(format_quota_group_scope)
                        .is_some();
                let wants_cooldown = gemini_group
                    || api_endpoint_timed_cooldown
                    || failure.cooldown_scope.is_some()
                    || header_reset_ms.is_some()
                    || retry_ms.is_some_and(|ms| ms >= 2_000)
                    || quota_near_limit;
                let bounded_break = is_last_dispatchable_in_pool
                    && !deterministic_rate_limit
                    && st.anti_avalanche_soft_sinks >= ANTI_AVALANCHE_SOFT_SINK_BREAK_THRESHOLD;
                let apply_cooldown = (wants_cooldown
                    && (!is_last_dispatchable_in_pool || deterministic_rate_limit))
                    || bounded_break;
                // Bounded break: after ANTI_AVALANCHE_SOFT_SINK_BREAK_THRESHOLD consecutive
                // sink-only downgrades on the last dispatchable node, the next non-deterministic
                // 429 takes one short real cooldown instead of absorbing 429s forever.
                if is_last_dispatchable_in_pool && !deterministic_rate_limit {
                    st.anti_avalanche_soft_sinks = if bounded_break {
                        0
                    } else {
                        st.anti_avalanche_soft_sinks.saturating_add(1)
                    };
                }

                // Sink on 429 (global restricted_band = 1) EXCEPT:
                // - when an ApiEndpoint enters a timed cooldown — otherwise `sink_seq > 0`
                //   leaves it permanently stuck in `restricted_band = 1` behind healthy
                //   peers even after `Retry-After` expires;
                // - when the failure explicitly names its own scope (an explicit
                //   `cooldown_scope`, the `fable_rate_limited` signature, or a Gemini quota
                //   group) — e.g. Fable's `group:fable` window. The sink is node-wide:
                //   sinking on an explicitly scoped limit drags every other model on the
                //   slot into the soft band (Opus reading "principal rate limit" after a
                //   Fable 429, #4166/#4347). The scoped `model_cooldowns` entry already
                //   covers exactly the affected requests, so the sink adds cross-model
                //   contagion and nothing else. Note the DEFAULT model-scoped 429 (no
                //   explicit signal) still sinks: that is the historical anti-flap shape.
                //   The anti-avalanche guard also keeps its sink: when this is the last
                //   dispatchable node, the soft band is the pool's only deadlock escape.
                let explicitly_scoped = failure
                    .cooldown_scope
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty())
                    || failure
                        .error_signature
                        .as_deref()
                        .is_some_and(|sig| sig.trim().eq_ignore_ascii_case("fable_rate_limited"))
                    || gemini_group;
                if api_endpoint_timed_cooldown {
                    st.sink_seq = 0;
                    st.sink_is_rate_limit = false;
                    st.sink_expires_at_ms = 0;
                } else if explicitly_scoped && !is_last_dispatchable_in_pool {
                    // Explicitly scoped limit: leave the sink untouched (neither arm nor clear).
                } else {
                    let seq = sink_counter.fetch_add(1, Ordering::Relaxed) + 1;
                    st.sink_seq = seq;
                    st.sink_is_rate_limit = true;
                    st.sink_expires_at_ms = 0;
                    emit_sunk = true;
                }

                if apply_cooldown {
                    if scope.as_str() == "*" {
                        let dur_ms = if bounded_break {
                            anti_avalanche_break_ms(retry_ms, RATE_LIMIT_429_LADDER_MS[0])
                        } else {
                            match retry_ms {
                                Some(ms) => ms,
                                None => {
                                    let step = if lease.is_probe_one {
                                        st.node_cooldown_step
                                    } else {
                                        let s = st.node_cooldown_step;
                                        st.node_cooldown_step = (st.node_cooldown_step + 1)
                                            .min(RATE_LIMIT_429_LADDER_MS.len() as u32 - 1);
                                        s
                                    };
                                    RATE_LIMIT_429_LADDER_MS
                                        [(step as usize).min(RATE_LIMIT_429_LADDER_MS.len() - 1)]
                                }
                            }
                        };
                        if dur_ms > 0 {
                            let target_until = now_ms.saturating_add(dur_ms);
                            let keep_quota_reason = st.node_cooldown_until_ms > now_ms
                                && st.node_cooldown_reason.as_deref() == Some("quota_exhausted");
                            if st.node_cooldown_until_ms <= now_ms
                                || target_until >= st.node_cooldown_until_ms
                            {
                                st.node_cooldown_until_ms = target_until;
                                if !keep_quota_reason {
                                    st.node_cooldown_reason =
                                        Some(CompactString::const_new("rate_limit_429"));
                                }
                            }
                            emit_cooldown_detail =
                                Some(format!("node dur_ms={dur_ms} reason=rate_limit_429"));
                            if dur_ms > LONG_COOLDOWN_PERSIST_THRESHOLD_MS {
                                pre_snap.persisted_node_penalty = true;
                                penalty_to_persist = Some(NodePenaltyDto {
                                    codex_grant: lease.codex_grant.clone(),
                                    node_key: lease.node_key.clone(),
                                    node_type: lease.node_type,
                                    node_id: lease.node_id.clone(),
                                    model_scope: CompactString::const_new("*"),
                                    reason: st.node_cooldown_reason.clone().unwrap_or_else(|| {
                                        CompactString::const_new("rate_limit_429")
                                    }),
                                    cooldown_until_ms: st.node_cooldown_until_ms,
                                    ladder_step: st.node_cooldown_step,
                                    permanent: false,
                                    updated_at_ms: now_ms,
                                });
                            }
                        }
                    } else {
                        let ladder = if lease.node_type == NodeType::GeminiEnv {
                            RATE_LIMIT_429_LADDER_MS
                        } else {
                            MODEL_COOLDOWN_LADDER_MS
                        };
                        let dur_ms = if bounded_break {
                            anti_avalanche_break_ms(retry_ms, ladder[0])
                        } else {
                            match retry_ms {
                                Some(ms) => ms,
                                None => {
                                    let entry = st.model_cooldowns.entry(scope.clone()).or_insert(
                                        ModelCooldownEntry {
                                            until_ms: 0,
                                            reason: CompactString::const_new("rate_limit_429"),
                                            ladder_step: 0,
                                        },
                                    );
                                    let step = if lease.is_probe_one {
                                        entry.ladder_step
                                    } else {
                                        let s = entry.ladder_step;
                                        entry.ladder_step =
                                            (entry.ladder_step + 1).min(ladder.len() as u32 - 1);
                                        s
                                    };
                                    ladder[(step as usize).min(ladder.len() - 1)]
                                }
                            }
                        };
                        if dur_ms > 0 {
                            let entry = st.model_cooldowns.entry(scope.clone()).or_insert(
                                ModelCooldownEntry {
                                    until_ms: 0,
                                    reason: CompactString::const_new("rate_limit_429"),
                                    ladder_step: 0,
                                },
                            );
                            if retry_ms.is_some() && !lease.is_probe_one && !bounded_break {
                                entry.ladder_step =
                                    (entry.ladder_step + 1).min(ladder.len() as u32 - 1);
                            }
                            let target_until = now_ms.saturating_add(dur_ms);
                            let keep_quota_reason = entry.until_ms > now_ms
                                && entry.reason.as_str() == "quota_exhausted";
                            if entry.until_ms <= now_ms || target_until >= entry.until_ms {
                                entry.until_ms = target_until;
                                if !keep_quota_reason {
                                    entry.reason = CompactString::const_new("rate_limit_429");
                                }
                            }
                            emit_cooldown_detail = Some(format!(
                                "scope={scope} dur_ms={dur_ms} reason=rate_limit_429"
                            ));
                            if dur_ms > LONG_COOLDOWN_PERSIST_THRESHOLD_MS {
                                pre_snap.persisted_model_penalty = true;
                                penalty_to_persist = Some(NodePenaltyDto {
                                    codex_grant: lease.codex_grant.clone(),
                                    node_key: lease.node_key.clone(),
                                    node_type: lease.node_type,
                                    node_id: lease.node_id.clone(),
                                    model_scope: scope,
                                    reason: entry.reason.clone(),
                                    cooldown_until_ms: entry.until_ms,
                                    ladder_step: entry.ladder_step,
                                    permanent: false,
                                    updated_at_ms: now_ms,
                                });
                            }
                        }
                    }
                }
            }
            ErrorClass::Overloaded529 => {
                let deterministic_overload = failure
                    .quota_headers
                    .as_ref()
                    .and_then(effective_rate_limit_reset_ms)
                    .is_some_and(|r| r > now_ms)
                    || failure
                        .retry_after_sec
                        .is_some_and(|s| s >= ANTI_AVALANCHE_LONG_RETRY_AFTER_SEC);
                let scope = resolve_cooldown_scope(lease, failure, true);
                let bounded_break = is_last_dispatchable_in_pool
                    && !deterministic_overload
                    && st.anti_avalanche_soft_sinks >= ANTI_AVALANCHE_SOFT_SINK_BREAK_THRESHOLD;
                // Bounded break: after ANTI_AVALANCHE_SOFT_SINK_BREAK_THRESHOLD consecutive
                // sink-only downgrades on the last dispatchable node, the next non-deterministic
                // 529 takes one short real cooldown instead of absorbing 529s forever.
                if is_last_dispatchable_in_pool && !deterministic_overload {
                    st.anti_avalanche_soft_sinks = if bounded_break {
                        0
                    } else {
                        st.anti_avalanche_soft_sinks.saturating_add(1)
                    };
                }
                if is_last_dispatchable_in_pool && !deterministic_overload && !bounded_break {
                    let seq = sink_counter.fetch_add(1, Ordering::Relaxed) + 1;
                    st.sink_seq = seq;
                    st.sink_is_rate_limit = true;
                    st.sink_expires_at_ms = 0;
                    emit_sunk = true;
                } else if scope.as_str() == "*" {
                    let dur_ms = if bounded_break {
                        anti_avalanche_break_ms(
                            failure.retry_after_sec.map(|s| s.saturating_mul(1000)),
                            MODEL_COOLDOWN_LADDER_MS[0],
                        )
                    } else {
                        match failure.retry_after_sec {
                            Some(s) => s.saturating_mul(1000),
                            None => {
                                let step = if lease.is_probe_one {
                                    st.node_cooldown_step
                                } else {
                                    let s = st.node_cooldown_step;
                                    st.node_cooldown_step = (st.node_cooldown_step + 1)
                                        .min(MODEL_COOLDOWN_LADDER_MS.len() as u32 - 1);
                                    s
                                };
                                MODEL_COOLDOWN_LADDER_MS
                                    [(step as usize).min(MODEL_COOLDOWN_LADDER_MS.len() - 1)]
                            }
                        }
                    };
                    let target_until = now_ms.saturating_add(dur_ms);
                    let keep_quota_reason = st.node_cooldown_until_ms > now_ms
                        && st.node_cooldown_reason.as_deref() == Some("quota_exhausted");
                    if st.node_cooldown_until_ms <= now_ms
                        || target_until >= st.node_cooldown_until_ms
                    {
                        st.node_cooldown_until_ms = target_until;
                        if !keep_quota_reason {
                            st.node_cooldown_reason =
                                Some(CompactString::const_new("overloaded_529"));
                        }
                    }
                    emit_cooldown_detail =
                        Some(format!("node dur_ms={dur_ms} reason=overloaded_529"));
                    if dur_ms > LONG_COOLDOWN_PERSIST_THRESHOLD_MS {
                        pre_snap.persisted_node_penalty = true;
                        penalty_to_persist = Some(NodePenaltyDto {
                            codex_grant: lease.codex_grant.clone(),
                            node_key: lease.node_key.clone(),
                            node_type: lease.node_type,
                            node_id: lease.node_id.clone(),
                            model_scope: CompactString::const_new("*"),
                            reason: st
                                .node_cooldown_reason
                                .clone()
                                .unwrap_or_else(|| CompactString::const_new("overloaded_529")),
                            cooldown_until_ms: st.node_cooldown_until_ms,
                            ladder_step: st.node_cooldown_step,
                            permanent: false,
                            updated_at_ms: now_ms,
                        });
                    }
                } else {
                    let entry =
                        st.model_cooldowns
                            .entry(scope.clone())
                            .or_insert(ModelCooldownEntry {
                                until_ms: 0,
                                reason: CompactString::const_new("overloaded_529"),
                                ladder_step: 0,
                            });
                    let dur_ms = if bounded_break {
                        anti_avalanche_break_ms(
                            failure.retry_after_sec.map(|s| s.saturating_mul(1000)),
                            MODEL_COOLDOWN_LADDER_MS[0],
                        )
                    } else {
                        match failure.retry_after_sec {
                            Some(s) => s.saturating_mul(1000),
                            None => {
                                let step = if lease.is_probe_one {
                                    entry.ladder_step
                                } else {
                                    let s = entry.ladder_step;
                                    entry.ladder_step = (entry.ladder_step + 1)
                                        .min(MODEL_COOLDOWN_LADDER_MS.len() as u32 - 1);
                                    s
                                };
                                MODEL_COOLDOWN_LADDER_MS
                                    [(step as usize).min(MODEL_COOLDOWN_LADDER_MS.len() - 1)]
                            }
                        }
                    };
                    let target_until = now_ms.saturating_add(dur_ms);
                    let keep_quota_reason =
                        entry.until_ms > now_ms && entry.reason.as_str() == "quota_exhausted";
                    if entry.until_ms <= now_ms || target_until >= entry.until_ms {
                        entry.until_ms = target_until;
                        if !keep_quota_reason {
                            entry.reason = CompactString::const_new("overloaded_529");
                        }
                    }
                    emit_cooldown_detail = Some(format!("model={scope} dur_ms={dur_ms}"));
                    if dur_ms > LONG_COOLDOWN_PERSIST_THRESHOLD_MS {
                        pre_snap.persisted_model_penalty = true;
                        penalty_to_persist = Some(NodePenaltyDto {
                            codex_grant: lease.codex_grant.clone(),
                            node_key: lease.node_key.clone(),
                            node_type: lease.node_type,
                            node_id: lease.node_id.clone(),
                            model_scope: scope,
                            reason: entry.reason.clone(),
                            cooldown_until_ms: entry.until_ms,
                            ladder_step: entry.ladder_step,
                            permanent: false,
                            updated_at_ms: now_ms,
                        });
                    }
                }
            }
            ErrorClass::QuotaExhausted => {
                let explicit_account_wide =
                    failure.cooldown_scope.as_deref().map(str::trim) == Some("*");
                let scope = resolve_cooldown_scope(lease, failure, false);
                let reason = CompactString::const_new("quota_exhausted");
                if !explicit_account_wide
                    && scope.as_str() == "*"
                    && lease.node_type == NodeType::GeminiEnv
                    && lease
                        .model_group
                        .as_deref()
                        .is_some_and(|g| !g.trim().is_empty())
                {
                    let grp = lease.model_group.as_ref().unwrap();
                    let entry =
                        st.model_group_cooldowns
                            .entry(grp.clone())
                            .or_insert(ModelCooldownEntry {
                                until_ms: 0,
                                reason: reason.clone(),
                                ladder_step: 0,
                            });
                    let step = if lease.is_probe_one {
                        entry.ladder_step
                    } else {
                        let s = entry.ladder_step;
                        entry.ladder_step =
                            (entry.ladder_step + 1).min(NODE_COOLDOWN_LADDER_MS.len() as u32 - 1);
                        s
                    };
                    let dur_ms = failure
                        .quota_headers
                        .as_ref()
                        .and_then(effective_rate_limit_reset_ms)
                        .map(|reset| reset.saturating_sub(now_ms).max(1_000))
                        .or_else(|| failure.retry_after_sec.map(|s| s.saturating_mul(1000)))
                        .unwrap_or(
                            NODE_COOLDOWN_LADDER_MS
                                [(step as usize).min(NODE_COOLDOWN_LADDER_MS.len() - 1)],
                        );
                    let target_until = now_ms.saturating_add(dur_ms);
                    if entry.until_ms <= now_ms || target_until >= entry.until_ms {
                        entry.until_ms = target_until;
                    }
                    entry.reason = reason.clone();
                    emit_cooldown_detail =
                        Some(format!("model_group={grp} dur_ms={dur_ms} reason={reason}"));
                } else if scope.as_str() == "*" {
                    let step = if lease.is_probe_one {
                        st.node_cooldown_step
                    } else {
                        let s = st.node_cooldown_step;
                        st.node_cooldown_step = (st.node_cooldown_step + 1)
                            .min(NODE_COOLDOWN_LADDER_MS.len() as u32 - 1);
                        s
                    };
                    let dur_ms = failure
                        .quota_headers
                        .as_ref()
                        .and_then(effective_rate_limit_reset_ms)
                        .map(|reset| reset.saturating_sub(now_ms).max(1_000))
                        .or_else(|| failure.retry_after_sec.map(|s| s.saturating_mul(1000)))
                        .unwrap_or(
                            NODE_COOLDOWN_LADDER_MS
                                [(step as usize).min(NODE_COOLDOWN_LADDER_MS.len() - 1)],
                        );
                    let target_until = now_ms.saturating_add(dur_ms);
                    if st.node_cooldown_until_ms <= now_ms
                        || target_until >= st.node_cooldown_until_ms
                    {
                        st.node_cooldown_until_ms = target_until;
                    }
                    st.node_cooldown_reason = Some(reason.clone());
                    emit_cooldown_detail = Some(format!("node dur_ms={dur_ms} reason={reason}"));
                    if dur_ms > LONG_COOLDOWN_PERSIST_THRESHOLD_MS {
                        pre_snap.persisted_node_penalty = true;
                        penalty_to_persist = Some(NodePenaltyDto {
                            codex_grant: lease.codex_grant.clone(),
                            node_key: lease.node_key.clone(),
                            node_type: lease.node_type,
                            node_id: lease.node_id.clone(),
                            model_scope: CompactString::const_new("*"),
                            reason,
                            cooldown_until_ms: st.node_cooldown_until_ms,
                            ladder_step: st.node_cooldown_step,
                            permanent: false,
                            updated_at_ms: now_ms,
                        });
                    }
                } else {
                    let entry =
                        st.model_cooldowns
                            .entry(scope.clone())
                            .or_insert(ModelCooldownEntry {
                                until_ms: 0,
                                reason: reason.clone(),
                                ladder_step: 0,
                            });
                    let step = if lease.is_probe_one {
                        entry.ladder_step
                    } else {
                        let s = entry.ladder_step;
                        entry.ladder_step =
                            (entry.ladder_step + 1).min(NODE_COOLDOWN_LADDER_MS.len() as u32 - 1);
                        s
                    };
                    let dur_ms = failure
                        .quota_headers
                        .as_ref()
                        .and_then(effective_rate_limit_reset_ms)
                        .map(|reset| reset.saturating_sub(now_ms).max(1_000))
                        .or_else(|| failure.retry_after_sec.map(|s| s.saturating_mul(1000)))
                        .unwrap_or(
                            NODE_COOLDOWN_LADDER_MS
                                [(step as usize).min(NODE_COOLDOWN_LADDER_MS.len() - 1)],
                        );
                    let target_until = now_ms.saturating_add(dur_ms);
                    if entry.until_ms <= now_ms || target_until >= entry.until_ms {
                        entry.until_ms = target_until;
                    }
                    entry.reason = reason.clone();
                    emit_cooldown_detail =
                        Some(format!("scope={scope} dur_ms={dur_ms} reason={reason}"));
                    if dur_ms > LONG_COOLDOWN_PERSIST_THRESHOLD_MS {
                        pre_snap.persisted_model_penalty = true;
                        penalty_to_persist = Some(NodePenaltyDto {
                            codex_grant: lease.codex_grant.clone(),
                            node_key: lease.node_key.clone(),
                            node_type: lease.node_type,
                            node_id: lease.node_id.clone(),
                            model_scope: scope,
                            reason,
                            cooldown_until_ms: entry.until_ms,
                            ladder_step: entry.ladder_step,
                            permanent: false,
                            updated_at_ms: now_ms,
                        });
                    }
                }
            }
            ErrorClass::AuthError => {
                st.consecutive_auth_failures = st.consecutive_auth_failures.saturating_add(1);
                if st.consecutive_auth_failures >= CONSECUTIVE_AUTH_ERROR_LOCK_THRESHOLD {
                    st.schedulable = false;
                    st.dataplane_locked_unschedulable = true;
                    st.unschedulable_reason = Some(CompactString::const_new("auth_dead"));
                    st.credential_lock_generation = st.credential_lock_generation.wrapping_add(1);
                    tracing::warn!(
                        node_key = %lease.node_key,
                        node_type = ?lease.node_type,
                        pool_id = %lease.resolved_pool_id,
                        request_id = %lease.request_id,
                        http_status = failure.http_status,
                        error_signature = ?failure.error_signature,
                        consecutive_auth_failures = st.consecutive_auth_failures,
                        reason = "auth_dead",
                        "locking node out of dataplane pool after consecutive auth errors without 200 recovery"
                    );
                    emit_cooldown_detail = Some(format!(
                        "dataplane_auth_lock consecutive_auth_failures={} reason=auth_dead",
                        st.consecutive_auth_failures
                    ));
                } else {
                    let reason = CompactString::const_new("auth_error");
                    // Start at the first durable step, advancing the stored cursor as
                    // well as the duration so consecutive denials reach 300s and 600s.
                    let durable = gemini_durable_auth_penalty(lease.node_type, failure);
                    let mut step = st.node_cooldown_step as usize;
                    if durable {
                        step = step.max(
                            NODE_COOLDOWN_LADDER_MS
                                .partition_point(|&ms| ms <= LONG_COOLDOWN_PERSIST_THRESHOLD_MS),
                        );
                    }
                    step = step.min(NODE_COOLDOWN_LADDER_MS.len() - 1);
                    if !lease.is_probe_one {
                        st.node_cooldown_step =
                            (step + 1).min(NODE_COOLDOWN_LADDER_MS.len() - 1) as u32;
                    }
                    let ladder_ms = NODE_COOLDOWN_LADDER_MS[step];
                    let dur_ms = failure
                        .quota_headers
                        .as_ref()
                        .and_then(effective_rate_limit_reset_ms)
                        .map(|reset| reset.saturating_sub(now_ms).max(1_000))
                        .or_else(|| failure.retry_after_sec.map(|s| s.saturating_mul(1000)))
                        .unwrap_or(ladder_ms);
                    let dur_ms = if durable {
                        dur_ms.max(ladder_ms)
                    } else {
                        dur_ms
                    };
                    let target_until = now_ms.saturating_add(dur_ms);
                    if st.node_cooldown_until_ms <= now_ms
                        || target_until >= st.node_cooldown_until_ms
                    {
                        st.node_cooldown_until_ms = target_until;
                        st.node_cooldown_reason = Some(reason.clone());
                    }
                    emit_cooldown_detail = Some(format!("node dur_ms={dur_ms} reason={reason}"));
                    if dur_ms > LONG_COOLDOWN_PERSIST_THRESHOLD_MS {
                        pre_snap.persisted_node_penalty = true;
                        penalty_to_persist = Some(NodePenaltyDto {
                            codex_grant: lease.codex_grant.clone(),
                            node_key: lease.node_key.clone(),
                            node_type: lease.node_type,
                            node_id: lease.node_id.clone(),
                            model_scope: CompactString::const_new("*"),
                            reason,
                            cooldown_until_ms: st.node_cooldown_until_ms,
                            ladder_step: st.node_cooldown_step,
                            permanent: false,
                            updated_at_ms: now_ms,
                        });
                    }
                }
            }
            ErrorClass::Timeout => {
                st.consecutive_failures = st.consecutive_failures.saturating_add(1);
                // §12-1 with ted's Q3 = B: a pre-commit timeout no longer sinks the node. The
                // c91ba3827 snowball guard keeps the staging: below the escalation threshold, or
                // while a committed healthy stream is still in flight on this node, only the
                // model is cooled (no sink, no node ban). Escalation bans the whole node for 30s
                // (Unavailable); its expiry is resolved against the real recovery state (§13.2).
                if st.consecutive_failures < PRE_COMMIT_TIMEOUT_NODE_ESCALATION_THRESHOLD
                    || st.has_committed_in_flight()
                {
                    let scope = resolve_cooldown_scope(lease, failure, true);
                    let dur_ms = failure
                        .retry_after_sec
                        .map(|s| s.saturating_mul(1000))
                        .unwrap_or(PRE_COMMIT_TIMEOUT_MODEL_COOLDOWN_MS);
                    if scope.as_str() == "*" {
                        let target_until = now_ms.saturating_add(dur_ms);
                        if st.node_cooldown_until_ms <= now_ms
                            || target_until >= st.node_cooldown_until_ms
                        {
                            st.node_cooldown_until_ms = target_until;
                            st.node_cooldown_reason = Some(CompactString::const_new("timeout"));
                        }
                        emit_cooldown_detail = Some(format!("node dur_ms={dur_ms} reason=timeout"));
                        if dur_ms > LONG_COOLDOWN_PERSIST_THRESHOLD_MS {
                            pre_snap.persisted_node_penalty = true;
                            penalty_to_persist = Some(NodePenaltyDto {
                                codex_grant: lease.codex_grant.clone(),
                                node_key: lease.node_key.clone(),
                                node_type: lease.node_type,
                                node_id: lease.node_id.clone(),
                                model_scope: CompactString::const_new("*"),
                                reason: st
                                    .node_cooldown_reason
                                    .clone()
                                    .unwrap_or_else(|| CompactString::const_new("timeout")),
                                cooldown_until_ms: st.node_cooldown_until_ms,
                                ladder_step: st.node_cooldown_step,
                                permanent: false,
                                updated_at_ms: now_ms,
                            });
                        }
                    } else {
                        let entry =
                            st.model_cooldowns
                                .entry(scope.clone())
                                .or_insert(ModelCooldownEntry {
                                    until_ms: 0,
                                    reason: CompactString::const_new("timeout"),
                                    ladder_step: 0,
                                });
                        let target_until = now_ms.saturating_add(dur_ms);
                        if entry.until_ms <= now_ms || target_until >= entry.until_ms {
                            entry.until_ms = target_until;
                            entry.reason = CompactString::const_new("timeout");
                        }
                        emit_cooldown_detail =
                            Some(format!("model={scope} dur_ms={dur_ms} reason=timeout"));
                        if dur_ms > LONG_COOLDOWN_PERSIST_THRESHOLD_MS {
                            pre_snap.persisted_model_penalty = true;
                            penalty_to_persist = Some(NodePenaltyDto {
                                codex_grant: lease.codex_grant.clone(),
                                node_key: lease.node_key.clone(),
                                node_type: lease.node_type,
                                node_id: lease.node_id.clone(),
                                model_scope: scope,
                                reason: CompactString::const_new("timeout"),
                                cooldown_until_ms: entry.until_ms,
                                ladder_step: entry.ladder_step,
                                permanent: false,
                                updated_at_ms: now_ms,
                            });
                        }
                    }
                } else {
                    // Node-level escalation: 30s transient ban on top of the existing ladder.
                    st.apply_transient_ban(TransientBanCause::Timeout, now_ms);
                    emit_ban = Some(TransientBanCause::Timeout);
                    let step = if lease.is_probe_one {
                        st.node_cooldown_step
                    } else {
                        let s = st.node_cooldown_step;
                        st.node_cooldown_step = (st.node_cooldown_step + 1)
                            .min(NODE_COOLDOWN_LADDER_MS.len() as u32 - 1);
                        s
                    };
                    let dur_ms = failure
                        .retry_after_sec
                        .map(|s| s.saturating_mul(1000))
                        .unwrap_or(
                            NODE_COOLDOWN_LADDER_MS
                                [(step as usize).min(NODE_COOLDOWN_LADDER_MS.len() - 1)],
                        );
                    let target_until = now_ms.saturating_add(dur_ms);
                    let reason = CompactString::from(format!("http_{}", failure.http_status));
                    if st.node_cooldown_until_ms <= now_ms
                        || target_until >= st.node_cooldown_until_ms
                    {
                        st.node_cooldown_until_ms = target_until;
                        st.node_cooldown_reason = Some(reason.clone());
                    }
                    emit_cooldown_detail =
                        Some(format!("node http={} dur_ms={dur_ms}", failure.http_status));
                    if dur_ms > LONG_COOLDOWN_PERSIST_THRESHOLD_MS {
                        pre_snap.persisted_node_penalty = true;
                        penalty_to_persist = Some(NodePenaltyDto {
                            codex_grant: lease.codex_grant.clone(),
                            node_key: lease.node_key.clone(),
                            node_type: lease.node_type,
                            node_id: lease.node_id.clone(),
                            model_scope: CompactString::const_new("*"),
                            reason: st.node_cooldown_reason.clone().unwrap_or(reason),
                            cooldown_until_ms: st.node_cooldown_until_ms,
                            ladder_step: st.node_cooldown_step,
                            permanent: false,
                            updated_at_ms: now_ms,
                        });
                    }
                }
            }
            ErrorClass::Server5xx
            | ErrorClass::Transport
            | ErrorClass::Client4xx
            | ErrorClass::Unknown => {
                st.consecutive_failures = st.consecutive_failures.saturating_add(1);
                if effective_class == ErrorClass::Server5xx {
                    // §12-1: 5xx (even with `retry_after_sec: Some(0)`) bans the node for 30s
                    // instead of sinking it; expiry is resolved against the real recovery state.
                    st.apply_transient_ban(TransientBanCause::Server5xx, now_ms);
                    emit_ban = Some(TransientBanCause::Server5xx);
                } else {
                    // Sink proxy / transport / unknown faults within their tier so repeated
                    // failures (even with `retry_after_sec: Some(0)`) move to sub-bucket 2
                    // instead of staying first-choice in sub-bucket 0.
                    let seq = sink_counter.fetch_add(1, Ordering::Relaxed) + 1;
                    st.sink_seq = seq;
                    if !st.sink_is_rate_limit {
                        st.sink_expires_at_ms =
                            now_ms.saturating_add(TRANSIENT_SINK_RECOVERY_WINDOW_MS);
                    }
                    emit_sunk = true;
                }

                if failure.retry_after_sec != Some(0) {
                    let step = if lease.is_probe_one {
                        st.node_cooldown_step
                    } else {
                        let s = st.node_cooldown_step;
                        st.node_cooldown_step = (st.node_cooldown_step + 1)
                            .min(NODE_COOLDOWN_LADDER_MS.len() as u32 - 1);
                        s
                    };
                    let dur_ms = failure
                        .retry_after_sec
                        .map(|s| s.saturating_mul(1000))
                        .unwrap_or(
                            NODE_COOLDOWN_LADDER_MS
                                [(step as usize).min(NODE_COOLDOWN_LADDER_MS.len() - 1)],
                        );
                    let target_until = now_ms.saturating_add(dur_ms);
                    if st.node_cooldown_until_ms <= now_ms
                        || target_until >= st.node_cooldown_until_ms
                    {
                        st.node_cooldown_until_ms = target_until;
                        st.node_cooldown_reason =
                            Some(CompactString::from(format!("http_{}", failure.http_status)));
                    }
                    emit_cooldown_detail =
                        Some(format!("node http={} dur_ms={dur_ms}", failure.http_status));
                    if dur_ms > LONG_COOLDOWN_PERSIST_THRESHOLD_MS {
                        pre_snap.persisted_node_penalty = true;
                        penalty_to_persist = Some(NodePenaltyDto {
                            codex_grant: lease.codex_grant.clone(),
                            node_key: lease.node_key.clone(),
                            node_type: lease.node_type,
                            node_id: lease.node_id.clone(),
                            model_scope: CompactString::const_new("*"),
                            reason: CompactString::from(format!("http_{}", failure.http_status)),
                            cooldown_until_ms: st.node_cooldown_until_ms,
                            ladder_step: st.node_cooldown_step,
                            permanent: false,
                            updated_at_ms: now_ms,
                        });
                    }
                }
            }
            ErrorClass::JevBlocked
            | ErrorClass::Refusal
            | ErrorClass::ContextTooLong
            | ErrorClass::RequestProtocol
            | ErrorClass::KernelBusy
            | ErrorClass::PermanentBan => {}
        }
        // Q1 = B: the single half-open probe failed with a transient fault -> ban again for 30s.
        // The node is already banned, so Q3's model-level staging (and Transport's sink-only
        // penalty) does not apply to its probe. Quota / auth / request faults keep their own
        // handling; the node stays half-open and the next probe still passes those gates.
        if was_ban_probe
            && emit_ban.is_none()
            && matches!(
                effective_class,
                ErrorClass::Timeout
                    | ErrorClass::Server5xx
                    | ErrorClass::Transport
                    | ErrorClass::Unknown
            )
        {
            let cause = st.transient_ban_cause.unwrap_or(TransientBanCause::Timeout);
            st.apply_transient_ban(cause, now_ms);
            emit_ban = Some(cause);
        }
        st.sync_fast(&node_rt.fast);
    }

    if let Some(p) = penalty_to_persist {
        delta_ring.record_penalty_upsert(p);
    }

    // 4. Poison request multi-node rollback detection (403 or 5xx on >=2 distinct healthy nodes
    //    with the exact same normalized error signature while provider was healthy in last 5 min).
    //    Exclude `Overloaded529` and account-level `AuthError` so multiple broken/banned credentials
    //    returning identical 403 bodies fail over cleanly instead of aborting and rolling back cooldowns,
    //    while non-account 403 request rejections (mapped to `AuthError` by HTTP 403 callers) still
    //    trigger multi-node `PoisonAbort` and rollback.
    let poison_eligible = (failure.http_status == 403 || failure.http_status >= 500)
        && effective_class != ErrorClass::Overloaded529
        && !(effective_class == ErrorClass::AuthError
            && (failure.http_status != 403
                || is_account_level_403_auth_error(failure)
                || gemini_durable_auth_penalty(lease.node_type, failure)))
        && was_healthy_node
        && is_provider_recently_healthy(provider_last_healthy, lease.provider, now_ms);

    if poison_eligible {
        let sig = normalize_error_signature(
            failure.http_status,
            failure.error_signature.as_deref(),
            failure.error_message.as_deref(),
        );

        poison_tracker.retain(|_, w| w.expires_at_ms > now_ms);
        let rollback_hits = {
            let mut entry = poison_tracker
                .entry(lease.request_id.clone())
                .or_insert_with(|| PoisonWindow {
                    signature: sig.clone(),
                    hits: Vec::new(),
                    expires_at_ms: now_ms.saturating_add(POISON_WINDOW_TTL_MS),
                });
            entry.expires_at_ms = now_ms.saturating_add(POISON_WINDOW_TTL_MS);

            if entry.signature == sig {
                if !entry.hits.iter().any(|h| h.node_key == lease.node_key) {
                    entry.hits.push(pre_snap);
                }
                if has_independent_poison_hits(&entry.hits) {
                    Some(entry.hits.clone())
                } else {
                    None
                }
            } else {
                // Different error signature on retry: reset tracking window to new signature.
                entry.signature = sig.clone();
                entry.hits.clear();
                entry.hits.push(pre_snap);
                None
            }
        };
        if rollback_hits.is_some() {
            poison_tracker.remove(&lease.request_id);
        }

        if let Some(hits) = rollback_hits {
            // Rollback cooldowns & failure counters on ALL nodes hit by this poison request!
            for h in &hits {
                if let Some(rt) = nodes.get(&h.node_key) {
                    let mut st = rt.inner.lock();
                    if st.codex_grant.as_ref().is_some_and(|g| g != &h.codex_grant) {
                        continue;
                    }
                    st.node_cooldown_until_ms = h.prev_node_cooldown_until_ms;
                    st.node_cooldown_reason = h.prev_node_cooldown_reason.clone();
                    st.node_cooldown_step = h.prev_node_cooldown_step;
                    st.consecutive_failures = h.prev_consecutive_failures;
                    st.consecutive_auth_failures = h.prev_consecutive_auth_failures;
                    st.sink_seq = h.prev_sink_seq;
                    st.sink_is_rate_limit = h.prev_sink_is_rate_limit;
                    st.sink_expires_at_ms = h.prev_sink_expires_at_ms;
                    st.transient_ban_until_ms = h.prev_transient_ban_until_ms;
                    st.transient_ban_cause = h.prev_transient_ban_cause;
                    st.transient_ban_hold = h.prev_transient_ban_hold.clone();
                    match &h.prev_model_cooldown {
                        Some(prev_mc) => {
                            st.model_cooldowns.insert(h.model.clone(), prev_mc.clone());
                        }
                        None => {
                            st.model_cooldowns.remove(&h.model);
                        }
                    }
                    st.sync_fast(&rt.fast);
                }
                if h.persisted_node_penalty {
                    delta_ring.record_penalty_delete(PenaltyDeleteKeyDto {
                        codex_grant: h.codex_grant.clone(),
                        node_key: h.node_key.clone(),
                        model_scope: CompactString::const_new("*"),
                    });
                }
                if h.persisted_model_penalty {
                    delta_ring.record_penalty_delete(PenaltyDeleteKeyDto {
                        codex_grant: h.codex_grant.clone(),
                        node_key: h.node_key.clone(),
                        model_scope: h.model.clone(),
                    });
                }
            }

            let reason = format!(
                "identical error signature ({}) reproduced across {} healthy nodes",
                &sig[..12.min(sig.len())],
                hits.len()
            );
            events.emit(
                SchedulerEventKind::PoisonAbort,
                Some(lease.resolved_pool_id.clone()),
                Some(lease.node_key.clone()),
                Some(lease.request_id.clone()),
                Some(reason.clone()),
            );
            return FailureVerdict::PoisonAbort(reason);
        }
    }

    if emit_sunk {
        let sunk_reason = if effective_class == ErrorClass::RateLimit429 {
            "429_sunk"
        } else {
            "failure_sunk"
        };
        events.emit(
            SchedulerEventKind::NodeSunk,
            Some(lease.resolved_pool_id.clone()),
            Some(lease.node_key.clone()),
            Some(lease.request_id.clone()),
            Some(sunk_reason.to_owned()),
        );
    }
    if let Some(cause) = emit_ban {
        events.emit(
            SchedulerEventKind::NodeCooldown,
            Some(lease.resolved_pool_id.clone()),
            Some(lease.node_key.clone()),
            Some(lease.request_id.clone()),
            Some(format!(
                "transient_ban cause={} dur_ms={TRANSIENT_BAN_MS}",
                cause.as_str()
            )),
        );
    }
    if let Some(detail) = emit_cooldown_detail {
        events.emit(
            SchedulerEventKind::NodeCooldown,
            Some(lease.resolved_pool_id.clone()),
            Some(lease.node_key.clone()),
            Some(lease.request_id.clone()),
            Some(detail),
        );
    }

    FailureVerdict::Recorded
}

pub fn infer_error_class(f: &FailureReport) -> ErrorClass {
    if f.error_class != ErrorClass::Unknown {
        return f.error_class;
    }
    if f.http_status == 503
        && [f.error_signature.as_deref(), f.error_message.as_deref()]
            .into_iter()
            .flatten()
            .any(|detail| {
                let lower = detail.to_ascii_lowercase();
                lower.contains("runtime_queue_full")
                    || lower.contains("runtime queue is full")
                    || lower.contains("acp_tool_conflict_worker_cap")
                    || lower.contains("acp_worker_capacity_exhausted")
                    || lower.contains("acp_mcp_bridge_not_ready")
                    || lower.contains("queue_full")
                    || lower.contains("input_busy")
                    || lower.contains("slot_busy")
            })
    {
        return ErrorClass::KernelBusy;
    }
    if f.http_status == 503
        && (f.error_signature.as_deref().is_some_and(|sig| {
            sig.eq_ignore_ascii_case("gemini_upstream_unavailable")
                || sig.eq_ignore_ascii_case("upstream_unavailable")
                || sig.eq_ignore_ascii_case("provider_overloaded")
                || sig.eq_ignore_ascii_case("model_capacity_exhausted")
        }) || f.error_message.as_deref().is_some_and(|msg| {
            let lower = msg.to_ascii_lowercase();
            lower.contains("no capacity available") || lower.contains("model_capacity_exhausted")
        }))
    {
        return ErrorClass::Overloaded529;
    }
    if f.http_status == 408
        || f.http_status == 504
        || (f.http_status == 200
            && (f
                .error_signature
                .as_deref()
                .is_some_and(|sig| sig.to_ascii_lowercase().contains("timeout"))
                || f.error_message.as_deref().is_some_and(|msg| {
                    let lower = msg.to_ascii_lowercase();
                    lower.contains("timeout") || lower.contains("timed out")
                })))
    {
        return ErrorClass::Timeout;
    }
    match f.http_status {
        429 => ErrorClass::RateLimit429,
        529 => ErrorClass::Overloaded529,
        401 => ErrorClass::AuthError,
        403 => ErrorClass::Client4xx,
        400..=499 => ErrorClass::Client4xx,
        500..=599 => ErrorClass::Server5xx,
        _ => ErrorClass::Unknown,
    }
}

/// Error signature of a pre-commit first-byte timeout (CRAGGemini `504 first_byte_timeout`, the
/// gateway's local first-byte timer, or a Gemini pre-commit deadline with no byte yet).
pub const FIRST_BYTE_TIMEOUT_SIGNATURE: &str = "first_byte_timeout";

/// A first-byte timeout means the turn was slow to start (deep thinking, long prefill, a large
/// context), not that the account is broken: it never bans the node and keeps sticky bindings,
/// but consecutive hits apply the C-class stepped cooldown `[15s, 30s, 120s, 600s]` starting from
/// the 2nd consecutive hit (reset on healthy recovery).
pub fn is_first_byte_timeout(f: &FailureReport) -> bool {
    infer_error_class(f) == ErrorClass::Timeout
        && f.error_signature
            .as_deref()
            .is_some_and(|sig| sig.eq_ignore_ascii_case(FIRST_BYTE_TIMEOUT_SIGNATURE))
}

pub fn is_gemini_admission_unavailable(f: &FailureReport) -> bool {
    f.error_signature
        .as_deref()
        .is_some_and(|sig| sig.eq_ignore_ascii_case("gemini_admission_unavailable"))
}

pub fn is_gemini_submission_uncertain(f: &FailureReport) -> bool {
    f.error_signature
        .as_deref()
        .is_some_and(|sig| sig.eq_ignore_ascii_case("gemini_submission_uncertain"))
}

pub fn is_gemini_environment_warming(f: &FailureReport) -> bool {
    f.error_signature
        .as_deref()
        .is_some_and(|sig| sig.eq_ignore_ascii_case("gemini_environment_warming"))
}

/// C-class transient failures that use the unified stepped backoff ladder `[15s, 30s, 120s, 600s]`
/// without banning the account or unbinding sticky sessions.
pub fn is_c_class_soft_backoff_failure(_node_type: NodeType, f: &FailureReport) -> bool {
    is_first_byte_timeout(f)
        || is_gemini_admission_unavailable(f)
        || is_gemini_submission_uncertain(f)
        || is_gemini_environment_warming(f)
}

/// Apply unified C-class stepped backoff `[15s, 30s, 120s, 600s]` to `node_rt`.
/// Does not ban the node, does not set `permanent_unschedulable`, does not increment
/// `consecutive_failures` or sink, and resets on healthy recovery.
pub fn apply_c_class_stepped_backoff(
    lease: &ActiveLease,
    failure: &FailureReport,
    node_rt: &NodeRuntimeState,
    events: &EventRingBuffer,
    now_ms: u64,
    is_last_dispatchable_in_pool: bool,
) -> Option<u64> {
    let is_fb = is_first_byte_timeout(failure);
    let reason = if is_fb {
        CompactString::const_new(FIRST_BYTE_TIMEOUT_SIGNATURE)
    } else if let Some(sig) = failure
        .error_signature
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        CompactString::from(sig)
    } else {
        CompactString::from(format!("http_{}", failure.http_status))
    };

    let dur_ms = {
        let mut st = node_rt.inner.lock();
        if lease.node_type == NodeType::CodexVm
            && st
                .codex_grant
                .as_ref()
                .is_some_and(|g| g != &lease.codex_grant)
        {
            return None;
        }
        let raw_dur_ms = if is_fb {
            if !lease.is_probe_one {
                st.first_byte_timeout_streak = st.first_byte_timeout_streak.saturating_add(1);
            }
            if st.first_byte_timeout_streak < 2 {
                return None;
            }
            let idx = ((st.first_byte_timeout_streak - 2) as usize)
                .min(C_CLASS_BACKOFF_LADDER_MS.len() - 1);
            C_CLASS_BACKOFF_LADDER_MS[idx]
        } else {
            let step = if lease.is_probe_one {
                st.c_class_backoff_step
            } else {
                let s = st.c_class_backoff_step;
                st.c_class_backoff_step =
                    (st.c_class_backoff_step + 1).min(C_CLASS_BACKOFF_LADDER_MS.len() as u32 - 1);
                s
            };
            C_CLASS_BACKOFF_LADDER_MS[(step as usize).min(C_CLASS_BACKOFF_LADDER_MS.len() - 1)]
        };
        let dur_ms = if is_last_dispatchable_in_pool {
            raw_dur_ms.min(ANTI_AVALANCHE_BREAK_MS)
        } else {
            raw_dur_ms
        };
        let target_until = now_ms.saturating_add(dur_ms);
        if st.node_cooldown_until_ms <= now_ms || target_until >= st.node_cooldown_until_ms {
            st.node_cooldown_until_ms = target_until;
            st.node_cooldown_reason = Some(reason.clone());
        }
        st.sync_fast(&node_rt.fast);
        dur_ms
    };

    events.emit(
        SchedulerEventKind::NodeCooldown,
        Some(lease.resolved_pool_id.clone()),
        Some(lease.node_key.clone()),
        Some(lease.request_id.clone()),
        Some(format!("c_class_backoff dur_ms={dur_ms} reason={reason}")),
    );
    Some(dur_ms)
}

/// Apply model/quota-group scoped cooldown for `GeminiHost` `QuotaExhausted` / `RateLimit429` /
/// `Overloaded529` failures so an exhausted or rate-limited group stops repeat hits immediately
/// without waiting for background `model_test` and without blocking sibling models/groups.
#[allow(clippy::too_many_arguments)]
pub fn apply_gemini_host_scoped_cooldown(
    lease: &ActiveLease,
    failure: &FailureReport,
    effective_class: ErrorClass,
    snap: Option<&IndexedSnapshot>,
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    delta_ring: &DirtyDeltaRing,
    events: &EventRingBuffer,
    now_ms: u64,
) -> Option<u64> {
    let node_rt = nodes.get(&lease.node_key)?;
    let is_quota = effective_class == ErrorClass::QuotaExhausted;
    let is_last_dispatchable = !is_quota
        && !lease.is_probe_one
        && is_last_dispatchable_node_in_pool(lease, snap, nodes, now_ms);
    let raw_scope = resolve_cooldown_scope(lease, failure, true);
    let scope = if raw_scope.as_str() == "*" {
        lease.model.clone()
    } else {
        raw_scope
    };
    let reason = if is_quota {
        CompactString::const_new("quota_exhausted")
    } else if effective_class == ErrorClass::Overloaded529 {
        CompactString::const_new("overloaded_529")
    } else {
        CompactString::const_new("rate_limit_429")
    };
    let header_reset_ms = failure
        .quota_headers
        .as_ref()
        .and_then(effective_rate_limit_reset_ms)
        .filter(|&r| r > now_ms)
        .map(|r| r.saturating_sub(now_ms).max(1_000));
    let retry_ms = header_reset_ms.or_else(|| {
        failure
            .retry_after_sec
            .filter(|&s| s > 0)
            .map(|s| s.saturating_mul(1000))
    });
    let ladder = if is_quota {
        NODE_COOLDOWN_LADDER_MS
    } else {
        RATE_LIMIT_429_LADDER_MS
    };

    let mut penalty_to_persist: Option<NodePenaltyDto> = None;
    let dur_ms = {
        let mut st = node_rt.inner.lock();
        let entry = st
            .model_cooldowns
            .entry(scope.clone())
            .or_insert(ModelCooldownEntry {
                until_ms: 0,
                reason: reason.clone(),
                ladder_step: 0,
            });
        let raw_dur_ms = match retry_ms {
            Some(ms) => {
                if !lease.is_probe_one {
                    entry.ladder_step = (entry.ladder_step + 1).min(ladder.len() as u32 - 1);
                }
                ms
            }
            None => {
                let step = if lease.is_probe_one {
                    entry.ladder_step
                } else {
                    let s = entry.ladder_step;
                    entry.ladder_step = (entry.ladder_step + 1).min(ladder.len() as u32 - 1);
                    s
                };
                ladder[(step as usize).min(ladder.len() - 1)]
            }
        };
        let dur_ms = if is_last_dispatchable {
            raw_dur_ms.min(ANTI_AVALANCHE_BREAK_MS)
        } else {
            raw_dur_ms
        };
        let target_until = now_ms.saturating_add(dur_ms);
        let keep_quota_reason =
            !is_quota && entry.until_ms > now_ms && entry.reason.as_str() == "quota_exhausted";
        if entry.until_ms <= now_ms || target_until >= entry.until_ms {
            entry.until_ms = target_until;
            if !keep_quota_reason {
                entry.reason = reason.clone();
            }
        }
        if is_quota && dur_ms > LONG_COOLDOWN_PERSIST_THRESHOLD_MS {
            penalty_to_persist = Some(NodePenaltyDto {
                codex_grant: lease.codex_grant.clone(),
                node_key: lease.node_key.clone(),
                node_type: lease.node_type,
                node_id: lease.node_id.clone(),
                model_scope: scope.clone(),
                reason: entry.reason.clone(),
                cooldown_until_ms: entry.until_ms,
                ladder_step: entry.ladder_step,
                permanent: false,
                updated_at_ms: now_ms,
            });
        }
        st.sync_fast(&node_rt.fast);
        dur_ms
    };

    if let Some(p) = penalty_to_persist {
        delta_ring.record_penalty_upsert(p);
    }

    events.emit(
        SchedulerEventKind::NodeCooldown,
        Some(lease.resolved_pool_id.clone()),
        Some(lease.node_key.clone()),
        Some(lease.request_id.clone()),
        Some(format!("scope={scope} dur_ms={dur_ms} reason={reason}")),
    );
    Some(dur_ms)
}

/// Wording the ChatGPT backend uses when the account behind a Codex slot cannot serve the
/// requested model (seat revoked, plan downgraded, account catalog without the model). It
/// arrives as an account-level HTTP 400, not as a request fault.
const ACCOUNT_MODEL_UNSUPPORTED_TEXT: &str =
    "not supported when using codex with a chatgpt account";

/// Signature the gateway stamps on that failure and the cooldown reason the scheduler stores
/// for it, so operators can tell it apart from a generic 400.
pub const ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE: &str = "account_model_unsupported";
/// Signature and `model_cooldowns` reason for a single-model capacity or turn rate-limit
/// rejection (e.g. OpenAI/Codex `turn_rate_limit_exceeded` / `"Codex is at capacity"`).
pub const MODEL_CAPACITY_RATE_LIMIT_SIGNATURE: &str = "model_capacity_rate_limited";
const MODEL_CAPACITY_COOLDOWN_CAP_MS: u64 = 300_000;
pub const CODEX_AUDIO_UNSUPPORTED_SIGNATURE: &str = "codex_audio_unsupported";
/// A 429 the slot kernel answered from its own principal cooldown: nothing went upstream and
/// every model on the slot is refused until it lifts. The `rate_limit` wording makes the park a
/// quota park, so a control-plane sync cannot clear it while it runs.
pub const KERNEL_LOCAL_COOLDOWN_SIGNATURE: &str = "kernel_local_rate_limit";
/// CRAG's own ceiling for that cooldown.
const KERNEL_LOCAL_COOLDOWN_MAX_SEC: u64 = 600;

pub fn is_kernel_local_cooldown(node_type: NodeType, f: &FailureReport) -> bool {
    node_type == NodeType::ClaudeVm
        && f.error_signature.as_deref() == Some(KERNEL_LOCAL_COOLDOWN_SIGNATURE)
}
const CODEX_AUDIO_UNSUPPORTED_TTL_MS: u64 = 5 * 60_000;

/// `true` when `text` carries the Codex account-model-unsupported wording (case-insensitive).
pub fn is_account_model_unsupported_text(text: &str) -> bool {
    text.to_ascii_lowercase()
        .contains(ACCOUNT_MODEL_UNSUPPORTED_TEXT)
}

/// `true` when an HTTP 400 upstream message carries that wording.
pub fn is_account_model_unsupported_400(http_status: u16, message: &str) -> bool {
    http_status == 400 && is_account_model_unsupported_text(message)
}

fn gemini_durable_auth_penalty(node_type: NodeType, failure: &FailureReport) -> bool {
    node_type == NodeType::GeminiEnv
        && !failure.html_or_edge_403
        && !failure.wording_only_ban
        && (failure.http_status == 401
            || (failure.http_status == 403
                && failure.error_signature.as_deref().is_some_and(|code| {
                    matches!(code, "upstream_403" | "upstream_403_empty")
                        || credential_health::adapters::gemini::is_auth_rejection(code)
                })))
}

fn gemini_environment_conflict(node_type: NodeType, failure: &FailureReport) -> bool {
    node_type == NodeType::GeminiEnv
        && failure.error_class == ErrorClass::KernelBusy
        && failure.error_signature.as_deref() == Some("gemini_environment_conflict")
}

/// `true` when an upstream error body/code describes a single-model capacity or turn-rate
/// restriction (such as OpenAI/Codex `turn_rate_limit_exceeded` / `"Codex is at capacity"`),
/// as opposed to account-wide 5h/7d quota exhaustion. Codex may stamp `usage_limit_reached` on
/// capacity rejections too, so that code alone does not tell the two apart.
pub fn is_single_model_capacity_rate_limit_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("turn_rate_limit_exceeded")
        || lower.contains("model_rate_limit_exceeded")
        || lower.contains("codex is at capacity")
        || lower.contains("selected model is at capacity")
        || lower.contains("this model is at capacity")
        || lower.contains("model is at capacity")
        || lower.contains("model is currently at capacity")
        || lower.contains("model is temporarily at capacity")
        || lower.contains("model_capacity_exhausted")
        || lower.contains("no capacity available for model")
        || lower.contains(MODEL_CAPACITY_RATE_LIMIT_SIGNATURE)
}

/// `true` when a failure report represents a single-model capacity / turn-rate restriction
/// that must cool only `lease.model` without triggering whole-node `quota_exhausted`,
/// whole-node 429 sink, or whole-slot restricted state.
pub fn is_single_model_capacity_rate_limit_failure(f: &FailureReport) -> bool {
    (matches!(f.http_status, 429 | 503)
        || matches!(
            f.error_class,
            ErrorClass::RateLimit429 | ErrorClass::QuotaExhausted
        ))
        && [f.error_signature.as_deref(), f.error_message.as_deref()]
            .into_iter()
            .flatten()
            .any(is_single_model_capacity_rate_limit_text)
}

/// `true` when a `model_cooldowns` reason is strictly scoped to a single model and must never
/// elevate the whole node into a slot-wide restricted state in `/live`.
pub(crate) fn is_single_model_only_cooldown_reason(reason: &str) -> bool {
    matches!(
        reason,
        MODEL_CAPACITY_RATE_LIMIT_SIGNATURE | ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE
    )
}

/// `true` when a failure report carries the Codex account-level "model not supported" 400.
fn is_account_model_unsupported_failure(f: &FailureReport) -> bool {
    f.http_status == 400
        && [f.error_message.as_deref(), f.error_signature.as_deref()]
            .into_iter()
            .flatten()
            .any(is_account_model_unsupported_text)
}

/// Failures attributed to the request instead of the node (see [`is_request_fault`] and
/// [`is_first_byte_timeout`]).
///
/// A Codex slot answering 400 `... is not supported when using Codex with a ChatGPT account`
/// describes its account, not the request: that node cannot serve this model, so the failure is
/// node/model-scoped and [`apply_failure`] cools that model on that node. The wording is
/// Codex-specific, so it is only honoured for `NodeType::CodexVm`.
pub fn is_request_scoped_failure(node_type: NodeType, f: &FailureReport) -> bool {
    if gemini_environment_conflict(node_type, f) {
        return false;
    }
    if node_type == NodeType::CodexVm && is_account_model_unsupported_failure(f) {
        return false;
    }
    if is_c_class_soft_backoff_failure(node_type, f) {
        return false;
    }
    is_request_fault(infer_error_class(f), f.http_status)
}

/// Request-side faults and kernel queue saturation are not node faults:
/// no cooldown, no Sink, no sticky unbinding.
pub fn is_request_fault(effective_class: ErrorClass, http_status: u16) -> bool {
    match effective_class {
        ErrorClass::JevBlocked
        | ErrorClass::Refusal
        | ErrorClass::ContextTooLong
        | ErrorClass::KernelBusy
        | ErrorClass::RequestProtocol => true,
        ErrorClass::Client4xx => http_status != 403 && http_status != 429,
        _ => false,
    }
}

pub fn mark_provider_healthy(
    provider_last_healthy: &DashMap<Provider, AtomicU64>,
    provider: Provider,
    now_ms: u64,
) {
    provider_last_healthy
        .entry(provider)
        .or_insert_with(|| AtomicU64::new(now_ms))
        .store(now_ms, Ordering::Relaxed);
}

fn is_provider_recently_healthy(
    provider_last_healthy: &DashMap<Provider, AtomicU64>,
    provider: Provider,
    now_ms: u64,
) -> bool {
    match provider_last_healthy.get(&provider) {
        Some(ts) => {
            let last = ts.load(Ordering::Relaxed);
            now_ms.saturating_sub(last) <= PROVIDER_HEALTHY_RECENT_MS
        }
        None => false,
    }
}

/// Clear node Sink, consecutive failures, and expired/probed cooldown state on confirmed
/// healthy traffic (`commit()` or `release(ReleaseOutcome::Ok)`), without prematurely clearing
/// any still-active cooldown when `is_probe_one == false`.
/// Returns `true` if any active cooldown/restriction was cleared (signaling callers to trigger O(1) handoff).
#[allow(clippy::too_many_arguments)]
pub fn record_healthy_recovery(
    grant: &scheduler_proto::CodexGrant,
    node_key: &NodeKey,
    model: &CompactString,
    quota_group: Option<&str>,
    is_probe_one: bool,
    committed_lease_id: Option<&LeaseId>,
    success_lease_id: Option<&LeaseId>,
    node_rt: &NodeRuntimeState,
    delta_ring: &DirtyDeltaRing,
    now_ms: u64,
) -> bool {
    let mut delete_node_penalty = false;
    let mut deleted_model_scopes = smallvec::SmallVec::<[CompactString; 3]>::new();
    let mut cleared_active_cooldown = false;
    let scopes = applicable_cooldown_scopes(model, quota_group);
    let owner;
    let is_commit_only = committed_lease_id.is_some();
    {
        let mut st = node_rt.inner.lock();
        if let Some(lid) = committed_lease_id {
            if st.live_leases.contains(lid) {
                st.committed_leases.insert(lid.clone());
            }
        }
        owner = match &st.codex_grant {
            Some(current) => {
                let Some(resolved) = current.resolve(node_key, grant) else {
                    return false;
                };
                resolved
            }
            None => grant.clone(),
        };
        if is_commit_only {
            // First-byte commit only marks the lease as committed; defer resetting
            // `consecutive_failures`, `node_cooldown_step`, `sink_seq`, `last_success_at_ms`,
            // and cooldowns until `release(ReleaseOutcome::Ok)` so half-dead nodes that drop
            // mid-stream can still climb the cooldown ladder and cannot fake recent 200s.
            // Q1 = B: only the half-open probe itself releases the transient ban on first byte.
            let released =
                success_lease_id.is_some_and(|lid| st.release_transient_ban_on_probe_success(lid));
            st.sync_fast(&node_rt.fast);
            return released;
        }
        // Q1 = B: the half-open probe succeeded -> the transient ban is released.
        if st.last_success_at_ms < now_ms {
            st.last_success_at_ms = now_ms;
        }
        if st.new_account_warmup_started_ms > 0 {
            st.warmup_completed_requests = st.warmup_completed_requests.saturating_add(1);
            let elapsed = now_ms.saturating_sub(st.new_account_warmup_started_ms);
            if elapsed >= crate::risk_guards::NEW_CLAUDE_WARMUP_STAGE2_MS
                || st.warmup_completed_requests
                    >= crate::risk_guards::NEW_CLAUDE_WARMUP_STAGE2_OK_REQS
            {
                st.new_account_warmup_started_ms = 0;
                st.warmup_completed_requests = 0;
            }
        }
        if let Some(lid) = success_lease_id {
            if st.release_transient_ban_on_probe_success(lid) {
                cleared_active_cooldown = true;
            }
        }
        st.sink_seq = 0;
        st.sink_is_rate_limit = false;
        st.sink_expires_at_ms = 0;
        st.consecutive_failures = 0;
        st.consecutive_auth_failures = 0;
        st.anti_avalanche_soft_sinks = 0;
        st.c_class_backoff_step = 0;
        st.first_byte_timeout_streak = 0;
        if !st.schedulable
            && st.unschedulable_reason.as_deref() == Some("no_ready_api_key")
            && st.temp_unschedulable_reason.as_deref() == Some("all_api_keys_cooling")
            && st.temp_unschedulable_until_ms.is_some_and(|u| u <= now_ms)
        {
            st.schedulable = true;
            st.unschedulable_reason = None;
            st.temp_unschedulable_until_ms = None;
            st.temp_unschedulable_reason = None;
            cleared_active_cooldown = true;
        }
        if is_probe_one {
            st.last_probe_at_ms = 0;
        }
        // A committed stream may still end in 403. Preserve the ladder until
        // the turn actually succeeds, including on the first turn after expiry.
        let awaiting_gemini_result = node_key.starts_with("gemini_env:")
            && st.node_cooldown_reason.as_deref() == Some("auth_error")
            && committed_lease_id.is_some();
        if !awaiting_gemini_result && (is_probe_one || st.node_cooldown_until_ms <= now_ms) {
            if st.node_cooldown_until_ms > now_ms {
                cleared_active_cooldown = true;
            }
            if !st.permanent_unschedulable
                && (st.node_cooldown_until_ms > 0
                    || st.node_cooldown_step > 0
                    || st.node_cooldown_reason.is_some())
            {
                delete_node_penalty = true;
            }
            st.node_cooldown_until_ms = 0;
            st.node_cooldown_reason = None;
            st.node_cooldown_step = 0;
        }
        for scope in scopes {
            if is_probe_one
                || st
                    .model_cooldowns
                    .get(&scope)
                    .is_some_and(|mc| mc.until_ms <= now_ms)
            {
                if let Some(removed) = st.model_cooldowns.remove(&scope) {
                    if removed.until_ms > now_ms {
                        cleared_active_cooldown = true;
                    }
                    deleted_model_scopes.push(scope);
                }
            }
        }
        let mut clear_groups = smallvec::SmallVec::<[CompactString; 2]>::new();
        for (grp, mc) in &st.model_group_cooldowns {
            let matches_target = quota_group
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_some_and(|qg| grp.as_str() == qg)
                || grp.as_str() == model.as_str();
            if mc.until_ms <= now_ms || (is_probe_one && matches_target) {
                clear_groups.push(grp.clone());
            }
        }
        for grp in clear_groups {
            if let Some(removed) = st.model_group_cooldowns.remove(&grp) {
                if removed.until_ms > now_ms {
                    cleared_active_cooldown = true;
                }
                if !deleted_model_scopes.contains(&grp) {
                    deleted_model_scopes.push(grp);
                }
            }
        }
        st.sync_fast(&node_rt.fast);
    }
    if delete_node_penalty {
        delta_ring.record_penalty_delete(PenaltyDeleteKeyDto {
            codex_grant: owner.clone(),
            node_key: node_key.clone(),
            model_scope: CompactString::const_new("*"),
        });
    }
    for scope in deleted_model_scopes {
        delta_ring.record_penalty_delete(PenaltyDeleteKeyDto {
            codex_grant: owner.clone(),
            node_key: node_key.clone(),
            model_scope: scope,
        });
    }
    cleared_active_cooldown
}

/// Manual `/internal/v1/admin/unrest`: clear node/model/model_group cooldowns + 429 Sink + permanent block.
pub fn unrest_node(
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    delta_ring: &DirtyDeltaRing,
    events: &EventRingBuffer,
    node_key: &NodeKey,
    model_scope: Option<&str>,
    permanent_only: bool,
) -> UnrestResponse {
    let mut cleared_cooldowns = 0usize;
    let mut grant = Default::default();
    let mut sink_cleared = false;
    let mut cleared_scopes: Vec<CompactString> = Vec::new();

    if let Some(rt) = nodes.get(node_key) {
        let mut st = rt.inner.lock();
        grant = st.codex_grant.clone().unwrap_or_default();
        if permanent_only {
            if st.permanent_unschedulable {
                st.permanent_unschedulable = false;
                st.permanent_reason = None;
                cleared_cooldowns += 1;
                if st.node_cooldown_until_ms == 0 {
                    cleared_scopes.push(CompactString::const_new("*"));
                }
            }
        } else {
            if st.sink_seq > 0 {
                st.sink_seq = 0;
                st.sink_is_rate_limit = false;
                st.sink_expires_at_ms = 0;
                sink_cleared = true;
            }
            match model_scope
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "*")
            {
                Some(model) => {
                    if st.model_cooldowns.remove(model).is_some() {
                        cleared_cooldowns += 1;
                        cleared_scopes.push(CompactString::from(model));
                    }
                    if st.model_group_cooldowns.remove(model).is_some() {
                        cleared_cooldowns += 1;
                        let scope_key = CompactString::from(model);
                        if !cleared_scopes.contains(&scope_key) {
                            cleared_scopes.push(scope_key);
                        }
                    }
                }
                None => {
                    // A restarted slot kernel has forgotten its own cooldown.
                    if st.temp_unschedulable_reason.as_deref()
                        == Some(KERNEL_LOCAL_COOLDOWN_SIGNATURE)
                    {
                        st.temp_unschedulable_until_ms = None;
                        st.temp_unschedulable_reason = None;
                    }
                    if st.node_cooldown_until_ms > 0
                        || st.permanent_unschedulable
                        || st.has_transient_ban()
                    {
                        cleared_cooldowns += 1;
                        cleared_scopes.push(CompactString::const_new("*"));
                    }
                    st.clear_transient_ban();
                    st.node_cooldown_until_ms = 0;
                    st.node_cooldown_reason = None;
                    st.node_cooldown_step = 0;
                    st.c_class_backoff_step = 0;
                    st.first_byte_timeout_streak = 0;
                    st.permanent_unschedulable = false;
                    st.permanent_reason = None;
                    // Only the plugin's persisted recovery can lift openai_degraded.
                    if st.dataplane_locked_unschedulable
                        || (!st.schedulable
                            && is_dataplane_hard_unschedulable_reason(
                                st.unschedulable_reason.as_deref(),
                            ))
                    {
                        if !st.schedulable {
                            cleared_cooldowns += 1;
                        }
                        st.clear_credential_lock();
                    }
                    st.consecutive_failures = 0;
                    st.consecutive_auth_failures = 0;
                    st.anti_avalanche_soft_sinks = 0;
                    st.probe_in_flight = false;
                    st.last_probe_at_ms = 0;
                    for (m, _) in st.model_cooldowns.drain() {
                        cleared_cooldowns += 1;
                        cleared_scopes.push(m);
                    }
                    for (grp, _) in st.model_group_cooldowns.drain() {
                        cleared_cooldowns += 1;
                        if !cleared_scopes.contains(&grp) {
                            cleared_scopes.push(grp);
                        }
                    }
                }
            }
        }
        st.sync_fast(&rt.fast);
    }

    for scope in cleared_scopes {
        delta_ring.record_penalty_delete(PenaltyDeleteKeyDto {
            codex_grant: grant.clone(),
            node_key: node_key.clone(),
            model_scope: scope,
        });
    }

    events.emit(
        SchedulerEventKind::AdminUnrest,
        None,
        Some(node_key.clone()),
        None,
        Some(format!(
            "cleared_cooldowns={cleared_cooldowns},sink_cleared={sink_cleared}"
        )),
    );

    UnrestResponse {
        ok: true,
        node_key: node_key.clone(),
        cleared_cooldowns,
        sink_cleared,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scheduler_proto::{ModelFamily, ScopedSessionKey};

    #[test]
    fn clearing_cooldowns_preserves_quality_holds() {
        let nodes = DashMap::new();
        let key = CompactString::const_new("codex_vm:qa");
        let node = Arc::new(NodeRuntimeState::default());
        {
            let mut st = node.inner.lock();
            st.openai_degraded_restricted = true;
            st.node_cooldown_until_ms = 123;
        }
        nodes.insert(key.clone(), node.clone());
        let ring = DirtyDeltaRing::new();
        let events = EventRingBuffer::new("ep1");
        for expected in [1, 0] {
            let cleared = unrest_node(&nodes, &ring, &events, &key, None, false);
            assert_eq!(cleared.cleared_cooldowns, expected);
            let st = node.inner.lock();
            assert!(st.openai_degraded_restricted);
            assert_eq!(st.node_cooldown_until_ms, 0);
        }
    }

    #[test]
    fn kernel_busy_records_repeated_failures_without_node_penalty() {
        let node_key = CompactString::const_new("claude_vm:n1");
        let lease = ActiveLease {
            lifecycle: Default::default(),
            unverified_parent: false,
            codex_grant: Default::default(),
            image_scope: None,
            lease_id: CompactString::const_new("lease_1"),
            request_id: CompactString::const_new("req_busy"),
            attempt_no: 1,
            controller_epoch: CompactString::const_new("ep1"),
            origin_pool_id: CompactString::const_new("p1"),
            resolved_pool_id: CompactString::const_new("p1"),
            model: CompactString::const_new("m"),
            model_group: None,
            input_audio: false,
            model_family: ModelFamily::Claude,
            settings_family: ModelFamily::Claude,
            quota_group: None,
            provider: Provider::Anthropic,
            node_key: node_key.clone(),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::const_new("n1"),
            session_key: ScopedSessionKey::new("p1", ModelFamily::Claude, "s1"),
            raw_session_id: None,
            session_id_source: None,
            ancestors: None,
            parent_session_key: None,
            machine_id: None,
            daily_account_key: None,
            daily_image_account_key: None,
            account_key: None,
            is_ephemeral_probe: false,
            is_probe_one: false,
            stood_in: false,
            preserve_machine_home: false,
            keep_session_pin: false,
            prior_node_key: None,
            prior_generation: 0,
            parent_node_key: None,
            reset_generation: 0,
            target_generation: 0,
            committed: false,
            strict_session_overflow: false,
            gate_hold: None,
            created_at_ms: 1_000,
            expires_at_ms: 10_000,
        };
        let nodes = DashMap::new();
        let node = Arc::new(NodeRuntimeState::default());
        nodes.insert(node_key, Arc::clone(&node));
        let poison_tracker = DashMap::new();
        let provider_last_healthy = DashMap::new();
        mark_provider_healthy(&provider_last_healthy, Provider::Anthropic, 1_000);
        let sink_counter = AtomicU64::new(0);
        let delta_ring = DirtyDeltaRing::new();
        let events = EventRingBuffer::new("ep1");
        let failure = FailureReport {
            http_status: 503,
            error_class: ErrorClass::KernelBusy,
            error_signature: Some("runtime_queue_full".to_owned()),
            retry_after_sec: Some(30),
            ..Default::default()
        };

        for now_ms in 1_001..=1_003 {
            assert_eq!(
                apply_failure(
                    &lease,
                    &failure,
                    None,
                    &nodes,
                    &poison_tracker,
                    &provider_last_healthy,
                    &sink_counter,
                    &delta_ring,
                    &events,
                    now_ms,
                ),
                FailureVerdict::Recorded
            );
            let state = node.inner.lock();
            assert_eq!(state.node_cooldown_until_ms, 0);
            assert!(state.model_cooldowns.is_empty());
            assert_eq!(state.consecutive_failures, 0);
            assert!(
                state.sink_seq > 0,
                "kernel busy must apply lightweight sink"
            );
            assert!(!state.sink_is_rate_limit);
            assert_eq!(
                state.sink_expires_at_ms,
                now_ms + KERNEL_BUSY_LIGHT_BACKOFF_MS
            );
            assert!(!state.permanent_unschedulable);
            assert!(
                poison_tracker.is_empty(),
                "kernel busy entered the poison window"
            );
        }
    }

    #[test]
    fn commit_does_not_reset_cooldown_ladder_until_release_success() {
        let rt = NodeRuntimeState::default();
        let delta_ring = DirtyDeltaRing::new();
        let node_key = CompactString::const_new("claude_vm:half_dead");
        let model = CompactString::const_new("claude-sonnet-4-6");
        let lid = CompactString::const_new("ls_half_dead_1");

        {
            let mut st = rt.inner.lock();
            st.live_leases.insert(lid.clone());
            st.consecutive_failures = 2;
            st.node_cooldown_step = 2;
            st.sink_seq = 9;
            st.consecutive_auth_failures = 2;
        }

        let cleared = record_healthy_recovery(
            &Default::default(),
            &node_key,
            &model,
            None,
            false,
            Some(&lid),
            None,
            &rt,
            &delta_ring,
            5_000,
        );
        assert!(!cleared);
        {
            let st = rt.inner.lock();
            assert!(st.committed_leases.contains(&lid));
            assert_eq!(st.consecutive_failures, 2);
            assert_eq!(st.node_cooldown_step, 2);
            assert_eq!(st.sink_seq, 9);
            assert_eq!(st.consecutive_auth_failures, 2);
        }

        let _ = record_healthy_recovery(
            &Default::default(),
            &node_key,
            &model,
            None,
            false,
            None,
            Some(&lid),
            &rt,
            &delta_ring,
            6_000,
        );
        {
            let st = rt.inner.lock();
            assert_eq!(st.consecutive_failures, 0);
            assert_eq!(st.node_cooldown_step, 0);
            assert_eq!(st.sink_seq, 0);
            assert_eq!(st.consecutive_auth_failures, 0);
        }
    }

    #[test]
    fn three_consecutive_auth_errors_lock_node_out_of_dataplane_pool() {
        let node_key = CompactString::const_new("codex_vm:auth_loop_1");
        let lease = ActiveLease {
            lifecycle: Default::default(),
            unverified_parent: false,
            codex_grant: Default::default(),
            image_scope: None,
            lease_id: CompactString::const_new("lease_auth_1"),
            request_id: CompactString::const_new("req_auth_1"),
            attempt_no: 1,
            controller_epoch: CompactString::const_new("ep1"),
            origin_pool_id: CompactString::const_new("p1"),
            resolved_pool_id: CompactString::const_new("p1"),
            model: CompactString::const_new("gpt-5.4"),
            model_group: None,
            input_audio: false,
            model_family: ModelFamily::Openai,
            settings_family: ModelFamily::Openai,
            quota_group: None,
            provider: Provider::Openai,
            node_key: node_key.clone(),
            node_type: NodeType::CodexVm,
            node_id: CompactString::const_new("auth_loop_1"),
            session_key: ScopedSessionKey::new("p1", ModelFamily::Openai, "s1"),
            raw_session_id: None,
            session_id_source: None,
            ancestors: None,
            parent_session_key: None,
            machine_id: None,
            daily_account_key: None,
            daily_image_account_key: None,
            account_key: None,
            is_ephemeral_probe: false,
            is_probe_one: false,
            stood_in: false,
            preserve_machine_home: false,
            keep_session_pin: false,
            prior_node_key: None,
            prior_generation: 0,
            parent_node_key: None,
            reset_generation: 0,
            target_generation: 0,
            committed: false,
            strict_session_overflow: false,
            gate_hold: None,
            created_at_ms: 1_000,
            expires_at_ms: 10_000,
        };
        let nodes = DashMap::new();
        let node = Arc::new(NodeRuntimeState::default());
        nodes.insert(node_key.clone(), Arc::clone(&node));
        let poison_tracker = DashMap::new();
        let provider_last_healthy = DashMap::new();
        let sink_counter = AtomicU64::new(0);
        let delta_ring = DirtyDeltaRing::new();
        let events = EventRingBuffer::new("ep1");
        let auth_failure = FailureReport {
            http_status: 401,
            error_class: ErrorClass::AuthError,
            error_signature: Some("oauth_refresh_required".to_owned()),
            ..Default::default()
        };

        for step in 1..=2u32 {
            apply_failure(
                &lease,
                &auth_failure,
                None,
                &nodes,
                &poison_tracker,
                &provider_last_healthy,
                &sink_counter,
                &delta_ring,
                &events,
                10_000 + u64::from(step) * 100_000,
            );
            let st = node.inner.lock();
            assert_eq!(st.consecutive_auth_failures, step);
            assert!(st.schedulable);
            assert!(!st.dataplane_locked_unschedulable);
        }

        let _ = record_healthy_recovery(
            &Default::default(),
            &node_key,
            &lease.model,
            None,
            false,
            None,
            Some(&lease.lease_id),
            &node,
            &delta_ring,
            300_000,
        );
        assert_eq!(node.inner.lock().consecutive_auth_failures, 0);

        for step in 1..=CONSECUTIVE_AUTH_ERROR_LOCK_THRESHOLD {
            apply_failure(
                &lease,
                &auth_failure,
                None,
                &nodes,
                &poison_tracker,
                &provider_last_healthy,
                &sink_counter,
                &delta_ring,
                &events,
                400_000 + u64::from(step) * 100_000,
            );
        }
        let st = node.inner.lock();
        assert!(!st.schedulable);
        assert!(st.dataplane_locked_unschedulable);
        assert_eq!(st.unschedulable_reason.as_deref(), Some("auth_dead"));
        assert_eq!(
            st.consecutive_auth_failures,
            CONSECUTIVE_AUTH_ERROR_LOCK_THRESHOLD
        );
    }

    #[test]
    fn infers_kernel_busy_from_503_signature_or_message() {
        for (signature, message, status, expected) in [
            (
                Some("worker: runtime_queue_full"),
                None,
                503,
                ErrorClass::KernelBusy,
            ),
            (
                None,
                Some("kernel: RUNTIME_QUEUE_FULL"),
                503,
                ErrorClass::KernelBusy,
            ),
            (
                Some("slot_busy"),
                Some("runtime queue is full"),
                503,
                ErrorClass::KernelBusy,
            ),
            (Some("provider_error"), None, 503, ErrorClass::Server5xx),
            (
                Some("runtime_queue_timeout"),
                None,
                504,
                ErrorClass::Timeout,
            ),
            (Some("runtime_queue_full"), None, 504, ErrorClass::Timeout),
        ] {
            let failure = FailureReport {
                http_status: status,
                error_signature: signature.map(str::to_owned),
                error_message: message.map(str::to_owned),
                ..Default::default()
            };
            assert_eq!(infer_error_class(&failure), expected);
        }
    }

    #[test]
    fn codex_account_model_unsupported_400_cools_only_that_model() {
        let mk_lease = |node_key: &CompactString, node_type: NodeType| ActiveLease {
            lifecycle: Default::default(),
            unverified_parent: false,
            codex_grant: Default::default(),
            image_scope: None,
            lease_id: CompactString::const_new("lease_1"),
            request_id: CompactString::const_new("req_model_unsupported"),
            attempt_no: 1,
            controller_epoch: CompactString::const_new("ep1"),
            origin_pool_id: CompactString::const_new("p1"),
            resolved_pool_id: CompactString::const_new("p1"),
            model: CompactString::const_new("gpt-6.2-sol"),
            model_group: None,
            input_audio: false,
            model_family: ModelFamily::Openai,
            settings_family: ModelFamily::Openai,
            quota_group: None,
            provider: Provider::Openai,
            node_key: node_key.clone(),
            node_type,
            node_id: CompactString::const_new("n1"),
            session_key: ScopedSessionKey::new("p1", ModelFamily::Openai, "s1"),
            raw_session_id: None,
            session_id_source: None,
            ancestors: None,
            parent_session_key: None,
            machine_id: None,
            daily_account_key: None,
            daily_image_account_key: None,
            account_key: None,
            is_ephemeral_probe: false,
            is_probe_one: false,
            stood_in: false,
            preserve_machine_home: false,
            keep_session_pin: false,
            prior_node_key: None,
            prior_generation: 0,
            parent_node_key: None,
            reset_generation: 0,
            target_generation: 0,
            committed: false,
            strict_session_overflow: false,
            gate_hold: None,
            created_at_ms: 1_000,
            expires_at_ms: 10_000,
        };
        let nodes = DashMap::new();
        let codex_key = CompactString::const_new("codex_vm:n1");
        let codex_node = Arc::new(NodeRuntimeState::default());
        nodes.insert(codex_key.clone(), Arc::clone(&codex_node));
        let wrapped_key = CompactString::const_new("codex_vm:n2");
        let wrapped_node = Arc::new(NodeRuntimeState::default());
        nodes.insert(wrapped_key.clone(), Arc::clone(&wrapped_node));
        let claude_key = CompactString::const_new("claude_vm:n3");
        let claude_node = Arc::new(NodeRuntimeState::default());
        nodes.insert(claude_key.clone(), Arc::clone(&claude_node));
        let generic_key = CompactString::const_new("codex_vm:n4");
        let generic_node = Arc::new(NodeRuntimeState::default());
        nodes.insert(generic_key.clone(), Arc::clone(&generic_node));
        let poison_tracker = DashMap::new();
        let provider_last_healthy = DashMap::new();
        let sink_counter = AtomicU64::new(0);
        let delta_ring = DirtyDeltaRing::new();
        let events = EventRingBuffer::new("ep1");

        // Wire shape 1: the upstream JSON error, already reduced to `error.message`.
        let unsupported = FailureReport {
            http_status: 400,
            error_class: ErrorClass::Client4xx,
            error_signature: Some(ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE.to_owned()),
            error_message: Some(
                "The 'gpt-6.2-sol' model is not supported when using Codex with a ChatGPT account."
                    .to_owned(),
            ),
            ..Default::default()
        };
        // Wire shape 2: the same condition wrapped by the slot kernel.
        let wrapped = FailureReport {
            http_status: 400,
            error_class: ErrorClass::Client4xx,
            error_signature: Some("upstream_400".to_owned()),
            error_message: Some(
                "upstream status 400: {\"detail\":\"The 'gpt-6.2-sol' model is not supported when using Codex with a ChatGPT account.\",\"error\":{\"type\":\"invalid_request_error\"}}"
                    .to_owned(),
            ),
            ..Default::default()
        };
        let generic = FailureReport {
            http_status: 400,
            error_class: ErrorClass::Client4xx,
            error_signature: Some("upstream_400".to_owned()),
            error_message: Some("messages: field required".to_owned()),
            ..Default::default()
        };

        assert!(!is_request_scoped_failure(NodeType::CodexVm, &unsupported));
        assert!(!is_request_scoped_failure(NodeType::CodexVm, &wrapped));
        assert!(is_request_scoped_failure(NodeType::CodexVm, &generic));
        // The wording is Codex-specific: a Claude node stays request-scoped.
        assert!(is_request_scoped_failure(NodeType::ClaudeVm, &unsupported));

        for (node_key, node, failure) in [
            (&codex_key, &codex_node, &unsupported),
            (&wrapped_key, &wrapped_node, &wrapped),
        ] {
            assert_eq!(
                apply_failure(
                    &mk_lease(node_key, NodeType::CodexVm),
                    failure,
                    None,
                    &nodes,
                    &poison_tracker,
                    &provider_last_healthy,
                    &sink_counter,
                    &delta_ring,
                    &events,
                    5_000,
                ),
                FailureVerdict::Recorded
            );
            let st = node.inner.lock();
            let mc = st
                .model_cooldowns
                .get("gpt-6.2-sol")
                .expect("signature 400 must cool the requested model on the node");
            assert_eq!(mc.until_ms, 5_000 + MODEL_COOLDOWN_LADDER_MS[0]);
            assert_eq!(mc.reason.as_str(), ACCOUNT_MODEL_UNSUPPORTED_SIGNATURE);
            assert_eq!(st.node_cooldown_until_ms, 0);
            assert_eq!(st.consecutive_failures, 0);
            assert_eq!(st.sink_seq, 0);
        }

        // A generic 400 and the Codex wording on a non-Codex node stay request-scoped.
        for (node_key, node, node_type, failure) in [
            (&generic_key, &generic_node, NodeType::CodexVm, &generic),
            (&claude_key, &claude_node, NodeType::ClaudeVm, &unsupported),
        ] {
            assert_eq!(
                apply_failure(
                    &mk_lease(node_key, node_type),
                    failure,
                    None,
                    &nodes,
                    &poison_tracker,
                    &provider_last_healthy,
                    &sink_counter,
                    &delta_ring,
                    &events,
                    6_000,
                ),
                FailureVerdict::Recorded
            );
            let st = node.inner.lock();
            assert!(st.model_cooldowns.is_empty());
            assert_eq!(st.node_cooldown_until_ms, 0);
            assert_eq!(st.consecutive_failures, 0);
            assert_eq!(st.sink_seq, 0);
        }

        // A second hit after the first cooldown expired backs off to the next ladder step.
        let later = 5_000 + MODEL_COOLDOWN_LADDER_MS[0] + 1;
        assert_eq!(
            apply_failure(
                &mk_lease(&codex_key, NodeType::CodexVm),
                &unsupported,
                None,
                &nodes,
                &poison_tracker,
                &provider_last_healthy,
                &sink_counter,
                &delta_ring,
                &events,
                later,
            ),
            FailureVerdict::Recorded
        );
        {
            let st = codex_node.inner.lock();
            let mc = st
                .model_cooldowns
                .get("gpt-6.2-sol")
                .expect("second signature 400 must extend the model cooldown");
            assert_eq!(mc.until_ms, later + MODEL_COOLDOWN_LADDER_MS[1]);
            assert_eq!(mc.ladder_step, 2);
        }
    }

    #[test]
    fn forced_release_before_commit_recovery_never_leaks_committed_in_flight() {
        let rt = NodeRuntimeState::default();
        let delta_ring = DirtyDeltaRing::new();
        let node_key = CompactString::const_new("gemini_env:g1");
        let model = CompactString::const_new("gemini-2.5-pro");
        let lid = CompactString::const_new("ls_race_1");

        // 1. Reserve inserts into `live_leases`
        {
            let mut st = rt.inner.lock();
            st.in_flight = 1;
            st.live_leases.insert(lid.clone());
        }

        // 2. Forced interleaving: concurrent release/reaper runs `decrement_node_slot` FIRST
        //    (after `leases.get_mut` set `entry.committed = true`, before `record_healthy_recovery` locks `st`)
        {
            let mut st = rt.inner.lock();
            st.in_flight = st.in_flight.saturating_sub(1);
            st.live_leases.remove(&lid);
            st.committed_leases.remove(&lid);
        }

        // 3. Delayed `commit` thread now enters `record_healthy_recovery(..., Some(&lid), ...)`
        let _ = record_healthy_recovery(
            &Default::default(),
            &node_key,
            &model,
            None,
            false,
            Some(&lid),
            None,
            &rt,
            &delta_ring,
            1_000,
        );

        let st = rt.inner.lock();
        assert!(!st.has_committed_in_flight());
        assert!(st.committed_leases.is_empty());
    }

    #[test]
    fn poison_tracker_requires_distinct_exit_id_when_present_and_preserves_none_behavior() {
        let make_lease = |node_id: &str, req_id: &str| ActiveLease {
            lifecycle: Default::default(),
            unverified_parent: false,
            codex_grant: Default::default(),
            image_scope: None,
            lease_id: CompactString::from(format!("ls_{node_id}_{req_id}")),
            request_id: CompactString::from(req_id),
            attempt_no: 1,
            controller_epoch: CompactString::const_new("ep1"),
            origin_pool_id: CompactString::const_new("pool_1"),
            resolved_pool_id: CompactString::const_new("pool_1"),
            node_key: CompactString::from(format!("claude_vm:{node_id}")),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(node_id),
            provider: Provider::Anthropic,
            model: CompactString::const_new("claude-sonnet-4"),
            model_group: None,
            input_audio: false,
            model_family: ModelFamily::Claude,
            settings_family: ModelFamily::Claude,
            quota_group: None,
            session_key: ScopedSessionKey::new("pool_1", ModelFamily::Claude, "sess_1"),
            raw_session_id: None,
            session_id_source: None,
            ancestors: None,
            parent_session_key: None,
            machine_id: None,
            daily_account_key: None,
            daily_image_account_key: None,
            account_key: None,
            is_ephemeral_probe: false,
            is_probe_one: false,
            stood_in: false,
            preserve_machine_home: false,
            keep_session_pin: false,
            prior_node_key: None,
            prior_generation: 0,
            parent_node_key: None,
            reset_generation: 0,
            target_generation: 0,
            committed: false,
            strict_session_overflow: false,
            gate_hold: None,
            created_at_ms: 1_000,
            expires_at_ms: 10_000,
        };
        let setup = || {
            let nodes = DashMap::new();
            for id in ["vm1", "vm2", "vm3"] {
                nodes.insert(
                    CompactString::from(format!("claude_vm:{id}")),
                    Arc::new(NodeRuntimeState::default()),
                );
            }
            let poison_tracker = DashMap::new();
            let provider_last_healthy = DashMap::new();
            mark_provider_healthy(&provider_last_healthy, Provider::Anthropic, 1_000);
            (
                nodes,
                poison_tracker,
                provider_last_healthy,
                AtomicU64::new(0),
                DirtyDeltaRing::new(),
                EventRingBuffer::new("ep1"),
            )
        };
        let fail_with_exit = |exit_id: Option<&str>| FailureReport {
            http_status: 403,
            error_class: ErrorClass::Transport,
            error_signature: Some("proxy_edge_403".to_owned()),
            exit_id: exit_id.map(str::to_owned),
            ..Default::default()
        };

        // 1. Same exit_id across 2 distinct nodes must NOT trigger PoisonAbort;
        //    a 3rd node on a distinct exit_id DOES trigger and rolls back all 3.
        let (nodes, pt, plh, sink, delta, events) = setup();
        assert_eq!(
            apply_failure(
                &make_lease("vm1", "r_shared"),
                &fail_with_exit(Some("px-shared")),
                None,
                &nodes,
                &pt,
                &plh,
                &sink,
                &delta,
                &events,
                1_001
            ),
            FailureVerdict::Recorded
        );
        assert_eq!(
            apply_failure(
                &make_lease("vm2", "r_shared"),
                &fail_with_exit(Some("px-shared")),
                None,
                &nodes,
                &pt,
                &plh,
                &sink,
                &delta,
                &events,
                1_002
            ),
            FailureVerdict::Recorded,
            "co-located slots sharing one exit_id must not trigger PoisonAbort"
        );
        assert!(matches!(
            apply_failure(
                &make_lease("vm3", "r_shared"),
                &fail_with_exit(Some("px-other")),
                None,
                &nodes,
                &pt,
                &plh,
                &sink,
                &delta,
                &events,
                1_003
            ),
            FailureVerdict::PoisonAbort(_)
        ));
        for id in ["vm1", "vm2", "vm3"] {
            let key = format!("claude_vm:{id}");
            let rt = nodes.get(key.as_str()).unwrap();
            let st = rt.inner.lock();
            assert_eq!(st.consecutive_failures, 0, "{id} should be rolled back");
        }

        // 2. None exit_id on both nodes preserves original >=2 distinct node_key behavior.
        let (nodes, pt, plh, sink, delta, events) = setup();
        assert_eq!(
            apply_failure(
                &make_lease("vm1", "r_none"),
                &fail_with_exit(None),
                None,
                &nodes,
                &pt,
                &plh,
                &sink,
                &delta,
                &events,
                1_001
            ),
            FailureVerdict::Recorded
        );
        assert!(matches!(
            apply_failure(
                &make_lease("vm2", "r_none"),
                &fail_with_exit(None),
                None,
                &nodes,
                &pt,
                &plh,
                &sink,
                &delta,
                &events,
                1_002
            ),
            FailureVerdict::PoisonAbort(_)
        ));

        // 3. Mixed Some + None does not falsely assume exit independence.
        let (nodes, pt, plh, sink, delta, events) = setup();
        assert_eq!(
            apply_failure(
                &make_lease("vm1", "r_mix"),
                &fail_with_exit(Some("px-a")),
                None,
                &nodes,
                &pt,
                &plh,
                &sink,
                &delta,
                &events,
                1_001
            ),
            FailureVerdict::Recorded
        );
        assert_eq!(
            apply_failure(
                &make_lease("vm2", "r_mix"),
                &fail_with_exit(None),
                None,
                &nodes,
                &pt,
                &plh,
                &sink,
                &delta,
                &events,
                1_002
            ),
            FailureVerdict::Recorded
        );
    }

    #[test]
    fn timeout_respects_quota_group_scope_rolls_back_on_poison_and_preserves_longer_node_cooldown()
    {
        let nodes: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();
        let pt: DashMap<RequestId, PoisonWindow> = DashMap::new();
        let plh: DashMap<Provider, AtomicU64> = DashMap::new();
        let sink = AtomicU64::new(0);
        let delta = DirtyDeltaRing::new();
        let events = EventRingBuffer::new("ep1");
        mark_provider_healthy(&plh, Provider::Google, 1_000);

        let nk1 = CompactString::const_new("gemini_env:g1");
        let nk2 = CompactString::const_new("gemini_env:g2");
        nodes.insert(nk1.clone(), Arc::new(NodeRuntimeState::default()));
        nodes.insert(nk2.clone(), Arc::new(NodeRuntimeState::default()));

        // Seed an expired poison window to confirm TTL eviction.
        pt.insert(
            CompactString::const_new("stale_req"),
            PoisonWindow {
                signature: "stale".to_owned(),
                hits: Vec::new(),
                expires_at_ms: 999,
            },
        );

        let make_gemini_lease = |id: &str, nk: &NodeKey| ActiveLease {
            lifecycle: Default::default(),
            unverified_parent: false,
            codex_grant: Default::default(),
            image_scope: None,
            lease_id: CompactString::from(format!("l_{id}")),
            request_id: CompactString::const_new("req_gem_timeout_poison"),
            attempt_no: 1,
            controller_epoch: CompactString::const_new("ep1"),
            origin_pool_id: CompactString::const_new("p1"),
            resolved_pool_id: CompactString::const_new("p1"),
            model: CompactString::const_new("gemini-2.5-pro"),
            model_group: None,
            input_audio: false,
            model_family: ModelFamily::Gemini,
            settings_family: ModelFamily::Gemini,
            quota_group: Some(CompactString::const_new("pro")),
            provider: Provider::Google,
            node_key: nk.clone(),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::from(id),
            session_key: ScopedSessionKey::new("p1", ModelFamily::Gemini, "s1"),
            raw_session_id: None,
            session_id_source: None,
            ancestors: None,
            parent_session_key: None,
            machine_id: None,
            daily_account_key: None,
            daily_image_account_key: None,
            account_key: None,
            is_ephemeral_probe: false,
            is_probe_one: false,
            stood_in: false,
            preserve_machine_home: false,
            keep_session_pin: false,
            prior_node_key: None,
            prior_generation: 0,
            parent_node_key: None,
            reset_generation: 0,
            target_generation: 0,
            committed: false,
            strict_session_overflow: false,
            gate_hold: None,
            created_at_ms: 1_000,
            expires_at_ms: 60_000,
        };

        let timeout_fail = FailureReport {
            http_status: 504,
            error_class: ErrorClass::Timeout,
            error_signature: Some("gateway_timeout".to_owned()),
            error_message: Some("upstream gateway timed out".to_owned()),
            ..Default::default()
        };

        assert_eq!(
            apply_failure(
                &make_gemini_lease("g1", &nk1),
                &timeout_fail,
                None,
                &nodes,
                &pt,
                &plh,
                &sink,
                &delta,
                &events,
                1_010,
            ),
            FailureVerdict::Recorded
        );
        assert!(
            !pt.contains_key("stale_req"),
            "expired poison window must be evicted"
        );
        {
            let rt1 = nodes.get(&nk1).unwrap();
            let st1 = rt1.inner.lock();
            assert!(st1.model_cooldowns.contains_key("group:pro"));
            assert!(!st1.model_cooldowns.contains_key("gemini-2.5-pro"));
        }

        // Second healthy Gemini node hits identical 504 -> PoisonAbort rolls back `group:pro` cleanly
        // and evicts the completed poison window.
        assert!(matches!(
            apply_failure(
                &make_gemini_lease("g2", &nk2),
                &timeout_fail,
                None,
                &nodes,
                &pt,
                &plh,
                &sink,
                &delta,
                &events,
                1_020,
            ),
            FailureVerdict::PoisonAbort(_)
        ));
        assert!(pt.is_empty(), "aborted poison window must be removed");
        for nk in [&nk1, &nk2] {
            let rt = nodes.get(nk).unwrap();
            let st = rt.inner.lock();
            assert!(
                st.model_cooldowns.is_empty(),
                "orphaned model cooldown left on {nk}"
            );
            assert_eq!(st.consecutive_failures, 0);
        }

        // Escalated pre-commit timeout (>=3 failures) must never shorten an active longer node cooldown.
        {
            let rt1 = nodes.get(&nk1).unwrap();
            let mut st = rt1.inner.lock();
            st.consecutive_failures = 2;
            st.node_cooldown_until_ms = 500_000;
            st.node_cooldown_reason = Some(CompactString::const_new("auth_error"));
        }
        let short_timeout = FailureReport {
            retry_after_sec: Some(5),
            ..timeout_fail
        };
        let mut escalated_lease = make_gemini_lease("g1", &nk1);
        escalated_lease.request_id = CompactString::const_new("req_escalated");
        apply_failure(
            &escalated_lease,
            &short_timeout,
            None,
            &nodes,
            &pt,
            &plh,
            &sink,
            &delta,
            &events,
            2_000,
        );
        let rt1 = nodes.get(&nk1).unwrap();
        let st1 = rt1.inner.lock();
        assert_eq!(st1.node_cooldown_until_ms, 500_000);
        assert_eq!(st1.node_cooldown_reason.as_deref(), Some("auth_error"));
    }

    #[test]
    fn out_of_range_hydrated_ladder_step_never_panics_and_overloaded_529_honors_scopes() {
        let node_key = CompactString::const_new("gemini_env:g_step");
        let mut lease = ActiveLease {
            lifecycle: Default::default(),
            unverified_parent: false,
            codex_grant: Default::default(),
            image_scope: None,
            lease_id: CompactString::const_new("lease_step"),
            request_id: CompactString::const_new("req_step"),
            attempt_no: 1,
            controller_epoch: CompactString::const_new("ep1"),
            origin_pool_id: CompactString::const_new("p1"),
            resolved_pool_id: CompactString::const_new("p1"),
            model: CompactString::const_new("gemini-4-carbon"),
            model_group: Some(CompactString::const_new("carbon_group")),
            input_audio: false,
            model_family: ModelFamily::Gemini,
            settings_family: ModelFamily::Gemini,
            quota_group: Some(CompactString::const_new("pro")),
            provider: Provider::Google,
            node_key: node_key.clone(),
            node_type: NodeType::GeminiEnv,
            node_id: CompactString::const_new("g_step"),
            session_key: ScopedSessionKey::new("p1", ModelFamily::Gemini, "s1"),
            raw_session_id: None,
            session_id_source: None,
            ancestors: None,
            parent_session_key: None,
            machine_id: None,
            daily_account_key: None,
            daily_image_account_key: None,
            account_key: None,
            is_ephemeral_probe: false,
            is_probe_one: false,
            stood_in: false,
            preserve_machine_home: false,
            keep_session_pin: false,
            prior_node_key: None,
            prior_generation: 0,
            parent_node_key: None,
            reset_generation: 0,
            target_generation: 0,
            committed: false,
            strict_session_overflow: false,
            gate_hold: None,
            created_at_ms: 1_000,
            expires_at_ms: 10_000,
        };
        let nodes = DashMap::new();
        let node = Arc::new(NodeRuntimeState::default());
        nodes.insert(node_key.clone(), Arc::clone(&node));
        let pt = DashMap::new();
        let plh = DashMap::new();
        let sink = AtomicU64::new(0);
        let delta = DirtyDeltaRing::new();
        let events = EventRingBuffer::new("ep1");

        // Seed out-of-range hydrated ladder steps (>= 5) across node, model, and model_group entries.
        for probe in [false, true] {
            lease.is_probe_one = probe;
            {
                let mut st = node.inner.lock();
                st.node_cooldown_step = 99;
                st.consecutive_failures = 5;
                st.model_cooldowns.insert(
                    CompactString::const_new("quota_group:pro"),
                    ModelCooldownEntry {
                        until_ms: 500,
                        reason: CompactString::const_new("overloaded_529"),
                        ladder_step: 99,
                    },
                );
                st.model_group_cooldowns.insert(
                    CompactString::const_new("carbon_group"),
                    ModelCooldownEntry {
                        until_ms: 500,
                        reason: CompactString::const_new("quota_exhausted"),
                        ladder_step: 99,
                    },
                );
            }

            for class in [
                ErrorClass::Overloaded529,
                ErrorClass::QuotaExhausted,
                ErrorClass::AuthError,
                ErrorClass::Timeout,
                ErrorClass::Server5xx,
            ] {
                let fail = FailureReport {
                    http_status: match class {
                        ErrorClass::Overloaded529 => 529,
                        ErrorClass::QuotaExhausted => 429,
                        ErrorClass::AuthError => 401,
                        ErrorClass::Timeout => 504,
                        _ => 502,
                    },
                    error_class: class,
                    ..Default::default()
                };
                assert_eq!(
                    apply_failure(
                        &lease, &fail, None, &nodes, &pt, &plh, &sink, &delta, &events, 1_000,
                    ),
                    FailureVerdict::Recorded
                );
            }
        }

        // Overloaded529 on GeminiEnv scopes to `quota_group:pro` (not bare `lease.model`) and
        // `cooldown_scope: Some("*")` scopes to node-level cooldown while preserving `quota_exhausted`.
        {
            let st = node.inner.lock();
            assert!(st.model_cooldowns.contains_key("quota_group:pro"));
            assert!(!st.model_cooldowns.contains_key("gemini-4-carbon"));
        }

        // `record_healthy_recovery` clears probed/expired `model_group_cooldowns` and records penalty delete.
        {
            let mut st = node.inner.lock();
            st.model_group_cooldowns.insert(
                CompactString::const_new("pro"),
                ModelCooldownEntry {
                    until_ms: 99_000,
                    reason: CompactString::const_new("quota_exhausted"),
                    ladder_step: 1,
                },
            );
        }
        let cleared = record_healthy_recovery(
            &Default::default(),
            &node_key,
            &lease.model,
            Some("pro"),
            true,
            None,
            None,
            &node,
            &delta,
            2_000,
        );
        assert!(cleared);
        assert!(!node.inner.lock().model_group_cooldowns.contains_key("pro"));

        // `unrest_node` drains `model_group_cooldowns` and emits penalty_delete for the group scope.
        {
            let mut st = node.inner.lock();
            st.model_group_cooldowns.insert(
                CompactString::const_new("grp_unrest"),
                ModelCooldownEntry {
                    until_ms: 88_000,
                    reason: CompactString::const_new("quota_exhausted"),
                    ladder_step: 1,
                },
            );
        }
        let prev = delta.drain(1024, None, false);
        if prev.batch_id.is_some() {
            let _ = delta.drain(0, prev.batch_id, true);
        }
        let unrest = unrest_node(&nodes, &delta, &events, &node_key, None, false);
        assert!(unrest.cleared_cooldowns >= 1);
        let drained = delta.drain(128, None, false);
        assert!(
            drained
                .penalty_deletes
                .iter()
                .any(|d| d.node_key == node_key && d.model_scope == "grp_unrest"),
            "expected penalty delete for model_group_cooldowns key, got {:?}",
            drained.penalty_deletes
        );
    }

    #[test]
    fn api_endpoint_429_retry_after_cools_down_and_recovers_after_expiry() {
        let node_key = CompactString::const_new("api_endpoint:anth-097");
        let lease = ActiveLease {
            lifecycle: Default::default(),
            unverified_parent: false,
            codex_grant: Default::default(),
            image_scope: None,
            lease_id: CompactString::const_new("lease_api_429"),
            request_id: CompactString::const_new("req_api_429"),
            attempt_no: 1,
            controller_epoch: CompactString::const_new("ep1"),
            origin_pool_id: CompactString::const_new("pool_anth"),
            resolved_pool_id: CompactString::const_new("pool_anth"),
            model: CompactString::const_new("claude-sonnet-4-6"),
            model_group: None,
            input_audio: false,
            model_family: ModelFamily::Claude,
            settings_family: ModelFamily::Claude,
            quota_group: None,
            provider: Provider::Anthropic,
            node_key: node_key.clone(),
            node_type: NodeType::ApiEndpoint,
            node_id: CompactString::const_new("anth-097"),
            session_key: ScopedSessionKey::new("pool_anth", ModelFamily::Claude, "s1"),
            raw_session_id: None,
            session_id_source: None,
            ancestors: None,
            parent_session_key: None,
            machine_id: None,
            daily_account_key: None,
            daily_image_account_key: None,
            account_key: None,
            is_ephemeral_probe: false,
            is_probe_one: false,
            stood_in: false,
            preserve_machine_home: false,
            keep_session_pin: false,
            prior_node_key: None,
            prior_generation: 0,
            parent_node_key: None,
            reset_generation: 0,
            target_generation: 0,
            committed: false,
            strict_session_overflow: false,
            gate_hold: None,
            created_at_ms: 10_000,
            expires_at_ms: 20_000,
        };
        let nodes = DashMap::new();
        let node = Arc::new(NodeRuntimeState::default());
        nodes.insert(node_key.clone(), Arc::clone(&node));
        let poison_tracker = DashMap::new();
        let provider_last_healthy = DashMap::new();
        let sink_counter = AtomicU64::new(0);
        let delta_ring = DirtyDeltaRing::new();
        let events = EventRingBuffer::new("ep1");

        let failure = FailureReport {
            http_status: 429,
            error_class: ErrorClass::RateLimit429,
            retry_after_sec: Some(2),
            ..Default::default()
        };

        assert_eq!(
            apply_failure(
                &lease,
                &failure,
                None,
                &nodes,
                &poison_tracker,
                &provider_last_healthy,
                &sink_counter,
                &delta_ring,
                &events,
                10_000,
            ),
            FailureVerdict::Recorded
        );

        {
            let st = node.inner.lock();
            assert_eq!(
                st.sink_seq, 0,
                "timed cooldown must not permanently sink ApiEndpoint"
            );
            assert!(!st.sink_is_rate_limit);
            let mc = st
                .model_cooldowns
                .get("claude-sonnet-4-6")
                .expect("ApiEndpoint 429 Retry-After: 2 must stamp timed cooldown");
            assert_eq!(mc.until_ms, 12_000);
            assert_eq!(mc.reason.as_str(), "rate_limit_429");
        }

        // Verify Stage 0 admission behavior: during cooldown (t=11_000) anth-097 is in
        // `restricted_band = 2` and excluded; after Retry-After expires (t=12_500) it recovers
        // directly to `restricted_band = 0` and is re-admitted alongside anth-098.
        let mk_node = |id: &str| scheduler_proto::BackendNodeConfig {
            node_key: CompactString::from(format!("api_endpoint:{id}")),
            node_type: NodeType::ApiEndpoint,
            node_id: CompactString::from(id),
            provider: Provider::Anthropic,
            protocol: Some(CompactString::const_new("anthropic")),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: scheduler_proto::WeightTierMode::Manual,
            weight_tier: 5,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: scheduler_proto::NodeCapacityConfig::default(),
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
        };
        let n97 = mk_node("anth-097");
        let n98 = mk_node("anth-098");
        let pool = scheduler_proto::PoolConfig {
            id: CompactString::const_new("pool_anth"),
            members: vec![
                scheduler_proto::PoolMemberConfig {
                    node_key: n97.node_key.clone(),
                    node_type: NodeType::ApiEndpoint,
                    node_id: n97.node_id.clone(),
                    enabled: true,
                    member_role: scheduler_proto::MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 0,
                },
                scheduler_proto::PoolMemberConfig {
                    node_key: n98.node_key.clone(),
                    node_type: NodeType::ApiEndpoint,
                    node_id: n98.node_id.clone(),
                    enabled: true,
                    member_role: scheduler_proto::MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                },
            ],
            ..Default::default()
        };
        let snap = IndexedSnapshot::from_config(scheduler_proto::ConfigSnapshot {
            config_version: 1,
            pools: vec![pool],
            nodes: vec![n97.clone(), n98.clone()],
            ..Default::default()
        });
        let acq_req = scheduler_proto::AcquireRequest {
            request_id: CompactString::const_new("req_check"),
            attempt_no: 1,
            controller_epoch: CompactString::const_new("ep1"),
            min_config_version: 0,
            origin_pool_id: CompactString::const_new("pool_anth"),
            jev_downgrade_pool_id: None,
            api_key_scope: Default::default(),
            model: CompactString::const_new("claude-sonnet-4-6"),
            model_family: ModelFamily::Claude,
            protocol: CompactString::const_new("anthropic"),
            machine_id: None,
            session_id: CompactString::const_new("s_check"),
            raw_session_id: None,
            legacy_session_id: None,
            session_id_source: None,
            parent_session_id: None,
            is_ephemeral_probe: false,
            no_queue: false,
            is_admin_diagnostic: false,
            pin_node_key: None,
            exclude_nodes: vec![],
            keep_pin_on_model_gate: false,
            model_gated_node_keys: vec![],
            skip_session_gate: false,
            session_affinity_first: true,
            continuing_node_keys: vec![],
            quota_group: None,
            is_large_cold: false,
            estimated_uncached_tokens: None,
            is_fable_model: false,
            model_group: None,
            bypass_model_group_quota: false,
            ..Default::default()
        };

        let (cls_during, _) = crate::admission::classify_node(
            &snap,
            &snap.raw.pools[0],
            &snap.raw.pools[0].members[0],
            &n97,
            Some(&node),
            Some(&acq_req),
            false,
            false,
            false,
            None,
            None,
            None,
            11_000,
        );
        assert_eq!(cls_during.restricted_band, 2);
        assert!(!cls_during.dispatchable_now);
        let (adm_during, excl_during) =
            crate::admission::filter_members(&snap, &snap.raw.pools[0], &acq_req, &nodes, 11_000);
        assert_eq!(adm_during.len(), 1);
        assert_eq!(adm_during[0].node_key, "api_endpoint:anth-098");
        assert!(excl_during.iter().any(|e| {
            e.node == "api_endpoint:anth-097"
                && e.reason == scheduler_proto::ExcludeReason::ModelCooldown
        }));

        let (cls_after, _) = crate::admission::classify_node(
            &snap,
            &snap.raw.pools[0],
            &snap.raw.pools[0].members[0],
            &n97,
            Some(&node),
            Some(&acq_req),
            false,
            false,
            false,
            None,
            None,
            None,
            12_500,
        );
        assert_eq!(cls_after.restricted_band, 0);
        assert!(cls_after.dispatchable_now);
        let (adm_after, _) =
            crate::admission::filter_members(&snap, &snap.raw.pools[0], &acq_req, &nodes, 12_500);
        assert_eq!(adm_after.len(), 2);
        let cand97 = adm_after
            .iter()
            .find(|c| c.node_key == "api_endpoint:anth-097")
            .expect("anth-097 must recover into admitted candidates");
        assert_eq!(cand97.restricted_band, 0);

        // Single-key ApiEndpoint sub-key telemetry (`schedulable=false, no_ready_api_key + all_api_keys_cooling`)
        // must remain Restricted (not permanent Offline), recover at expiry (t=16_500), and clear
        // `schedulable=false` cleanly on `record_healthy_recovery`.
        {
            let mut st = node.inner.lock();
            st.apply_telemetry(&scheduler_proto::NodeTelemetryUpdate {
                node_key: node_key.clone(),
                schedulable: Some(false),
                unschedulable_reason: Some(Some(CompactString::const_new("no_ready_api_key"))),
                temp_unschedulable_until_ms: Some(Some(16_000)),
                temp_unschedulable_reason: Some(Some(CompactString::const_new(
                    "all_api_keys_cooling",
                ))),
                ..Default::default()
            });
            st.sync_fast(&node.fast);
        }
        let (cls_sub_cool, _) = crate::admission::classify_node(
            &snap,
            &snap.raw.pools[0],
            &snap.raw.pools[0].members[0],
            &n97,
            Some(&node),
            Some(&acq_req),
            false,
            false,
            false,
            None,
            None,
            None,
            15_000,
        );
        assert_eq!(
            cls_sub_cool.availability_state,
            scheduler_proto::PoolAvailabilityState::Available
        );
        assert_eq!(cls_sub_cool.restricted_band, 2);
        assert!(!cls_sub_cool.dispatchable_now);

        let (adm_sub_after, _) =
            crate::admission::filter_members(&snap, &snap.raw.pools[0], &acq_req, &nodes, 16_500);
        assert!(
            adm_sub_after
                .iter()
                .any(|c| c.node_key == "api_endpoint:anth-097" && c.restricted_band == 0),
            "single-key ApiEndpoint must immediately recover once all_api_keys_cooling expires"
        );
        assert!(record_healthy_recovery(
            &Default::default(),
            &node_key,
            &lease.model,
            None,
            false,
            None,
            None,
            &node,
            &delta_ring,
            16_500,
        ));
        assert!(node.inner.lock().schedulable);
        assert_eq!(node.inner.lock().unschedulable_reason, None);
    }

    #[test]
    fn infer_error_class_503_keeps_generic_non_gemini_messages_as_server_5xx() {
        let gem_sig = infer_error_class(&FailureReport {
            http_status: 503,
            error_class: ErrorClass::Unknown,
            error_signature: Some("gemini_upstream_unavailable".to_owned()),
            error_message: Some("upstream unavailable".to_owned()),
            ..Default::default()
        });
        assert_eq!(gem_sig, ErrorClass::Overloaded529);

        for msg in [
            "Service temporarily unavailable",
            "This service is experiencing high demand",
        ] {
            let generic = infer_error_class(&FailureReport {
                http_status: 503,
                error_class: ErrorClass::Unknown,
                error_signature: None,
                error_message: Some(msg.to_owned()),
                ..Default::default()
            });
            assert_eq!(
                generic,
                ErrorClass::Server5xx,
                "non-Gemini 503 message {msg:?} must stay Server5xx"
            );
        }
    }
}
