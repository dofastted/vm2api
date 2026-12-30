//! Stage 0: Single SSOT two-state classification (`classify_node`), Fail-Closed admission filter,
//! native Anthropic / OpenAI Codex / Google Gemini business gates, and all-cooled `probeOne`.
//!
//! Both Stage 0 dispatch admission and `/internal/v1/live` strictly reuse `classify_node`
//! so the console's 2-state view (`available [restricted sunk]` vs `unavailable`) never drifts
//! from actual scheduling behavior.

use crate::account_cap::AccountConcurrency;
use crate::daily_gate::{
    DailySessionLedger, SessionGateLimits, next_day_reset_ms, timezone_offset_minutes,
};
use crate::daily_image_gate::DailyImageLedger;
use crate::node_state::{
    BAN_PROBE_MIN_INTERVAL_MS, COLD_INSPECT_FLAGS, FLAG_HOST_MEM_PRESSURE, FLAG_INACTIVE_HOURS,
    FLAG_NEW_SESSIONS_BLOCKED, FLAG_SINK_RATE_LIMIT, HARD_UNAVAIL_FLAGS, NodeMetricsSnapshot,
    NodeMutable, NodeRuntimeState, TransientBanHold, TransientBanPhase,
};
use crate::snapshot::IndexedSnapshot;
use compact_str::CompactString;
use dashmap::DashMap;
use scheduler_proto::{
    AcquireRequest, ActiveHoursWindow, AnthropicQuotaPolicy, BackendNodeConfig, BanRecoveryState,
    CodexQuotaPolicy, ExcludeReason, ExcludedEntry, MemberRole, ModelFamily, NodeKey,
    NodeQuotaOverride, NodeType, PoolAvailabilityState, PoolBindingMode, PoolConfig,
    PoolMemberConfig, PoolRole, Provider, ProviderScope, RestrictReason, ScopedSessionKey,
    TransientBanExplain, UnavailableReason,
};
use smallvec::SmallVec;
use std::cmp::Reverse;
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[derive(Clone, Debug)]
pub struct NodeClassification {
    pub availability_state: PoolAvailabilityState,
    pub restricted: bool,
    pub restrict_reasons: SmallVec<[RestrictReason; 4]>,
    pub unavailable_reasons: SmallVec<[UnavailableReason; 4]>,
    /// Global sink band inside `Available`:
    /// - `0`: unrestricted
    /// - `1`: soft-restricted fallback (configured quota draining band, legacy >=85% warning without policy, or soft 429 sink without active cooldown)
    /// - `2`: hard-restricted (seats full, active 429/529 cooldown, quota gate, new_sessions_blocked, active_hours_rest)
    pub restricted_band: u8,
    /// Earliest expiry/reset timestamp (ms) across active restrictions/cooldowns.
    pub restriction_until_ms: Option<u64>,
    /// True when this node may be dispatched right now (for this request or in general).
    pub dispatchable_now: bool,
    /// Only the plan window blocks this slot, and its last positive credit reading expired.
    pub stale_codex_credits: bool,
    /// True when blocked ONLY by seat saturation (concurrency/sessions/primary/RPM/kernel_busy)
    /// and therefore eligible to wait in `PoolAdmissionQueue`.
    pub waitable_seats: bool,
    pub exclude_reason: Option<ExcludeReason>,
    pub exclude_detail: Option<String>,
    pub live_reason: Option<&'static str>,
    pub probe_eligible_until_ms: Option<u64>,
    pub probe_in_flight: bool,
    pub last_probe_at_ms: u64,
    /// Half-open transient ban (Q1 = B): this node may take exactly one probe request now,
    /// ranked first inside its own `(band, role, weight_tier)` group.
    pub ban_probe: bool,
    /// Structured transient-ban state whenever the node has a live ban (R9 explain; reported on
    /// the node's `ExcludedEntry` whichever classification check excluded it).
    pub transient_ban: Option<TransientBanExplain>,
}

impl NodeClassification {
    fn push_restrict(&mut self, reason: RestrictReason) {
        if !self.restrict_reasons.contains(&reason) {
            self.restrict_reasons.push(reason);
        }
        self.restricted = true;
    }

    fn push_unavailable(&mut self, reason: UnavailableReason) {
        if !self.unavailable_reasons.contains(&reason) {
            self.unavailable_reasons.push(reason);
        }
        self.availability_state = PoolAvailabilityState::Unavailable;
        self.restricted = false;
        self.restrict_reasons.clear();
        self.dispatchable_now = false;
        self.waitable_seats = false;
    }

    fn note_until(&mut self, ts_ms: u64, now_ms: u64) {
        if ts_ms > now_ms {
            self.restriction_until_ms = Some(match self.restriction_until_ms {
                Some(prev) => prev.min(ts_ms),
                None => ts_ms,
            });
        }
    }
}

/// Minimum interval between consecutive `probeOne` attempts when all pool nodes are cooling.
pub const PROBE_ONE_MIN_INTERVAL_MS: u64 = 1_000;

#[derive(Clone, Debug)]
pub struct AdmittedCandidate<'a> {
    pub node_key: NodeKey,
    pub node_type: NodeType,
    pub node_id: CompactString,
    pub provider: Provider,
    pub effective_weight_tier: u16,
    pub sub_weight: u32,
    pub member_role: MemberRole,
    pub member_order: i32,
    pub is_probe_one: bool,
    /// Half-open transient-ban probe candidate (see `NodeClassification::ban_probe`).
    pub is_ban_probe: bool,
    pub node_cfg: &'a BackendNodeConfig,
    pub node_rt: Option<Arc<NodeRuntimeState>>,
    pub metrics: NodeMetricsSnapshot,
    /// Global restricted sink band (`0` unrestricted, `1` soft-restricted, `2` hard-restricted).
    pub restricted_band: u8,
    pub restricted: bool,
    pub restrict_reasons: SmallVec<[RestrictReason; 4]>,
    pub restriction_until_ms: Option<u64>,
    pub waitable_seats: bool,
    /// Stage 0 verdict: this conversation (or its parent) is pinned to the node,
    /// so `host_memory_pressure` does not close it.
    pub continuing: bool,
    /// `continuing`, or the node is in `req.continuing_node_keys`, so
    /// `new_sessions_blocked` / `exhaustion_guard_new_session` do not close it.
    pub continuing_known_session: bool,
    /// Strictly this session's own stick (or server-verified `req.continuing_node_keys`) —
    /// NEVER grants `daily_session_gate` exemption via caller-supplied `parent_session_id`.
    pub continuing_own_session: bool,
}

struct CooledCandidate<'a> {
    candidate: AdmittedCandidate<'a>,
    cooldown_until_ms: u64,
    probe_in_flight: bool,
    last_probe_at_ms: u64,
    excluded_idx: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct ActiveModelCooldown {
    pub scope: CompactString,
    pub until_ms: u64,
    pub has_quota_exhausted: bool,
}

pub(crate) fn format_quota_group_scope(quota_group: &str) -> Option<CompactString> {
    let trimmed = quota_group.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("group:") {
        Some(CompactString::from(trimmed))
    } else {
        Some(CompactString::from(format!("group:{trimmed}")))
    }
}

#[inline]
pub(crate) fn is_fable_model_name(model: &str) -> bool {
    model
        .as_bytes()
        .windows(5)
        .any(|w| w.eq_ignore_ascii_case(b"fable"))
}

/// Ordered list of `model_cooldowns` keys that govern a request:
/// 1. Exact `model`
/// 2. `"group:<quota_group>"` when `quota_group` is supplied
/// 3. `"group:gemini"` additionally when `quota_group == "gemini-argon-wtu"` (shared Gemini bucket)
pub(crate) fn applicable_cooldown_scopes(
    model: &CompactString,
    quota_group: Option<&str>,
) -> smallvec::SmallVec<[CompactString; 5]> {
    let mut scopes = smallvec::SmallVec::<[CompactString; 5]>::new();
    if !model.is_empty() {
        scopes.push(model.clone());
        if is_fable_model_name(model.as_str()) {
            for fam in [
                CompactString::const_new("group:fable"),
                CompactString::const_new("fable"),
            ] {
                if !scopes.contains(&fam) {
                    scopes.push(fam);
                }
            }
        }
    }
    if let Some(group_scope) = quota_group.and_then(format_quota_group_scope) {
        if !scopes.contains(&group_scope) {
            scopes.push(group_scope.clone());
        }
        if group_scope.as_str() == "group:gemini-argon-wtu" {
            let shared = CompactString::const_new("group:gemini");
            if !scopes.contains(&shared) {
                scopes.push(shared);
            }
        }
    }
    scopes
}

/// Ordered deduplicated Gemini group keys for a request:
/// `model_group` first (per-model/effort quota key), then `quota_group` (coarse family key),
/// plus `"gemini"` whenever either is `"gemini-argon-wtu"` (shared Gemini bucket).
pub(crate) fn applicable_gemini_group_keys<'a>(
    model_group: Option<&'a str>,
    quota_group: Option<&'a str>,
) -> smallvec::SmallVec<[&'a str; 3]> {
    let mut keys = smallvec::SmallVec::<[&'a str; 3]>::new();
    for raw in [model_group, quota_group].into_iter().flatten() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !keys.contains(&trimmed) {
            keys.push(trimmed);
        }
    }
    if keys.contains(&"gemini-argon-wtu") && !keys.contains(&"gemini") {
        keys.push("gemini");
    }
    keys
}

pub(crate) fn active_model_cooldown(
    st: &crate::node_state::NodeMutable,
    model: &CompactString,
    model_group: Option<&str>,
    quota_group: Option<&str>,
    now_ms: u64,
) -> Option<ActiveModelCooldown> {
    let mut scopes = smallvec::SmallVec::<[CompactString; 6]>::new();
    if !model.is_empty() {
        scopes.push(model.clone());
        if is_fable_model_name(model.as_str()) {
            for fam in [
                CompactString::const_new("group:fable"),
                CompactString::const_new("fable"),
            ] {
                if !scopes.contains(&fam) {
                    scopes.push(fam);
                }
            }
        }
    }
    for gk in applicable_gemini_group_keys(model_group, quota_group) {
        if let Some(scope) = format_quota_group_scope(gk) {
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
    }
    let mut best: Option<ActiveModelCooldown> = None;
    for scope in scopes {
        if let Some(mc) = st.model_cooldowns.get(&scope) {
            if mc.until_ms > now_ms {
                let is_quota = mc.reason.as_str() == "quota_exhausted";
                match &mut best {
                    Some(cur) => {
                        cur.has_quota_exhausted |= is_quota;
                        if mc.until_ms > cur.until_ms {
                            cur.until_ms = mc.until_ms;
                            cur.scope = scope;
                        }
                    }
                    None => {
                        best = Some(ActiveModelCooldown {
                            scope,
                            until_ms: mc.until_ms,
                            has_quota_exhausted: is_quota,
                        });
                    }
                }
            }
        }
    }
    best
}

/// Evaluate active working hours window (`HH:MM` start/end, optional days 0=Sun..6=Sat, optional offset/tz).
/// Returns `(is_active, next_open_ms_if_inactive)`.
pub fn evaluate_active_hours_window(win: &ActiveHoursWindow, now_ms: u64) -> (bool, Option<u64>) {
    let Some(start_min) = parse_hhmm(&win.start) else {
        return (true, None);
    };
    let Some(end_min) = parse_hhmm(&win.end) else {
        return (true, None);
    };
    if start_min == end_min {
        return (true, None);
    }
    let offset_min = win.utc_offset_minutes.unwrap_or_else(|| {
        win.timezone
            .as_deref()
            .map(timezone_offset_minutes)
            .unwrap_or(0)
    });
    let shifted_ms = (now_ms as i64).saturating_add((offset_min as i64) * 60_000);
    let total_minutes = shifted_ms.div_euclid(60_000);
    let minute_of_day = total_minutes.rem_euclid(1_440) as u32;
    let days_since_epoch = total_minutes.div_euclid(1_440);
    // 1970-01-01 was Thursday (4, where 0=Sunday..6=Saturday).
    let weekday = (days_since_epoch + 4).rem_euclid(7) as u8;

    let overnight = start_min > end_min;
    let in_span = if overnight {
        minute_of_day >= start_min || minute_of_day < end_min
    } else {
        minute_of_day >= start_min && minute_of_day < end_min
    };
    let start_weekday = if overnight && minute_of_day < end_min {
        (weekday + 6) % 7
    } else {
        weekday
    };
    let day_ok = win
        .days
        .as_ref()
        .filter(|d| !d.is_empty())
        .is_none_or(|days| days.contains(&start_weekday));

    if in_span && day_ok {
        return (true, None);
    }

    // Compute next window start timestamp (search up to 8 days ahead).
    let current_day_start_shifted = days_since_epoch * 86_400_000;
    for day_offset in 0i64..=8 {
        let wd = ((weekday as i64 + day_offset).rem_euclid(7)) as u8;
        let allowed = win
            .days
            .as_ref()
            .filter(|d| !d.is_empty())
            .is_none_or(|days| days.contains(&wd));
        if !allowed {
            continue;
        }
        let open_shifted =
            current_day_start_shifted + day_offset * 86_400_000 + (start_min as i64) * 60_000;
        let open_utc = open_shifted - (offset_min as i64) * 60_000;
        if open_utc > now_ms as i64 {
            return (false, Some(open_utc as u64));
        }
    }
    (false, Some(now_ms.saturating_add(86_400_000)))
}

fn parse_hhmm(raw: &str) -> Option<u32> {
    let s = raw.trim();
    let (hh, mm) = s.split_once(':')?;
    let h: u32 = hh.parse().ok()?;
    let m: u32 = mm.parse().ok()?;
    if h < 24 && m < 60 {
        Some(h * 60 + m)
    } else {
        None
    }
}

fn normalize_fraction(v: f64) -> f64 {
    if !v.is_finite() {
        return 1.0;
    }
    let f = if v > 1.5 { v / 100.0 } else { v };
    f.clamp(0.0, 1.0)
}

/// Image grants use registry equivalence only. In particular, a version prefix is not a grant.
pub fn image_rules_match(rules: &[CompactString], ids: &[String]) -> bool {
    !ids.is_empty()
        && (rules.is_empty()
            || rules.iter().any(|rule| {
                let rule = rule.trim_matches(' ');
                let bare = rule
                    .get(..7)
                    .filter(|p| p.eq_ignore_ascii_case("models/"))
                    .map_or(rule, |_| &rule[7..]);
                rule == "*" || ids.iter().any(|id| id.eq_ignore_ascii_case(bare))
            }))
}

pub fn image_pool_supports_family(pool: &PoolConfig, family: ModelFamily) -> bool {
    !pool.image_model_rules_invalid
        && pool.pool_role != PoolRole::Downgrade
        && matches!(
            (family, pool.provider_scope),
            (
                ModelFamily::Openai,
                ProviderScope::Openai | ProviderScope::Mixed
            ) | (
                ModelFamily::Gemini,
                ProviderScope::Google | ProviderScope::Mixed
            )
        )
}

pub fn image_member_matches(
    member: &PoolMemberConfig,
    node: &BackendNodeConfig,
    family: ModelFamily,
    ids: &[String],
    owner: &str,
) -> bool {
    member.enabled
        && member.member_role == MemberRole::Active
        && node.enabled
        && member.node_key == node.node_key
        && member.node_type == node.node_type
        && member.node_id == node.node_id
        && matches!(
            (family, node.node_type, node.provider),
            (ModelFamily::Openai, NodeType::CodexVm, Provider::Openai)
                | (ModelFamily::Gemini, NodeType::GeminiEnv, Provider::Google)
        )
        && !owner.trim().is_empty()
        && !tenant_owner_mismatch(Some(owner), true, node.owner_id.as_deref())
        && image_rules_match(&node.model_allowlist, ids)
        && image_rules_match(&node.supported_models, ids)
}

pub fn image_free_plan(tier: Option<&str>) -> bool {
    tier.is_some_and(|t| t.trim().eq_ignore_ascii_case("free"))
}

pub(crate) fn valid_image_scope(req: &AcquireRequest) -> bool {
    let scope = &req.api_key_scope;
    let Some(ids) = &scope.image_model_ids else {
        return true;
    };
    !req.model.is_empty()
        && req.model != "*"
        && ids.first().map(String::as_str) == Some(req.model.as_str())
        && ids.iter().all(|id| !id.is_empty() && id != "*")
        && scope.allowed_models.contains(&req.model)
        && scope.pool_binding_mode == PoolBindingMode::StrictPool
        && !req.origin_pool_id.is_empty()
        && scope.default_pool_id.as_ref() == Some(&req.origin_pool_id)
        && scope.allowed_pool_ids.as_slice() == std::slice::from_ref(&req.origin_pool_id)
        && !scope.allowed_node_keys.is_empty()
        && scope.strict_tenant_only
        && scope
            .owner_id
            .as_ref()
            .is_some_and(|id| !id.trim().is_empty())
        && req
            .jev_downgrade_pool_id
            .as_ref()
            .is_none_or(|p| p == req.origin_pool_id)
        && req.pin_node_key.is_none()
        && !req.is_admin_diagnostic
}

fn image_request_matches(
    pool: &PoolConfig,
    member: &PoolMemberConfig,
    node: &BackendNodeConfig,
    req: &AcquireRequest,
    ids: &[String],
) -> bool {
    valid_image_scope(req)
        && pool.enabled
        && pool.id == req.origin_pool_id
        && image_pool_supports_family(pool, req.model_family)
        && image_rules_match(&pool.allowed_models, ids)
        && image_member_matches(
            member,
            node,
            req.model_family,
            ids,
            req.api_key_scope.owner_id.as_deref().unwrap_or_default(),
        )
        && !(node.node_type == NodeType::CodexVm && image_free_plan(node.plan_tier.as_deref()))
}

fn native_node_matches_request(
    node: &BackendNodeConfig,
    req: &AcquireRequest,
) -> Result<(), String> {
    let model = req.model.trim();
    if model.is_empty() || model == "*" || req.model_family == ModelFamily::Other {
        return Ok(());
    }
    let expected = match node.node_type {
        NodeType::ClaudeVm => ModelFamily::Claude,
        NodeType::CodexVm => ModelFamily::Openai,
        NodeType::GeminiEnv => ModelFamily::Gemini,
        NodeType::ApiEndpoint => return Ok(()),
    };
    if req.model_family != expected {
        return Err(format!(
            "native_node_family_mismatch:{:?}!={:?}",
            node.node_type, req.model_family
        ));
    }
    Ok(())
}

fn classify_unschedulable_reason(reason: Option<&str>) -> UnavailableReason {
    let lower = reason.unwrap_or("").trim().to_ascii_lowercase();
    if lower.contains("ban_suspected") {
        UnavailableReason::BanSuspected
    } else if lower.contains("auth")
        || lower.contains("oauth")
        || lower.contains("token")
        || lower.contains("credential")
        || lower.contains("401")
        || lower.contains("revoked")
        || lower.contains("invalid_grant")
        || lower.contains("verification_required")
        || lower.contains("verify_account")
        || lower.contains("validation_required")
    {
        UnavailableReason::AuthDead
    } else if lower.contains("ban")
        || lower.contains("ineligible")
        || lower.contains("location_unsupported")
        || lower.contains("client_unsupported")
        || lower.contains("organization_disabled")
        || lower.contains("account_disabled")
    {
        UnavailableReason::PermanentBan
    } else if lower.contains("proxy") {
        UnavailableReason::ProxyNotReady
    } else if lower.contains("license") {
        UnavailableReason::LicenseInvalid
    } else {
        UnavailableReason::Offline
    }
}

pub(crate) fn is_hard_non_quota_park_reason(reason: Option<&str>) -> bool {
    let lower = reason.unwrap_or("").trim().to_ascii_lowercase();
    lower.contains("ban")
        || lower.contains("auth")
        || lower.contains("oauth_revoked")
        || lower.contains("verification_required")
        || lower.contains("verify_account")
        || lower.contains("validation_required")
        || lower.contains("location_unsupported")
        || lower.contains("ineligible")
        || lower.contains("client_unsupported")
        || lower.contains("offline")
}

/// Returns `true` when the account behind a node is invalid, the only runtime state that may
/// drop L2 device stickiness (design §12-3: "device 粘性只有账号无效失效，其余等到期"):
/// - `permanent_unschedulable` (permanent ban, incl. enforce `CredentialState::Banned`);
/// - `schedulable = false` set by an operator (`manual_off`, `schedulable_false`,
///   `manual_disabled`, see `is_crag_side_unschedulable_reason`);
/// - `schedulable = false` whose reason the shared panel classifier maps to `AuthDead` or
///   `PermanentBan` (auth_dead, verification_required, reauth_required, oauth_revoked,
///   location/client unsupported, ineligible, ...).
///
/// Timed states never count: `auth_error` / `ban_suspected` cooldowns, temp parks, the
/// transient ban, `proxy_ready = false`, CRAG license, `Offline` / `BanSuspected` reasons.
pub(crate) fn is_node_state_account_invalid(st: &NodeMutable) -> bool {
    if st.permanent_unschedulable {
        return true;
    }
    if st.effective_schedulable() {
        return false;
    }
    let reason = st.unschedulable_reason.as_deref();
    let lower = reason.unwrap_or("").trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "manual_off" | "schedulable_false" | "manual_disabled"
    ) {
        return true;
    }
    matches!(
        classify_unschedulable_reason(reason),
        UnavailableReason::AuthDead | UnavailableReason::PermanentBan
    )
}

/// Returns `true` when runtime node state is permanently/auth hard-unavailable for scheduling
/// (permanent ban, `schedulable=false`, `proxy_ready=false`, `crag_license_ok=false`,
/// `auth_error` cooldown, or a hard non-quota `temp_unschedulable` park), excluding R1 transient
/// bans which are recoverable after their cooldown window / half-open probe.
pub(crate) fn is_node_state_permanently_or_auth_unavailable(
    st: &NodeMutable,
    node_cfg: Option<&BackendNodeConfig>,
    now_ms: u64,
) -> bool {
    if st.permanent_unschedulable
        || !st.effective_schedulable()
        || !st.proxy_ready
        || !st.effective_crag_license_ok()
    {
        return true;
    }
    if st.node_cooldown_until_ms > now_ms
        && st.node_cooldown_reason.as_deref() == Some("auth_error")
    {
        return true;
    }
    temp_park_until_live(st, node_cfg, now_ms)
        .is_some_and(|(_, park_reason)| is_hard_non_quota_park_reason(park_reason))
}

/// Returns `true` when runtime node state is hard-unavailable for scheduling
/// (permanent ban, `schedulable=false`, `proxy_ready=false`, `crag_license_ok=false`,
/// any R1 transient-ban state (window, held or half-open: a ban is a slot switch, so its L1
/// session pins are released), `auth_error` cooldown, or a hard non-quota `temp_unschedulable` park).
/// Excludes transient capacity saturation, active-hours rest, 429/529, and quota gates.
pub(crate) fn is_node_state_hard_unavailable(
    st: &NodeMutable,
    node_cfg: Option<&BackendNodeConfig>,
    now_ms: u64,
) -> bool {
    is_node_state_permanently_or_auth_unavailable(st, node_cfg, now_ms) || st.has_transient_ban()
}

/// The live `temp_unschedulable` park `(until_ms, reason)` (live telemetry when authoritative,
/// else live state falling back to static config), or `None` when no park is running.
pub(crate) fn temp_park_until_live<'a>(
    st: &'a NodeMutable,
    node_cfg: Option<&'a BackendNodeConfig>,
    now_ms: u64,
) -> Option<(u64, Option<&'a str>)> {
    let (park_until, park_reason) = if st.temp_park_live_authoritative {
        (
            st.temp_unschedulable_until_ms,
            st.temp_unschedulable_reason.as_deref(),
        )
    } else {
        (
            st.temp_unschedulable_until_ms
                .or_else(|| node_cfg.and_then(|n| n.temp_unschedulable_until_ms)),
            st.temp_unschedulable_reason
                .as_deref()
                .or_else(|| node_cfg.and_then(|n| n.temp_unschedulable_reason.as_deref())),
        )
    };
    temp_park_detail_live(park_until, park_reason, now_ms)?;
    park_until.map(|until| (until, park_reason))
}

#[inline]
fn has_explicit_quota_policy(snap: &IndexedSnapshot, node: &BackendNodeConfig) -> bool {
    match node.node_type {
        NodeType::GeminiEnv | NodeType::CodexVm => true,
        NodeType::ClaudeVm => snap.raw.anthropic_quota.is_some(),
        NodeType::ApiEndpoint => is_codex_node(node),
    }
}

#[inline]
fn anthropic_drain_line(lim: f64, raw_band: f64) -> f64 {
    if raw_band > 0.5 {
        raw_band.min(1.0)
    } else {
        (lim - raw_band.clamp(0.0, 0.5)).max(0.0)
    }
}

struct EffectiveAnthropicLimits<'a> {
    plan_tier: Option<&'a str>,
    quota_override: Option<&'a NodeQuotaOverride>,
    lim_5h: f64,
    lim_7d: f64,
    block_5h: bool,
    block_7d: bool,
}

fn resolve_anthropic_limits<'a>(
    policy: &AnthropicQuotaPolicy,
    node: &'a BackendNodeConfig,
    st: Option<&'a NodeMutable>,
) -> EffectiveAnthropicLimits<'a> {
    let plan_tier: Option<&str> = match st {
        Some(s) if s.plan_tier_live_authoritative => s.plan_tier_override.as_deref(),
        _ => node.plan_tier.as_deref(),
    };
    let quota_override: Option<&NodeQuotaOverride> = match st {
        Some(s) if s.quota_override_live_authoritative => s.quota_override_live.as_ref(),
        _ => node.quota_override.as_ref(),
    };
    let tier_pol = policy.resolve_tier_policy(plan_tier);
    EffectiveAnthropicLimits {
        plan_tier,
        quota_override,
        lim_5h: normalize_fraction(
            quota_override
                .and_then(|o| o.limit_5h)
                .unwrap_or(tier_pol.limit_5h),
        ),
        lim_7d: normalize_fraction(
            quota_override
                .and_then(|o| o.limit_7d)
                .unwrap_or(tier_pol.limit_7d),
        ),
        block_5h: quota_override
            .and_then(|o| o.block_on_5h)
            .unwrap_or(policy.quota.block_on_5h),
        block_7d: quota_override
            .and_then(|o| o.block_on_7d)
            .unwrap_or(policy.quota.block_on_7d),
    }
}

/// Whether a node's effective quota utilization is at or past its configured near-limit line
/// for escalating a short 429 response into a node-level cooldown.
pub(crate) fn is_quota_near_limit_for_cooldown(
    snap: &IndexedSnapshot,
    node: &BackendNodeConfig,
    st: &NodeMutable,
    now_ms: u64,
) -> bool {
    match node.node_type {
        NodeType::GeminiEnv => false,
        NodeType::ClaudeVm => match snap.raw.anthropic_quota.as_ref() {
            Some(policy) => {
                let eff = resolve_anthropic_limits(policy, node, Some(st));
                let u5 = (st.effective_quota_5h_pct(now_ms) as f64 / 100.0).clamp(0.0, 1.0);
                let u7 = (st.effective_quota_7d_pct(now_ms) as f64 / 100.0).clamp(0.0, 1.0);
                let eps = 1e-9;
                for (enabled, u, lim) in [
                    (eff.block_5h, u5, eff.lim_5h),
                    (eff.block_7d, u7, eff.lim_7d),
                ] {
                    if enabled && lim > 0.0 && u > 0.0 {
                        let drain_line = anthropic_drain_line(lim, policy.quota.critical_band);
                        if u + eps >= drain_line {
                            return true;
                        }
                    }
                    if policy.quota.exhaustion_guard {
                        let stop_line = normalize_fraction(policy.quota.exhaustion_guard_stop);
                        let new_sess_line =
                            normalize_fraction(policy.quota.exhaustion_guard_new_session);
                        if (stop_line > 0.0 && u + eps >= stop_line)
                            || (new_sess_line > 0.0 && u + eps >= new_sess_line)
                        {
                            return true;
                        }
                    }
                }
                false
            }
            None => st.effective_max_quota_pct(now_ms) >= 90.0,
        },
        NodeType::CodexVm => {
            if codex_has_spendable_credits(node, Some(st), now_ms) {
                return false;
            }
            let (lim5, lim7, block5, block7) =
                effective_codex_limits(node, Some(st), &snap.raw.codex_quota);
            (block5 && st.effective_quota_5h_pct(now_ms) >= lim5)
                || (block7 && st.effective_quota_7d_pct(now_ms) >= lim7)
        }
        NodeType::ApiEndpoint if is_codex_node(node) => {
            if codex_has_spendable_credits(node, Some(st), now_ms) {
                return false;
            }
            let (lim5, lim7, block5, block7) =
                effective_codex_limits(node, Some(st), &snap.raw.codex_quota);
            (block5 && st.effective_quota_5h_pct(now_ms) >= lim5)
                || (block7 && st.effective_quota_7d_pct(now_ms) >= lim7)
        }
        NodeType::ApiEndpoint => st.effective_max_quota_pct(now_ms) >= 90.0,
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_daily_gate(
    limits: SessionGateLimits,
    tz: &str,
    pool: &PoolConfig,
    node: &BackendNodeConfig,
    st: Option<&NodeMutable>,
    req_opt: Option<&AcquireRequest>,
    continuing_own_session: bool,
    daily_ledger: Option<&DailySessionLedger>,
    now_ms: u64,
    out: &mut NodeClassification,
) {
    if !limits.is_off() {
        let acc_key = DailySessionLedger::account_key(node);
        let node_used = st.map(|s| s.daily_sessions_used).unwrap_or(0);
        let daily_full = || {
            limits.daily > 0
                && daily_ledger
                    .map(|l| l.effective_used(&acc_key, node_used, tz, now_ms))
                    .unwrap_or(node_used)
                    >= limits.daily
        };
        // Daily exhaustion lasts until the day rolls over; an hourly-only block lifts when
        // the oldest session in the rolling hour ages out.
        let blocked_until = |daily_full: bool| {
            if daily_full {
                next_day_reset_ms(now_ms, tz)
            } else {
                daily_ledger
                    .map(|l| l.next_hourly_release_ms(&acc_key, now_ms))
                    .unwrap_or(now_ms + 60_000)
            }
        };
        match req_opt {
            None => {
                let d_full = daily_full();
                let h_full = limits.hourly > 0
                    && daily_ledger
                        .is_some_and(|l| l.hourly_used(&acc_key, now_ms) >= limits.hourly);
                if d_full || h_full {
                    out.push_restrict(RestrictReason::NewSessionsBlocked);
                    out.restricted_band = out.restricted_band.max(2);
                    out.dispatchable_now = false;
                    out.note_until(blocked_until(d_full), now_ms);
                }
            }
            Some(req) => {
                let is_summary_fork = req.is_ephemeral_probe
                    && req.session_id_source.as_deref() == Some("summary_fork");
                // A Codex child thread whose root is online here is charged to that root, the
                // same root `reserve` verifies, even when the root itself holds no daily entry.
                let root_online = st
                    .zip(DailySessionLedger::codex_child_root(req))
                    .is_some_and(|(st, root)| {
                        st.has_seat_for(
                            &ScopedSessionKey::for_api_key(
                                &pool.id,
                                req.model_family,
                                &req.api_key_scope.api_key_id,
                                root,
                            ),
                            now_ms,
                        )
                    });
                let exempt = req.is_admin_diagnostic
                    || continuing_own_session
                    || root_online
                    || is_summary_fork
                    || (node.node_type == NodeType::CodexVm && req.is_ephemeral_probe);
                let ok = daily_ledger
                    .map(|l| {
                        l.is_available_gated(
                            &acc_key,
                            limits,
                            node_used,
                            Some(&DailySessionLedger::request_session_key(
                                node.node_type,
                                req,
                                |k| l.is_session_continuing_for_account(&acc_key, k, now_ms),
                            )),
                            exempt,
                            tz,
                            now_ms,
                        )
                    })
                    .unwrap_or(exempt || limits.daily == 0 || node_used < limits.daily);
                if !ok {
                    let d_full = daily_full();
                    out.push_restrict(RestrictReason::NewSessionsBlocked);
                    out.restricted_band = out.restricted_band.max(2);
                    out.dispatchable_now = false;
                    out.note_until(blocked_until(d_full), now_ms);
                    if out.exclude_reason.is_none() {
                        out.exclude_reason = Some(ExcludeReason::NewSessionBlocked);
                        out.exclude_detail = Some(
                            if d_full {
                                "daily_session_limit"
                            } else {
                                "hourly_session_limit"
                            }
                            .to_owned(),
                        );
                    }
                }
            }
        }
    }
}

/// Evaluate Anthropic native quota, exhaustion guard, Fable, weekly split, large-cold, and daily session gate.
#[allow(clippy::too_many_arguments)]
fn evaluate_anthropic_gates(
    policy: &AnthropicQuotaPolicy,
    pool: &PoolConfig,
    node: &BackendNodeConfig,
    st: Option<&NodeMutable>,
    metrics: &NodeMetricsSnapshot,
    req_opt: Option<&AcquireRequest>,
    continuing_known_session: bool,
    continuing_own_session: bool,
    daily_ledger: Option<&DailySessionLedger>,
    now_ms: u64,
    out: &mut NodeClassification,
) {
    let eff = resolve_anthropic_limits(policy, node, st);
    let effective_plan_tier = eff.plan_tier;
    let effective_override = eff.quota_override;
    let lim_5h = eff.lim_5h;
    let lim_7d = eff.lim_7d;
    let block_5h = eff.block_5h;
    let block_7d = eff.block_7d;

    let u5 = (metrics.quota_util_5h_pct as f64 / 100.0).clamp(0.0, 1.0);
    let u7 = (metrics.quota_util_7d_pct as f64 / 100.0).clamp(0.0, 1.0);
    let overshoot = policy.quota.gate_overshoot.clamp(0.0, 0.10);
    let eps = 1e-9;

    // 1. Hard 5h / 7d quota gate + exhaustion_guard_stop
    let mut hard_quota_gated = false;
    let mut in_draining_band = false;
    let mut past_limit_new_sess_blocked = false;
    let mut new_sess_guard_hit = false;

    for (enabled, u, lim, reset_at) in [
        (
            block_5h,
            u5,
            lim_5h,
            st.and_then(|s| s.effective_quota_5h_reset_at_ms()),
        ),
        (
            block_7d,
            u7,
            lim_7d,
            st.and_then(|s| s.effective_quota_7d_reset_at_ms()),
        ),
    ] {
        if enabled {
            if lim > 0.0 && u + eps >= (lim + overshoot).min(1.0) {
                hard_quota_gated = true;
                if let Some(r) = reset_at {
                    out.note_until(r, now_ms);
                }
            } else if lim > 0.0 {
                if u + eps >= lim {
                    past_limit_new_sess_blocked = true;
                    if let Some(r) = reset_at {
                        out.note_until(r, now_ms);
                    }
                }
                let drain_line = anthropic_drain_line(lim, policy.quota.critical_band);
                if u > 0.0 && u + eps >= drain_line {
                    in_draining_band = true;
                }
            }
        }
        if policy.quota.exhaustion_guard {
            let stop_line = normalize_fraction(policy.quota.exhaustion_guard_stop);
            let new_sess_line = normalize_fraction(policy.quota.exhaustion_guard_new_session);
            if stop_line > 0.0 && u + eps >= stop_line {
                hard_quota_gated = true;
                if let Some(r) = reset_at {
                    out.note_until(r, now_ms);
                }
            } else if new_sess_line > 0.0 && u + eps >= new_sess_line {
                new_sess_guard_hit = true;
                if let Some(r) = reset_at {
                    out.note_until(r, now_ms);
                }
            }
        }
    }

    if hard_quota_gated {
        out.push_restrict(RestrictReason::QuotaGateReached);
        out.restricted_band = out.restricted_band.max(2);
        out.dispatchable_now = false;
        if out.exclude_reason.is_none() {
            out.exclude_reason = Some(ExcludeReason::QuotaExhausted);
            out.exclude_detail = Some("anthropic_quota_gate".to_owned());
        }
    } else {
        if past_limit_new_sess_blocked || new_sess_guard_hit {
            out.push_restrict(RestrictReason::NewSessionsBlocked);
            if !continuing_known_session {
                out.restricted_band = out.restricted_band.max(2);
                out.dispatchable_now = false;
                if out.exclude_reason.is_none() {
                    out.exclude_reason = Some(ExcludeReason::NewSessionBlocked);
                    out.exclude_detail = Some(
                        if past_limit_new_sess_blocked {
                            "anthropic_quota_limit_new_session"
                        } else {
                            "exhaustion_guard_new_session"
                        }
                        .to_owned(),
                    );
                }
            }
        }
        if in_draining_band {
            out.push_restrict(RestrictReason::QuotaGateReached);
            out.restricted_band = out.restricted_band.max(1);
        }
    }

    // 2. Daily session creation gate (node-level restriction for `/live` + request-level check for Stage 0)
    let daily_limit = SessionGateLimits {
        daily: DailySessionLedger::resolve_limit(
            Some(policy),
            node,
            effective_plan_tier,
            effective_override,
        ),
        hourly: DailySessionLedger::resolve_hourly_limit(Some(policy), node, effective_plan_tier),
    };
    evaluate_daily_gate(
        daily_limit,
        policy.quota.daily_session_gate.reset_timezone.as_str(),
        pool,
        node,
        st,
        req_opt,
        continuing_own_session,
        daily_ledger,
        now_ms,
        out,
    );

    // 3. Request-level Anthropic model & prompt risk gates (only when a concrete request is evaluated)
    if let Some(req) = req_opt {
        let is_fable = req.is_fable_model || req.model.to_ascii_lowercase().contains("fable");
        if is_fable
            && policy.quota.fable_requires_max
            && !effective_override
                .and_then(|o| o.fable_plan_eligible)
                .unwrap_or_else(|| AnthropicQuotaPolicy::is_max_plan(effective_plan_tier))
        {
            out.dispatchable_now = false;
            out.exclude_reason = Some(ExcludeReason::ModelUnsupported);
            out.exclude_detail = Some("fable_requires_max".to_owned());
            return;
        }

        // Independent Fable 7d_oi gate (#4073): the Fable window at its limit stops
        // dispatching Fable requests only — other models keep their own 5h/7d gates.
        // Respects real upstream `7d_oi` reset timestamps and bounded fallback expiries for
        // reset-less rejections (#4590).
        if policy.quota.fable_7d_gate && is_fable {
            let u_fable = st
                .map(|s| (s.effective_quota_fable_7d_pct(now_ms) as f64 / 100.0).clamp(0.0, 1.0))
                .unwrap_or(0.0);
            if u_fable + eps >= 1.0 {
                out.push_restrict(RestrictReason::QuotaGateReached);
                out.restricted_band = out.restricted_band.max(2);
                out.dispatchable_now = false;
                if let Some(r) = st.and_then(|s| s.effective_quota_fable_7d_reset_at_ms()) {
                    out.note_until(r, now_ms);
                }
                if out.exclude_reason.is_none() {
                    out.exclude_reason = Some(ExcludeReason::QuotaExhausted);
                    out.exclude_detail = Some("fable_7d_gate".to_owned());
                }
                return;
            }
        }

        let weekly_split_enabled = effective_override
            .and_then(|o| o.weekly_split)
            .unwrap_or(policy.quota.weekly_split.enabled);
        if weekly_split_enabled {
            let share = policy.quota.weekly_split.fable_share.clamp(0.0, 1.0);
            let u_oi = st
                .map(|s| (s.effective_quota_fable_7d_pct(now_ms) as f64 / 100.0).clamp(0.0, 1.0))
                .unwrap_or(0.0);
            let fable_used = (u_oi * share).min(share);
            let regular_used = (u7 - fable_used).clamp(0.0, 1.0);
            let fable_blocked = (share - fable_used) <= eps || u_oi >= 1.0;
            let regular_blocked = ((1.0 - share) - regular_used) <= eps;
            if is_fable && fable_blocked {
                out.push_restrict(RestrictReason::QuotaGateReached);
                out.restricted_band = out.restricted_band.max(2);
                out.dispatchable_now = false;
                if let Some(r) = st.and_then(|s| s.quota_reset_7d_at_ms) {
                    out.note_until(r, now_ms);
                }
                if out.exclude_reason.is_none() {
                    out.exclude_reason = Some(ExcludeReason::QuotaExhausted);
                    out.exclude_detail = Some("fable_split".to_owned());
                }
                return;
            }
            if !is_fable && regular_blocked {
                out.push_restrict(RestrictReason::QuotaGateReached);
                out.restricted_band = out.restricted_band.max(2);
                out.dispatchable_now = false;
                if let Some(r) = st.and_then(|s| s.quota_reset_7d_at_ms) {
                    out.note_until(r, now_ms);
                }
                if out.exclude_reason.is_none() {
                    out.exclude_reason = Some(ExcludeReason::QuotaExhausted);
                    out.exclude_detail = Some("regular_split".to_owned());
                }
                return;
            }
        }

        if policy.quota.guard_large_cold && in_draining_band {
            let threshold = policy.quota.large_cold_uncached_tokens;
            let too_large = req.is_large_cold
                || req
                    .estimated_uncached_tokens
                    .is_some_and(|t| threshold > 0 && t >= threshold);
            // Keep the full estimate for fallback pools, stand-ins and replaced accounts.
            // Recheck expiry here because admission may run again after a queue wait.
            let verified_warm = continuing_own_session
                && pool.id == req.origin_pool_id
                && req.verified_quota_read.as_ref().is_some_and(|read| {
                    read.node_key == node.node_key
                        && !read.account_id.is_empty()
                        && node.account_session_key.as_ref() == Some(&read.account_id)
                        && now_ms < read.expires_at_ms
                        && read.uncached_tokens < threshold
                });
            if too_large && !verified_warm {
                out.push_restrict(RestrictReason::QuotaGateReached);
                out.restricted_band = out.restricted_band.max(2);
                out.dispatchable_now = false;
                if out.exclude_reason.is_none() {
                    out.exclude_reason = Some(ExcludeReason::QuotaExhausted);
                    out.exclude_detail = Some("quota_guard_request_too_large".to_owned());
                }
            }
        }
    }
}

/// Evaluate Google Gemini native `model_group_quotas` & `model_group_cooldowns`.
fn evaluate_gemini_group_gates(
    st: &NodeMutable,
    req_opt: Option<&AcquireRequest>,
    now_ms: u64,
    out: &mut NodeClassification,
) {
    if let Some(health) = &st.gemini_health {
        let Some(req) = req_opt else { return };
        let keys =
            applicable_gemini_group_keys(req.model_group.as_deref(), req.quota_group.as_deref());
        for finding in &health.groups {
            let blocked = match &finding.scope {
                credential_health::Scope::QuotaGroup(group) => keys.contains(&group.as_str()),
                credential_health::Scope::Model(model) => req.model.as_str() == model,
                credential_health::Scope::Account => false,
            };
            if blocked {
                out.push_restrict(RestrictReason::QuotaGateReached);
                out.dispatchable_now = false;
                out.exclude_reason = Some(ExcludeReason::QuotaExhausted);
                out.exclude_detail = finding.message.clone();
                if let credential_health::Recovery::Probe { next_probe_at_ms } = finding.recovery {
                    out.note_until(next_probe_at_ms, now_ms);
                }
                return;
            }
        }
        return;
    }
    match req_opt {
        None => {
            // Node-level `/live`: restricted ONLY when model_group_quotas is non-empty AND
            // EVERY tracked model group is currently exhausted/paused (so partial group depletion
            // never mislabels a node that still serves healthy groups or 3P traffic).
            if !st.model_group_quotas.is_empty() {
                let mut all_blocked = true;
                let mut earliest_reset: Option<u64> = None;
                for q in st.model_group_quotas.values() {
                    let reset_passed = q.reset_at_ms.is_some_and(|r| r > 0 && r <= now_ms);
                    let paused = q.paused_until_ms.is_some_and(|p| p > now_ms);
                    let exhausted = !reset_passed
                        && (q.exhausted || q.remaining_fraction.is_some_and(|r| r <= 0.0));
                    if !exhausted && !paused {
                        all_blocked = false;
                        break;
                    }
                    if let Some(ts) = q
                        .paused_until_ms
                        .filter(|&p| p > now_ms)
                        .or_else(|| q.reset_at_ms.filter(|&r| r > now_ms))
                    {
                        earliest_reset = Some(match earliest_reset {
                            Some(prev) => prev.min(ts),
                            None => ts,
                        });
                    }
                }
                if all_blocked {
                    out.push_restrict(RestrictReason::QuotaGateReached);
                    out.restricted_band = out.restricted_band.max(2);
                    out.dispatchable_now = false;
                    if let Some(ts) = earliest_reset {
                        out.note_until(ts, now_ms);
                    }
                }
            }
        }
        Some(req) => {
            if req.bypass_model_group_quota {
                return;
            }
            let group_keys = applicable_gemini_group_keys(
                req.model_group.as_deref(),
                req.quota_group.as_deref(),
            );
            if group_keys.is_empty() {
                return;
            }
            for &gk in &group_keys {
                if let Some(q) = st.model_group_quotas.get(gk) {
                    let reset_passed = q.reset_at_ms.is_some_and(|r| r > 0 && r <= now_ms);
                    let paused = q.paused_until_ms.is_some_and(|p| p > now_ms);
                    let exhausted = !reset_passed
                        && (q.exhausted || q.remaining_fraction.is_some_and(|r| r <= 0.0));
                    if exhausted || paused {
                        out.push_restrict(RestrictReason::QuotaGateReached);
                        out.restricted_band = out.restricted_band.max(2);
                        out.dispatchable_now = false;
                        if let Some(ts) = q.paused_until_ms.filter(|&p| p > now_ms) {
                            out.note_until(ts, now_ms);
                        }
                        if let Some(ts) = q.reset_at_ms.filter(|&r| r > now_ms) {
                            out.note_until(ts, now_ms);
                        }
                        out.exclude_reason = Some(ExcludeReason::QuotaExhausted);
                        out.exclude_detail = Some(format!("model_group_quota_exhausted:{gk}"));
                        // Gemini quota exhaustion strictly forbids probeOne!
                        return;
                    }
                }
                if let Some(mc) = st.model_group_cooldowns.get(gk) {
                    if mc.until_ms > now_ms {
                        let is_quota = mc.reason.as_str() == "quota_exhausted";
                        if is_quota {
                            out.push_restrict(RestrictReason::QuotaGateReached);
                        } else {
                            out.push_restrict(RestrictReason::RateLimited429);
                        }
                        out.restricted_band = out.restricted_band.max(2);
                        out.dispatchable_now = false;
                        out.note_until(mc.until_ms, now_ms);
                        out.exclude_reason = Some(if is_quota {
                            ExcludeReason::QuotaExhausted
                        } else {
                            ExcludeReason::ModelCooldown
                        });
                        out.exclude_detail = Some(format!(
                            "model_group_cooldown:{gk};left_ms={}",
                            mc.until_ms.saturating_sub(now_ms)
                        ));
                        if !is_quota {
                            out.probe_eligible_until_ms = Some(mc.until_ms);
                            out.probe_in_flight = st.probe_in_flight;
                        }
                        return;
                    }
                }
            }
        }
    }
}

/// R9: structured transient-ban state at `now_ms` (`None` when the node is not banned). Built
/// from the node state alone, so a node excluded by `classify_node` reports it whichever check
/// excluded it first (a `user_action` hold is usually excluded by the credential lock itself).
pub fn transient_ban_explain(st: &NodeMutable, now_ms: u64) -> Option<TransientBanExplain> {
    let (recovery, until_ms, reason) = match st.transient_ban_phase(now_ms) {
        TransientBanPhase::Clear => return None,
        TransientBanPhase::Banned {
            until_ms: Some(until),
        } => match st.transient_ban_wait {
            Some(reason) => (BanRecoveryState::Waiting, Some(until), Some(reason)),
            None => (BanRecoveryState::Window, Some(until), None),
        },
        TransientBanPhase::Banned { until_ms: None } => match &st.transient_ban_hold {
            Some(TransientBanHold::Held(reason)) => (BanRecoveryState::Held, None, Some(*reason)),
            _ => (BanRecoveryState::Pending, None, None),
        },
        TransientBanPhase::HalfOpen { probe_ready: true } => {
            (BanRecoveryState::HalfOpenProbeReady, None, None)
        }
        TransientBanPhase::HalfOpen { .. } if st.ban_probe_in_flight() => {
            (BanRecoveryState::HalfOpenProbeInFlight, None, None)
        }
        TransientBanPhase::HalfOpen { .. } => (
            BanRecoveryState::HalfOpenThrottled,
            Some(
                st.ban_last_probe_at_ms
                    .saturating_add(BAN_PROBE_MIN_INTERVAL_MS),
            ),
            None,
        ),
    };
    Some(TransientBanExplain {
        cause: st.transient_ban_cause,
        recovery,
        until_ms,
        reason: reason.map(CompactString::const_new),
    })
}

/// Fill the shared-account concurrency view on `metrics` for Codex nodes when
/// `codex.quota.account_max_concurrency` is configured. Unset (`0`), a non-Codex node, or a
/// per-slot fallback key leaves both fields at `0`, so every saturation check behaves exactly
/// as before. An account at its cap makes `has_free_slot()` false with `ConcurrencyFull`,
/// which is the same reason/band/queueing a node at its own concurrency cap gets.
fn apply_account_concurrency(
    snap: &IndexedSnapshot,
    node: &BackendNodeConfig,
    accounts: Option<&AccountConcurrency>,
    metrics: &mut NodeMetricsSnapshot,
) {
    let cap = snap.raw.codex_quota.account_max_concurrency;
    if cap == 0 {
        return;
    }
    let Some(accounts) = accounts else {
        return;
    };
    let Some(key) = AccountConcurrency::shared_key(node) else {
        return;
    };
    metrics.account_in_flight = accounts.in_flight(&key);
    metrics.account_max_concurrency = cap;
}

/// Core classification helper given already-locked cold `NodeMutable` (or `None` when node has no runtime state yet).
#[allow(clippy::too_many_arguments)]
pub fn classify_node_with_state(
    snap: &IndexedSnapshot,
    pool: &PoolConfig,
    member: &PoolMemberConfig,
    node: &BackendNodeConfig,
    st_opt: Option<&NodeMutable>,
    req_opt: Option<&AcquireRequest>,
    continuing: bool,
    continuing_known_session: bool,
    continuing_own_session: bool,
    daily_ledger: Option<&DailySessionLedger>,
    daily_image_ledger: Option<&DailyImageLedger>,
    accounts: Option<&AccountConcurrency>,
    now_ms: u64,
) -> (NodeClassification, NodeMetricsSnapshot) {
    let mut cls = NodeClassification {
        availability_state: PoolAvailabilityState::Available,
        restricted: false,
        restrict_reasons: SmallVec::new(),
        unavailable_reasons: SmallVec::new(),
        restricted_band: 0,
        restriction_until_ms: None,
        dispatchable_now: true,
        stale_codex_credits: false,
        waitable_seats: false,
        exclude_reason: None,
        exclude_detail: None,
        live_reason: None,
        probe_eligible_until_ms: None,
        probe_in_flight: false,
        last_probe_at_ms: 0,
        ban_probe: false,
        transient_ban: st_opt.and_then(|st| transient_ban_explain(st, now_ms)),
    };

    let mut metrics = match st_opt {
        Some(st) => st.snapshot_metrics_at(&node.capacity, now_ms),
        None => NodeMetricsSnapshot {
            in_flight: 0,
            max_concurrency: node.capacity.max_concurrency,
            account_in_flight: 0,
            account_max_concurrency: 0,
            active_sessions: 0,
            occupied_seats: 0,
            oldest_idle_held_ms: 0,
            max_sessions: node.capacity.max_sessions,
            active_primary_sessions: 0,
            max_primary_sessions: node.capacity.max_primary_sessions.unwrap_or(0),
            recent_rpm: 0,
            max_rpm: node.capacity.max_rpm.unwrap_or(0),
            quota_util_5h_pct: 0.0,
            quota_util_7d_pct: 0.0,
            soonest_reset_at_ms: None,
            sink_seq: 0,
            kernel_busy: false,
            kernel_slots_full: false,
        },
    };
    metrics.kernel_slots_full &= !continuing_own_session;
    apply_account_concurrency(snap, node, accounts, &mut metrics);

    // --- 1. Hard Unavailable checks ---
    if !member.enabled {
        cls.push_unavailable(UnavailableReason::Disabled);
        cls.exclude_reason = Some(ExcludeReason::MemberDisabled);
        cls.live_reason = Some("disabled");
        return (cls, metrics);
    }
    if !node.enabled {
        cls.push_unavailable(UnavailableReason::Disabled);
        cls.exclude_reason = Some(ExcludeReason::NodeDisabled);
        cls.live_reason = Some("disabled");
        return (cls, metrics);
    }

    if let Some(st) = st_opt {
        if st.permanent_unschedulable {
            cls.push_unavailable(UnavailableReason::PermanentBan);
            cls.exclude_reason = Some(ExcludeReason::PermanentUnschedulable);
            cls.exclude_detail = Some(
                st.permanent_reason
                    .as_deref()
                    .unwrap_or("permanently unschedulable")
                    .to_owned(),
            );
            cls.live_reason = Some("permanent_ban");
            return (cls, metrics);
        }
        if !st.effective_schedulable() && !is_timed_all_api_keys_cooling(st) {
            cls.push_unavailable(classify_unschedulable_reason(
                st.effective_reason().as_deref(),
            ));
            cls.exclude_reason = Some(ExcludeReason::NotSchedulable);
            cls.exclude_detail = Some(
                st.effective_reason()
                    .as_deref()
                    .unwrap_or("unschedulable")
                    .to_owned(),
            );
            cls.live_reason = Some("unschedulable");
            return (cls, metrics);
        }
        if !st.proxy_ready {
            cls.push_unavailable(UnavailableReason::ProxyNotReady);
            cls.exclude_reason = Some(ExcludeReason::ProxyNotReady);
            cls.exclude_detail = Some("proxy_ready=false".to_owned());
            cls.live_reason = Some("proxy_not_ready");
            return (cls, metrics);
        }
        if !st.effective_crag_license_ok() {
            cls.push_unavailable(UnavailableReason::LicenseInvalid);
            cls.exclude_reason = Some(ExcludeReason::LicenseInvalid);
            cls.exclude_detail = Some("crag_license_ok=false".to_owned());
            cls.live_reason = Some("license_invalid");
            return (cls, metrics);
        }
        if !pool.required_runtime_capabilities.is_empty() {
            let missing: Vec<&str> = pool
                .required_runtime_capabilities
                .iter()
                .map(|cap| cap.as_str())
                .filter(|cap| !st.runtime_capabilities.get(*cap).copied().unwrap_or(false))
                .collect();
            if !missing.is_empty() {
                cls.push_unavailable(UnavailableReason::Offline);
                cls.exclude_reason = Some(ExcludeReason::CapabilityMismatch);
                cls.exclude_detail = Some(format!(
                    "missing required capabilities: {}",
                    missing.join(",")
                ));
                cls.live_reason = Some("missing_capability");
                return (cls, metrics);
            }
        }
    } else if !pool.required_runtime_capabilities.is_empty() {
        cls.push_unavailable(UnavailableReason::Offline);
        cls.exclude_reason = Some(ExcludeReason::CapabilityMismatch);
        cls.exclude_detail = Some(format!(
            "missing required capabilities: {}",
            pool.required_runtime_capabilities.join(",")
        ));
        cls.live_reason = Some("missing_capability");
        return (cls, metrics);
    }

    // Before every cooldown: until the account's next day no recovery lets this node take the
    // images, so it carries no recovery time to queue for and is never a probe candidate.
    if let Some(req) = req_opt
        && req.requested_image_count > 0
        && !req.is_admin_diagnostic
        && let Some(ledger) = daily_image_ledger
    {
        let quota_override = match st_opt {
            Some(s) if s.quota_override_live_authoritative => s.quota_override_live.as_ref(),
            _ => node.quota_override.as_ref(),
        };
        let limit = DailyImageLedger::resolve_limit(&snap.raw.codex_quota, node, quota_override);
        if limit > 0 {
            let used = ledger.effective_used(
                &DailyImageLedger::account_key(node),
                snap.daily_reset_timezone(),
                now_ms,
            );
            if used.saturating_add(req.requested_image_count) > limit {
                cls.restricted_band = 2;
                cls.dispatchable_now = false;
                cls.exclude_reason = Some(ExcludeReason::QuotaExhausted);
                cls.exclude_detail = Some(format!("daily_image_limit={used}/{limit}"));
                return (cls, metrics);
            }
        }
    }

    // R1/R2 transient ban (Timeout / Server5xx, 30s): Unavailable inside the window and while the
    // expiry is held; half-open (credential-health `Recovery::Probe`) admits exactly one probe.
    // Never probeOne-eligible: the window is fixed and the half-open probe is its own channel.
    if let Some(st) = st_opt {
        match st.transient_ban_phase(now_ms) {
            TransientBanPhase::Clear => {}
            TransientBanPhase::HalfOpen { probe_ready: true } => cls.ban_probe = true,
            phase => {
                let cause = st
                    .transient_ban_cause
                    .map(|c| c.as_str())
                    .unwrap_or("unknown");
                let detail = match phase {
                    TransientBanPhase::Banned {
                        until_ms: Some(until),
                    } => {
                        let effective_until = until.max(st.node_cooldown_until_ms);
                        cls.note_until(effective_until, now_ms);
                        let left_ms = until.saturating_sub(now_ms);
                        match st.transient_ban_wait {
                            // The ban window already elapsed and the expiry was extended to wait
                            // on an external condition: `left_ms` is that wait, not a remaining
                            // ban window, so the detail must name what the node is waiting for.
                            Some(wait) => format!(
                                "transient_ban(cause={cause},waiting={wait},left_ms={left_ms})"
                            ),
                            None => format!("transient_ban(cause={cause},left_ms={left_ms})"),
                        }
                    }
                    TransientBanPhase::HalfOpen { .. } => {
                        if st.ban_probe_in_flight() {
                            format!("transient_ban(cause={cause},half_open,probe_in_flight)")
                        } else {
                            let next = st
                                .ban_last_probe_at_ms
                                .saturating_add(BAN_PROBE_MIN_INTERVAL_MS);
                            cls.note_until(next, now_ms);
                            format!(
                                "transient_ban(cause={cause},half_open,probe_throttled_ms={})",
                                next.saturating_sub(now_ms)
                            )
                        }
                    }
                    _ => match &st.transient_ban_hold {
                        Some(TransientBanHold::Held(reason)) => {
                            format!("transient_ban(cause={cause},held={reason})")
                        }
                        _ => format!("transient_ban(cause={cause},expiry_pending)"),
                    },
                };
                cls.push_unavailable(UnavailableReason::HardFaultCooldown);
                cls.exclude_reason = Some(ExcludeReason::NodeCooldown);
                cls.exclude_detail = Some(detail);
                // Keep the panel-facing legacy reason stable; the detail carries `transient_ban`.
                cls.live_reason = Some("cooldown");
                return (cls, metrics);
            }
        }
    }

    // Check active node-level cooldown:
    // - hard fault (5xx / transport / timeout / auth_error) -> Unavailable (HardFaultCooldown / AuthDead),
    //   preserving all-cooled probeOne.
    // - quota_exhausted -> Available + Restricted(QuotaGateReached) (Gemini forbids probeOne).
    // - rate_limit_429 -> Available + Restricted(RateLimited429); overloaded_529 ->
    //   Available + Restricted(UpstreamOverloaded). probeOne allowed for both.
    if let Some(st) = st_opt {
        if st.node_cooldown_until_ms > now_ms {
            let reason_str = st.node_cooldown_reason.as_deref().unwrap_or("");
            let left = st.node_cooldown_until_ms.saturating_sub(now_ms);
            if reason_str == "quota_exhausted" {
                cls.push_restrict(RestrictReason::QuotaGateReached);
                cls.restricted_band = 2;
                cls.dispatchable_now = false;
                cls.note_until(st.node_cooldown_until_ms, now_ms);
                cls.exclude_reason = Some(ExcludeReason::NodeCooldown);
                cls.exclude_detail = Some(format!("cooldown_left_ms={left}"));
                let strict_no_probe = node.node_type == NodeType::GeminiEnv;
                if !strict_no_probe {
                    cls.probe_eligible_until_ms = Some(st.node_cooldown_until_ms);
                    cls.probe_in_flight = st.probe_in_flight;
                    cls.last_probe_at_ms = st.last_probe_at_ms;
                }
            } else if reason_str == "rate_limit_429" {
                cls.push_restrict(RestrictReason::RateLimited429);
                cls.restricted_band = 2;
                cls.dispatchable_now = false;
                cls.note_until(st.node_cooldown_until_ms, now_ms);
                cls.exclude_reason = Some(ExcludeReason::NodeCooldown);
                cls.exclude_detail = Some(format!("cooldown_left_ms={left}"));
                cls.probe_eligible_until_ms = Some(st.node_cooldown_until_ms);
                cls.probe_in_flight = st.probe_in_flight;
                cls.last_probe_at_ms = st.last_probe_at_ms;
            } else if reason_str == "overloaded_529" {
                cls.push_restrict(RestrictReason::UpstreamOverloaded);
                cls.restricted_band = 2;
                cls.dispatchable_now = false;
                cls.note_until(st.node_cooldown_until_ms, now_ms);
                cls.exclude_reason = Some(ExcludeReason::NodeCooldown);
                cls.exclude_detail = Some(format!("cooldown_left_ms={left}"));
                cls.probe_eligible_until_ms = Some(st.node_cooldown_until_ms);
                cls.probe_in_flight = st.probe_in_flight;
                cls.last_probe_at_ms = st.last_probe_at_ms;
            } else {
                let unavail = if reason_str == "auth_error" {
                    UnavailableReason::AuthDead
                } else if reason_str == "ban_suspected" {
                    UnavailableReason::BanSuspected
                } else {
                    UnavailableReason::HardFaultCooldown
                };
                cls.push_unavailable(unavail);
                cls.note_until(st.node_cooldown_until_ms, now_ms);
                cls.exclude_reason = Some(ExcludeReason::NodeCooldown);
                cls.exclude_detail = Some(format!("cooldown_left_ms={left}"));
                cls.live_reason = Some("cooldown");
                if unavail != UnavailableReason::AuthDead {
                    cls.probe_eligible_until_ms = Some(st.node_cooldown_until_ms);
                    cls.probe_in_flight = st.probe_in_flight;
                    cls.last_probe_at_ms = st.last_probe_at_ms;
                }
                return (cls, metrics);
            }
        }
    }

    // --- 2. Available node: evaluate Restrictions (stay in `Available`, sink to bottom) ---

    // 2a. Active hours rest (`active_hours_ok == false` or outside `active_hours_window`)
    let active_hours_flag_ok = st_opt.map(|s| s.active_hours_ok).unwrap_or(true);
    let effective_window: Option<&ActiveHoursWindow> = match st_opt {
        Some(s) if s.active_hours_window_live_authoritative => s.active_hours_window_live.as_ref(),
        _ => node.active_hours_window.as_ref(),
    };
    let (window_ok, window_next_ms) = effective_window
        .map(|w| evaluate_active_hours_window(w, now_ms))
        .unwrap_or((true, None));
    if !active_hours_flag_ok || !window_ok {
        cls.push_restrict(RestrictReason::ActiveHoursRest);
        cls.restricted_band = cls.restricted_band.max(2);
        cls.dispatchable_now = false;
        if let Some(next_ms) = window_next_ms {
            cls.note_until(next_ms, now_ms);
        }
        if cls.exclude_reason.is_none() {
            cls.exclude_reason = Some(ExcludeReason::InactiveHours);
            cls.exclude_detail = Some("outside active_hours".to_owned());
        }
    }

    // 2a2. OpenAI Codex degraded-model restriction (`openai-degraded` plugin).
    if st_opt.is_some_and(|st| openai_degraded_blocks(node, st, req_opt)) {
        cls.push_restrict(RestrictReason::OpenaiDegraded);
        cls.restricted_band = cls.restricted_band.max(2);
        cls.dispatchable_now = false;
        cls.probe_eligible_until_ms = None;
        if cls.exclude_reason.is_none() {
            cls.exclude_reason = Some(ExcludeReason::NotSchedulable);
            cls.exclude_detail = Some("openai_degraded".to_owned());
        }
    }

    // 2b. Temp unschedulable park window (quota park stays Available + Restricted(QuotaGateReached))
    let (park_until, park_reason) = match st_opt {
        Some(st) if st.temp_park_live_authoritative => (
            st.temp_unschedulable_until_ms,
            st.temp_unschedulable_reason.as_deref(),
        ),
        Some(st) => (
            st.temp_unschedulable_until_ms
                .or(node.temp_unschedulable_until_ms),
            st.temp_unschedulable_reason
                .as_deref()
                .or(node.temp_unschedulable_reason.as_deref()),
        ),
        None => (
            node.temp_unschedulable_until_ms,
            node.temp_unschedulable_reason.as_deref(),
        ),
    };
    if let Some(detail) = temp_park_detail_live(park_until, park_reason, now_ms) {
        if is_hard_non_quota_park_reason(park_reason) {
            cls.push_unavailable(classify_unschedulable_reason(park_reason));
            cls.exclude_reason = Some(ExcludeReason::NotSchedulable);
            cls.exclude_detail = Some(detail);
            cls.live_reason = Some("unschedulable");
            return (cls, metrics);
        }
        if matches!(
            park_reason,
            Some("all_api_keys_cooling" | crate::health::KERNEL_LOCAL_COOLDOWN_SIGNATURE)
        ) {
            cls.push_restrict(RestrictReason::RateLimited429);
        } else {
            cls.push_restrict(RestrictReason::QuotaGateReached);
        }
        cls.restricted_band = cls.restricted_band.max(2);
        cls.dispatchable_now = false;
        if let Some(until) = park_until {
            cls.note_until(until, now_ms);
        }
        if cls.exclude_reason.is_none() {
            cls.exclude_reason = Some(ExcludeReason::NotSchedulable);
            cls.exclude_detail = Some(detail);
        }
    }

    // 2c. Provider-native Quota Gates
    match node.node_type {
        NodeType::ClaudeVm => {
            if let Some(policy) = snap.raw.anthropic_quota.as_ref() {
                evaluate_anthropic_gates(
                    policy,
                    pool,
                    node,
                    st_opt,
                    &metrics,
                    req_opt,
                    continuing_known_session,
                    continuing_own_session,
                    daily_ledger,
                    now_ms,
                    &mut cls,
                );
            }
        }
        NodeType::GeminiEnv => {
            if let Some(st) = st_opt {
                evaluate_gemini_group_gates(st, req_opt, now_ms, &mut cls);
            }
        }
        NodeType::CodexVm | NodeType::ApiEndpoint => {
            if quota_soft_exhausted_with_state(
                node,
                st_opt,
                &metrics,
                &snap.raw.codex_quota,
                now_ms,
            ) {
                let (lim5, lim7, block5, block7) =
                    effective_codex_limits(node, st_opt, &snap.raw.codex_quota);
                cls.stale_codex_credits = node.node_type == NodeType::CodexVm
                    && cls.dispatchable_now
                    && !cls.ban_probe
                    && metrics.has_free_slot()
                    && codex_credit_expiry(node, st_opt).is_some_and(|exp| exp < now_ms);
                if park_reason == Some("all_api_keys_cooling") {
                    cls.push_restrict(RestrictReason::RateLimited429);
                } else {
                    cls.push_restrict(RestrictReason::QuotaGateReached);
                }
                cls.restricted_band = cls.restricted_band.max(2);
                // Defer this one rejection until the independent gates below have run.
                cls.dispatchable_now = cls.stale_codex_credits;
                let hit5 = block5 && metrics.quota_util_5h_pct >= lim5;
                let spent = codex_week_spent(node, metrics.quota_util_7d_pct);
                let hit7 = spent || (block7 && metrics.quota_util_7d_pct >= lim7);
                if spent {
                    cls.push_restrict(RestrictReason::Quota7dExhausted);
                }
                if let Some(st) = st_opt {
                    if hit5 {
                        if let Some(r5) = st.effective_quota_5h_reset_at_ms() {
                            cls.note_until(r5, now_ms);
                        }
                    }
                    if hit7 {
                        if let Some(r7) = st.effective_quota_7d_reset_at_ms() {
                            cls.note_until(r7, now_ms);
                        }
                    }
                }
                if cls.exclude_reason.is_none() {
                    cls.exclude_reason = Some(ExcludeReason::QuotaExhausted);
                    let mut reasons = Vec::new();
                    if hit5 {
                        reasons.push(format!(
                            "quota_5h={:.1}%>={lim5:.1}%(block=true)",
                            metrics.quota_util_5h_pct
                        ));
                    }
                    if hit7 {
                        reasons.push(format!(
                            "quota_7d={:.1}%>={lim7:.1}%(block=true)",
                            metrics.quota_util_7d_pct
                        ));
                    }
                    cls.exclude_detail = Some(reasons.join(","));
                }
            } else if node.node_type == NodeType::CodexVm
                && codex_new_sessions_blocked(node, st_opt, &metrics, &snap.raw.codex_quota, now_ms)
            {
                cls.push_restrict(RestrictReason::NewSessionsBlocked);
                if !continuing_own_session {
                    cls.restricted_band = cls.restricted_band.max(2);
                    cls.dispatchable_now = false;
                    if cls.exclude_reason.is_none() {
                        cls.exclude_reason = Some(ExcludeReason::NewSessionBlocked);
                        cls.exclude_detail = Some("codex_quota_new_session".to_owned());
                    }
                    if let Some(st) = st_opt {
                        let (_, _, block5, block7) =
                            effective_codex_limits(node, st_opt, &snap.raw.codex_quota);
                        let start = (snap.raw.codex_quota.new_session_ratio * 100.0) as f32;
                        if block5 && metrics.quota_util_5h_pct >= start {
                            cls.note_until(
                                st.effective_quota_5h_reset_at_ms().unwrap_or(0),
                                now_ms,
                            );
                        }
                        if block7 && metrics.quota_util_7d_pct >= start {
                            cls.note_until(
                                st.effective_quota_7d_reset_at_ms().unwrap_or(0),
                                now_ms,
                            );
                        }
                    }
                }
            }
        }
    }

    if node.node_type == NodeType::CodexVm && snap.raw.codex_quota.daily_session_limit > 0 {
        let tz = snap
            .raw
            .anthropic_quota
            .as_ref()
            .map(|q| q.quota.daily_session_gate.reset_timezone.as_str())
            .unwrap_or("UTC");
        evaluate_daily_gate(
            SessionGateLimits::daily_only(snap.raw.codex_quota.daily_session_limit),
            tz,
            pool,
            node,
            st_opt,
            req_opt,
            continuing_own_session,
            daily_ledger,
            now_ms,
            &mut cls,
        );
    }

    // 2d. Telemetry `host_memory_pressure` & `new_sessions_blocked` (with continuing exemptions!)
    if let Some(st) = st_opt {
        if st.host_memory_pressure {
            cls.push_restrict(RestrictReason::NewSessionsBlocked);
            if !continuing {
                cls.restricted_band = cls.restricted_band.max(2);
                cls.dispatchable_now = false;
                if cls.exclude_reason.is_none() {
                    cls.exclude_reason = Some(ExcludeReason::MemoryPressure);
                    cls.exclude_detail = Some("host_memory_pressure=true".to_owned());
                }
            }
        }
        if st.new_sessions_blocked {
            cls.push_restrict(RestrictReason::NewSessionsBlocked);
            if !continuing_known_session {
                cls.restricted_band = cls.restricted_band.max(2);
                cls.dispatchable_now = false;
                if cls.exclude_reason.is_none() {
                    cls.exclude_reason = Some(ExcludeReason::NewSessionBlocked);
                    cls.exclude_detail = Some("new_sessions_blocked=true".to_owned());
                }
            }
        }

        // 2e. Model & quota-group cooldowns (for concrete `req.model` + `quota_group`/`model_group`
        // in Stage 0, or any active model cooldown in `/live`)
        match req_opt {
            Some(req) => {
                if let Some(active) = active_model_cooldown(
                    st,
                    &req.model,
                    req.model_group.as_deref(),
                    req.quota_group.as_deref(),
                    now_ms,
                ) {
                    let left = active.until_ms.saturating_sub(now_ms);
                    let strict_no_probe =
                        node.node_type == NodeType::GeminiEnv && active.has_quota_exhausted;
                    if active.has_quota_exhausted {
                        if park_reason == Some("all_api_keys_cooling") {
                            cls.push_restrict(RestrictReason::RateLimited429);
                        } else {
                            cls.push_restrict(RestrictReason::QuotaGateReached);
                        }
                    } else {
                        cls.push_restrict(RestrictReason::RateLimited429);
                    }
                    cls.restricted_band = cls.restricted_band.max(2);
                    cls.dispatchable_now = false;
                    cls.note_until(active.until_ms, now_ms);
                    if cls.exclude_reason.is_none() {
                        cls.exclude_reason = Some(if strict_no_probe {
                            ExcludeReason::QuotaExhausted
                        } else {
                            ExcludeReason::ModelCooldown
                        });
                        cls.exclude_detail =
                            Some(format!("scope={};cooldown_left_ms={left}", active.scope));
                    }
                    if !strict_no_probe && cls.probe_eligible_until_ms.is_none() {
                        cls.probe_eligible_until_ms = Some(active.until_ms);
                        cls.probe_in_flight = st.probe_in_flight;
                        cls.last_probe_at_ms = st.last_probe_at_ms;
                    }
                }
            }
            None => {
                let mut earliest_mc: Option<u64> = None;
                let mut any_overloaded = false;
                for mc in st.model_cooldowns.values() {
                    if mc.until_ms > now_ms
                        && !crate::health::is_single_model_only_cooldown_reason(mc.reason.as_str())
                    {
                        earliest_mc = Some(match earliest_mc {
                            Some(prev) => prev.min(mc.until_ms),
                            None => mc.until_ms,
                        });
                        if mc.reason.as_str() == "overloaded_529" {
                            any_overloaded = true;
                        }
                    }
                }
                if let Some(until) = earliest_mc {
                    // 529-overload cooldowns read as upstream overload, not as a per-account
                    // 429; the panel badge must not say "429 限流" for provider overload.
                    cls.push_restrict(if any_overloaded {
                        RestrictReason::UpstreamOverloaded
                    } else {
                        RestrictReason::RateLimited429
                    });
                    cls.restricted_band = cls.restricted_band.max(2);
                    cls.dispatchable_now = false;
                    cls.note_until(until, now_ms);
                }
            }
        }
    }

    // 2f. Per-node model allowlist (request-level filter; never marks node restricted in `/live`)
    if let Some(req) = req_opt {
        if !skip_model_allowlist_for_wildcard_probe(req) {
            let allowlist: &[CompactString] = match st_opt {
                Some(st) if st.model_allowlist_live_authoritative => &st.model_allowlist_live,
                _ => &node.model_allowlist,
            };
            let allowed = match &req.api_key_scope.image_model_ids {
                Some(ids) => {
                    image_rules_match(allowlist, ids)
                        && !(node.node_type == NodeType::CodexVm
                            && st_opt.is_some_and(|st| {
                                st.plan_tier_live_authoritative
                                    && image_free_plan(st.plan_tier_override.as_deref())
                            }))
                }
                None => allowlist.is_empty() || model_matches_allowlist(allowlist, &req.model),
            };
            if !allowed {
                cls.dispatchable_now = false;
                if cls.exclude_reason.is_none() {
                    cls.exclude_reason = Some(ExcludeReason::ModelUnsupported);
                    cls.exclude_detail =
                        Some(format!("model '{}' not in node model_allowlist", req.model));
                }
            }
        }
    }

    if cls.stale_codex_credits {
        cls.stale_codex_credits = cls.dispatchable_now;
        cls.dispatchable_now = false;
    }

    // 2g. Soft restrictions (`restricted_band = 1`, dispatchable fallback ONLY after ALL unrestricted across ALL tiers):
    // - Soft 429 sink (`sink_seq > 0 && sink_is_rate_limit` without active cooldown; pre-commit timeout sink stays intra-tier)
    // - Legacy >=85% high-quota warning ONLY when no explicit provider quota policy governs the node
    //   (nodes with `anthropic_quota` / `codex_quota` / Gemini group policies are evaluated strictly from Web config above)
    let sink_is_rate_limit = st_opt.is_some_and(|st| st.sink_is_rate_limit);
    if metrics.sink_seq > 0 && sink_is_rate_limit {
        cls.push_restrict(RestrictReason::RateLimited429);
        cls.restricted_band = cls.restricted_band.max(1);
    }
    if !has_explicit_quota_policy(snap, node) && metrics.max_quota_pct() >= 85.0 {
        cls.push_restrict(RestrictReason::QuotaGateReached);
        cls.restricted_band = cls.restricted_band.max(1);
    }

    // 2h. Seats / concurrency / sessions / primary sessions / RPM / kernel_busy saturation.
    // Report each saturated condition with its own reason code instead of collapsing
    // them into one `seats_full` (a node with 1/20 seats and full concurrency is NOT
    // "seats full"). `seats_full` now means exactly the primary-session book is full
    // (`active_primary_sessions >= max_primary_sessions`, cap > 0) — 会话占位 in
    // panel wording; the physical sticky seat book keeps its own bookkeeping.
    if !metrics.has_free_slot() {
        let mut saturation = SmallVec::new();
        metrics.saturation_reasons(&mut saturation);
        debug_assert!(
            !saturation.is_empty(),
            "!has_free_slot() must yield at least one saturation reason"
        );
        for reason in saturation {
            cls.push_restrict(reason);
        }
        cls.restricted_band = cls.restricted_band.max(2);
        if cls.dispatchable_now {
            // Only capacity-saturated (not blocked by quota/cooldown/active_hours/new_sessions):
            // stays admitted for PoolAdmissionQueue waiting!
            cls.waitable_seats = true;
        }
    }

    // A model cooldown may have set probe eligibility after quota classification.
    if cls.probe_eligible_until_ms.is_some()
        && (cls
            .restrict_reasons
            .contains(&RestrictReason::OpenaiDegraded)
            || codex_probe_blocked(
                node,
                st_opt,
                &metrics,
                &snap.raw.codex_quota,
                continuing_own_session,
                now_ms,
            ))
    {
        cls.probe_eligible_until_ms = None;
    }
    // Live status (including seat frames) needs the weekly reset, not the first short
    // cooldown to expire. Request retries keep their normal earliest wakeup.
    if req_opt.is_none()
        && cls
            .restrict_reasons
            .contains(&RestrictReason::Quota7dExhausted)
    {
        cls.restriction_until_ms = st_opt.and_then(NodeMutable::effective_quota_7d_reset_at_ms);
    }
    (cls, metrics)
}

/// The gateway routes image-model bridges through `openai.images`, Skydive realtime WebRTC
/// desktop sessions through `openai.skydive`, and Codex native audio transcriptions through
/// `openai.transcriptions`; all three remain functional on Codex slots whose
/// `/backend-api/codex/responses` coding model was degraded (`openai-degraded`). Image inputs and
/// tool declarations on ordinary conversations keep their original protocol.
pub(crate) fn openai_degraded_blocks(
    node: &BackendNodeConfig,
    st: &NodeMutable,
    req: Option<&AcquireRequest>,
) -> bool {
    node.node_type == NodeType::CodexVm
        && st.openai_degraded_restricted
        && !req.is_some_and(|r| {
            r.is_admin_diagnostic
                || r.protocol == "openai.images"
                || r.protocol == "openai.skydive"
                || r.protocol == "openai.transcriptions"
        })
}

/// Unified SSOT classifier using lock-free `AtomicNodeFast` fast path when cold inspection is unnecessary.
#[allow(clippy::too_many_arguments)]
pub fn classify_node(
    snap: &IndexedSnapshot,
    pool: &PoolConfig,
    member: &PoolMemberConfig,
    node: &BackendNodeConfig,
    rt_opt: Option<&NodeRuntimeState>,
    req_opt: Option<&AcquireRequest>,
    continuing: bool,
    continuing_known_session: bool,
    continuing_own_session: bool,
    daily_ledger: Option<&DailySessionLedger>,
    daily_image_ledger: Option<&DailyImageLedger>,
    accounts: Option<&AccountConcurrency>,
    now_ms: u64,
) -> (NodeClassification, NodeMetricsSnapshot) {
    // Lock-free Stage 0 hot path: skip `NodeMutable` mutex completely when no cold flags/policies apply!
    if let (Some(rt), Some(req)) = (rt_opt, req_opt) {
        let needs_anthropic =
            node.node_type == NodeType::ClaudeVm && snap.raw.anthropic_quota.is_some();
        let needs_caps = !pool.required_runtime_capabilities.is_empty();
        let has_static_cold = (node.node_type == NodeType::CodexVm
            && (snap.raw.codex_quota.daily_session_limit > 0
                || (req.requested_image_count > 0 && snap.raw.codex_quota.daily_image_limit > 0)))
            || req.api_key_scope.image_model_ids.is_some()
            || node.temp_unschedulable_until_ms.is_some()
            || node.quota_override.is_some()
            || !node.model_allowlist.is_empty()
            || node.active_hours_window.is_some()
            || node.has_spendable_credits == Some(true);

        if member.enabled && node.enabled && !needs_anthropic && !needs_caps && !has_static_cold {
            let (_, _, _, flags) = rt.fast.load_packed();
            let cd_until = rt.fast.node_cooldown_until_ms.load(Ordering::Acquire);
            let earliest_held_exp = rt.fast.earliest_held_expiry_ms.load(Ordering::Acquire);
            if (flags
                & (HARD_UNAVAIL_FLAGS
                    | FLAG_INACTIVE_HOURS
                    | FLAG_HOST_MEM_PRESSURE
                    | FLAG_NEW_SESSIONS_BLOCKED
                    | COLD_INSPECT_FLAGS))
                == 0
                && cd_until <= now_ms
                && (earliest_held_exp == 0 || earliest_held_exp > now_ms)
            {
                let mut metrics = rt.fast.snapshot_metrics_fast(&node.capacity, now_ms);
                metrics.kernel_slots_full &= !continuing_own_session;
                apply_account_concurrency(snap, node, accounts, &mut metrics);
                let rpm_needs_prune = metrics.max_rpm > 0 && metrics.recent_rpm >= metrics.max_rpm;
                let has_policy = has_explicit_quota_policy(snap, node);
                if !rpm_needs_prune
                    && (has_policy || metrics.max_quota_pct() < 85.0)
                    && !quota_soft_exhausted_at(node, &metrics, &snap.raw.codex_quota, now_ms)
                    && !(node.node_type == NodeType::CodexVm
                        && codex_new_sessions_blocked(
                            node,
                            None,
                            &metrics,
                            &snap.raw.codex_quota,
                            now_ms,
                        ))
                {
                    let mut cls = NodeClassification {
                        availability_state: PoolAvailabilityState::Available,
                        restricted: false,
                        restrict_reasons: SmallVec::new(),
                        unavailable_reasons: SmallVec::new(),
                        restricted_band: 0,
                        restriction_until_ms: None,
                        dispatchable_now: true,
                        stale_codex_credits: false,
                        waitable_seats: false,
                        exclude_reason: None,
                        exclude_detail: None,
                        live_reason: None,
                        probe_eligible_until_ms: None,
                        probe_in_flight: false,
                        last_probe_at_ms: 0,
                        ban_probe: false,
                        transient_ban: None,
                    };
                    if metrics.sink_seq > 0 && (flags & FLAG_SINK_RATE_LIMIT) != 0 {
                        cls.push_restrict(RestrictReason::RateLimited429);
                        cls.restricted_band = cls.restricted_band.max(1);
                    }
                    if !metrics.has_free_slot() {
                        // Same per-condition breakdown as the cold path (2h): one reason
                        // per saturated conjunct, not a collapsed `seats_full`.
                        let mut saturation = SmallVec::new();
                        metrics.saturation_reasons(&mut saturation);
                        for reason in saturation {
                            cls.push_restrict(reason);
                        }
                        cls.restricted_band = cls.restricted_band.max(2);
                        cls.waitable_seats = true;
                    }
                    return (cls, metrics);
                }
            }
        }
    }

    match rt_opt {
        Some(rt) => {
            let st = rt.inner.lock();
            classify_node_with_state(
                snap,
                pool,
                member,
                node,
                Some(&st),
                req_opt,
                continuing,
                continuing_known_session,
                continuing_own_session,
                daily_ledger,
                daily_image_ledger,
                accounts,
                now_ms,
            )
        }
        None => classify_node_with_state(
            snap,
            pool,
            member,
            node,
            None,
            req_opt,
            continuing,
            continuing_known_session,
            continuing_own_session,
            daily_ledger,
            daily_image_ledger,
            accounts,
            now_ms,
        ),
    }
}

/// Filter pool members against all hard safety, authorization, tenant, model, health,
/// native provider quota, active-hours, and cooldown gates.
pub fn filter_members<'a>(
    snap: &'a IndexedSnapshot,
    pool: &PoolConfig,
    req: &AcquireRequest,
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    now_ms: u64,
) -> (Vec<AdmittedCandidate<'a>>, Vec<ExcludedEntry>) {
    filter_members_for(snap, pool, req, nodes, now_ms, None, None)
}

/// `filter_members` for a request whose conversation is already pinned to `continuing_node`.
pub fn filter_members_for<'a>(
    snap: &'a IndexedSnapshot,
    pool: &PoolConfig,
    req: &AcquireRequest,
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    now_ms: u64,
    continuing_node: Option<&NodeKey>,
    pool_last_probe_at_ms: Option<u64>,
) -> (Vec<AdmittedCandidate<'a>>, Vec<ExcludedEntry>) {
    let (admitted, excluded, _) = filter_members_detailed(
        snap,
        pool,
        req,
        nodes,
        None,
        now_ms,
        continuing_node,
        continuing_node,
        pool_last_probe_at_ms,
        true,
    );
    (admitted, excluded)
}

/// Detailed Stage 0 filter returning `(admitted, excluded, earliest_restricted_until_ms)`.
/// Uses the snapshot's pre-resolved `NodeRuntimeState` handles to avoid DashMap lookups on hot path.
#[allow(clippy::too_many_arguments)]
pub fn filter_members_detailed<'a>(
    snap: &'a IndexedSnapshot,
    pool: &PoolConfig,
    req: &AcquireRequest,
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    daily_ledger: Option<&DailySessionLedger>,
    now_ms: u64,
    continuing_node: Option<&NodeKey>,
    own_continuing_node: Option<&NodeKey>,
    pool_last_probe_at_ms: Option<u64>,
    collect_explain: bool,
) -> (Vec<AdmittedCandidate<'a>>, Vec<ExcludedEntry>, Option<u64>) {
    filter_members_detailed_with_recovery_window(
        snap,
        pool,
        req,
        nodes,
        daily_ledger,
        None,
        now_ms,
        continuing_node,
        own_continuing_node,
        pool_last_probe_at_ms,
        0,
        collect_explain,
        None,
    )
}

#[inline]
pub(crate) fn resolve_live_effective_weight_tier(
    member: &PoolMemberConfig,
    node: &BackendNodeConfig,
    node_rt: Option<&NodeRuntimeState>,
    now_ms: u64,
) -> u16 {
    if node.node_type == NodeType::CodexVm {
        let reset = node_rt.map(|rt| {
            rt.fast
                .codex_weight_reset_ms
                .load(std::sync::atomic::Ordering::Acquire)
        });
        return node.effective_base_weight_tier_at(reset, now_ms);
    }
    let live_reset_7d_at_ms = node_rt.and_then(NodeRuntimeState::live_quota_reset_7d_at_ms);
    member
        .weight_tier_override
        .unwrap_or_else(|| node.effective_base_weight_tier_at(live_reset_7d_at_ms, now_ms))
        .clamp(1, 10)
}

/// The issuing slot takes precedence over a text session or parent binding.
/// Apply the same constraint to pool admission and queued reservations.
pub(crate) fn bound_continuation_home<'a>(
    req: &'a AcquireRequest,
    continuing_node: Option<&'a NodeKey>,
) -> Option<&'a NodeKey> {
    if let Some(owner) = &req.codex_response_node {
        return Some(owner);
    }
    continuing_node.filter(|_| {
        req.is_tool_continuation
            && (req.input_audio
                || (req.model_family == ModelFamily::Openai && req.parent_session_id.is_some()))
    })
}

pub(crate) fn audio_exclusion(pool: &PoolConfig, node: &BackendNodeConfig) -> ExcludedEntry {
    ExcludedEntry {
        pool_id: pool.id.clone(),
        node: node.node_key.clone(),
        reason: ExcludeReason::ModelUnsupported,
        detail: crate::health::CODEX_AUDIO_UNSUPPORTED_SIGNATURE.to_owned(),
        transient_ban: None,
    }
}

/// Stage 0 filter that suppresses premature `probeOne` for cooldowns expiring within
/// `suppress_short_probe_window_ms` so requests enter `RecoveryWaitable` queuing cleanly.
#[allow(clippy::too_many_arguments)]
pub fn filter_members_detailed_with_recovery_window<'a>(
    snap: &'a IndexedSnapshot,
    pool: &PoolConfig,
    req: &AcquireRequest,
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    daily_ledger: Option<&DailySessionLedger>,
    daily_image_ledger: Option<&DailyImageLedger>,
    now_ms: u64,
    continuing_node: Option<&NodeKey>,
    own_continuing_node: Option<&NodeKey>,
    pool_last_probe_at_ms: Option<u64>,
    suppress_short_probe_window_ms: u64,
    collect_explain: bool,
    accounts: Option<&AccountConcurrency>,
) -> (Vec<AdmittedCandidate<'a>>, Vec<ExcludedEntry>, Option<u64>) {
    filter_members_for_selection(
        snap,
        pool,
        req,
        nodes,
        daily_ledger,
        daily_image_ledger,
        now_ms,
        continuing_node,
        own_continuing_node,
        pool_last_probe_at_ms,
        suppress_short_probe_window_ms,
        collect_explain,
        accounts,
        |_| {},
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn filter_members_for_selection<'a>(
    snap: &'a IndexedSnapshot,
    pool: &PoolConfig,
    req: &AcquireRequest,
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    daily_ledger: Option<&DailySessionLedger>,
    daily_image_ledger: Option<&DailyImageLedger>,
    now_ms: u64,
    continuing_node: Option<&NodeKey>,
    own_continuing_node: Option<&NodeKey>,
    pool_last_probe_at_ms: Option<u64>,
    suppress_short_probe_window_ms: u64,
    collect_explain: bool,
    accounts: Option<&AccountConcurrency>,
    mut stale_credits: impl FnMut(&BackendNodeConfig),
) -> (Vec<AdmittedCandidate<'a>>, Vec<ExcludedEntry>, Option<u64>) {
    let mut admitted = Vec::with_capacity(pool.members.len());
    let mut excluded = Vec::new();
    let mut cooled: Vec<CooledCandidate<'a>> = Vec::new();
    let mut earliest_until_ms: Option<u64> = None;

    let mut note_until = |ts_opt: Option<u64>| {
        if let Some(ts) = ts_opt.filter(|&t| t > now_ms) {
            earliest_until_ms = Some(match earliest_until_ms {
                Some(prev) => prev.min(ts),
                None => ts,
            });
        }
    };

    let continuation_home = bound_continuation_home(req, continuing_node);

    for member in &pool.members {
        if continuation_home.is_some_and(|home| *home != member.node_key) {
            continue;
        }
        if !member.enabled {
            if collect_explain {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: member.node_key.clone(),
                    reason: ExcludeReason::MemberDisabled,
                    detail: String::new(),
                    transient_ban: None,
                });
            }
            continue;
        }

        let Some(node) = snap.get_node(&member.node_key) else {
            if collect_explain {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: member.node_key.clone(),
                    reason: ExcludeReason::NodeMissing,
                    detail: "node missing from config snapshot".to_owned(),
                    transient_ban: None,
                });
            }
            continue;
        };

        if !node.enabled {
            if collect_explain {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::NodeDisabled,
                    detail: String::new(),
                    transient_ban: None,
                });
            }
            continue;
        }

        if req.exclude_nodes.contains(&node.node_key)
            || req.transient_tried_nodes.contains(&node.node_key)
        {
            if collect_explain {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::ExplicitExclude,
                    detail: "excluded by attempt history".to_owned(),
                    transient_ban: None,
                });
            }
            continue;
        }

        // Legacy per-node allowlist intersection
        if !key_allows_node(pool, node, req) {
            if collect_explain {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::KeyScopeFiltered,
                    detail: "not in api_key allowed_node_keys".to_owned(),
                    transient_ban: None,
                });
            }
            continue;
        }

        // Prevent built-in virtual pools (__virtual_*) from poaching nodes reserved by an
        // enabled custom pool with `exclusive_members = true`.
        if let Some(owner_pool) =
            snap.excluded_from_virtual_by_exclusive_pool(&pool.id, &node.node_key, req)
        {
            if collect_explain {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::KeyScopeFiltered,
                    detail: format!("reserved by exclusive pool '{owner_pool}'"),
                    transient_ban: None,
                });
            }
            continue;
        }

        // Tenant isolation
        if let Some(req_owner) = req.api_key_scope.owner_id.as_deref() {
            if tenant_owner_mismatch(
                Some(req_owner),
                req.api_key_scope.strict_tenant_only,
                node.owner_id.as_deref(),
            ) {
                if collect_explain {
                    excluded.push(ExcludedEntry {
                        pool_id: pool.id.clone(),
                        node: node.node_key.clone(),
                        reason: ExcludeReason::TenantMismatch,
                        detail: format!("tenant owner_id mismatch (key={req_owner})"),
                        transient_ban: None,
                    });
                }
                continue;
            }
        }

        let image_ids = req.api_key_scope.image_model_ids.as_deref();
        if image_ids.is_some_and(|ids| !image_request_matches(pool, member, node, req, ids)) {
            if collect_explain {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::KeyScopeFiltered,
                    detail: "image route outside authorized scope".to_owned(),
                    transient_ban: None,
                });
            }
            continue;
        }
        let check_legacy_models =
            image_ids.is_none() && !skip_model_allowlist_for_wildcard_probe(req);

        // Model allowlist on API key
        if check_legacy_models
            && !req.api_key_scope.allowed_models.is_empty()
            && !model_matches(&req.api_key_scope.allowed_models, &req.model)
        {
            if collect_explain {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::ModelUnsupported,
                    detail: format!("model '{}' not in api_key allowed_models", req.model),
                    transient_ban: None,
                });
            }
            continue;
        }

        // Model allowlist / tier policy on Pool
        if check_legacy_models
            && !pool.allowed_models.is_empty()
            && !model_matches_pool_allowlist(&pool.allowed_models, &req.model)
        {
            if collect_explain {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::ModelUnsupported,
                    detail: format!(
                        "model '{}' not in pool '{}' allowed_models",
                        req.model, pool.id
                    ),
                    transient_ban: None,
                });
            }
            continue;
        }

        if let Err(detail) = native_node_matches_request(node, req) {
            if collect_explain {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::CapabilityMismatch,
                    detail,
                    transient_ban: None,
                });
            }
            continue;
        }

        // Protocol compatibility on ApiEndpoint nodes (fail-closed on mismatch)
        if let Err(detail) = api_endpoint_matches_request(node, req) {
            if collect_explain {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::CapabilityMismatch,
                    detail,
                    transient_ban: None,
                });
            }
            continue;
        }

        // Model support on node
        if check_legacy_models
            && !node.supported_models.is_empty()
            && !model_matches(&node.supported_models, &req.model)
        {
            if collect_explain {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: ExcludeReason::ModelUnsupported,
                    detail: format!("node does not support model '{}'", req.model),
                    transient_ban: None,
                });
            }
            continue;
        }

        // A resource route can retain only a subset of the compiled pool's members.
        let node_rt = snap
            .get_node_rt(&node.node_key)
            .cloned()
            .or_else(|| nodes.get(&node.node_key).map(|r| Arc::clone(&r)));

        // A capability mismatch must never enter the all-cooled probeOne path.
        if req.input_audio
            && node.node_type == NodeType::CodexVm
            && node_rt
                .as_ref()
                .is_some_and(|rt| rt.inner.lock().audio_unsupported(&req.model, now_ms))
        {
            if collect_explain {
                excluded.push(audio_exclusion(pool, node));
            }
            continue;
        }

        let effective_weight_tier =
            resolve_live_effective_weight_tier(member, node, node_rt.as_deref(), now_ms);
        let sub_weight = member
            .sub_weight_override
            .unwrap_or(node.sub_weight)
            .clamp(1, 1000);

        let ledger_continuing = !req.session_id.is_empty()
            && (node.node_type != NodeType::CodexVm
                || snap.raw.codex_quota.daily_session_limit > 0)
            && daily_ledger.is_some_and(|l| {
                let acc_key = DailySessionLedger::account_key(node);
                let known = |k: &str| l.is_session_continuing_for_account(&acc_key, k, now_ms);
                known(&DailySessionLedger::request_session_key(
                    node.node_type,
                    req,
                    known,
                ))
            });
        let continuing = continuing_node == Some(&node.node_key);
        let continuing_known_session =
            continuing || ledger_continuing || req.continuing_node_keys.contains(&node.node_key);
        let continuing_own_session = own_continuing_node == Some(&node.node_key)
            || ledger_continuing
            || req.continuing_node_keys.contains(&node.node_key);

        let (cls, metrics) = classify_node(
            snap,
            pool,
            member,
            node,
            node_rt.as_deref(),
            Some(req),
            continuing,
            continuing_known_session,
            continuing_own_session,
            daily_ledger,
            daily_image_ledger,
            accounts,
            now_ms,
        );

        note_until(cls.restriction_until_ms);

        let build_cand = |is_probe_one: bool| AdmittedCandidate {
            node_key: node.node_key.clone(),
            node_type: node.node_type,
            node_id: node.node_id.clone(),
            provider: node.provider,
            effective_weight_tier,
            sub_weight,
            member_role: member.member_role,
            member_order: member.member_order,
            is_probe_one,
            is_ban_probe: cls.ban_probe && !is_probe_one,
            node_cfg: node,
            node_rt: node_rt.clone(),
            metrics,
            restricted_band: cls.restricted_band,
            restricted: cls.restricted,
            restrict_reasons: cls.restrict_reasons.clone(),
            restriction_until_ms: cls.restriction_until_ms,
            waitable_seats: cls.waitable_seats,
            continuing,
            continuing_known_session,
            continuing_own_session,
        };

        if !cls.dispatchable_now {
            if cls.stale_codex_credits {
                stale_credits(node);
            }
            let excluded_idx = excluded.len();
            if collect_explain || cls.probe_eligible_until_ms.is_some() {
                excluded.push(ExcludedEntry {
                    pool_id: pool.id.clone(),
                    node: node.node_key.clone(),
                    reason: cls.exclude_reason.unwrap_or(ExcludeReason::NotSchedulable),
                    detail: cls.exclude_detail.unwrap_or_default(),
                    transient_ban: cls.transient_ban,
                });
            }
            // A kernel-local cooldown takes no probe, whatever else made the node eligible.
            let probe_until = cls.probe_eligible_until_ms.filter(|_| {
                !node_rt.as_ref().is_some_and(|rt| {
                    let st = rt.inner.lock();
                    st.temp_unschedulable_reason.as_deref()
                        == Some(crate::health::KERNEL_LOCAL_COOLDOWN_SIGNATURE)
                        && st
                            .temp_unschedulable_until_ms
                            .is_some_and(|until| until > now_ms)
                })
            });
            if let Some(cd_until) = probe_until {
                let short_recoverable = suppress_short_probe_window_ms > 0
                    && cd_until <= now_ms.saturating_add(suppress_short_probe_window_ms);
                if !short_recoverable {
                    cooled.push(CooledCandidate {
                        candidate: build_cand(true),
                        cooldown_until_ms: cd_until,
                        probe_in_flight: cls.probe_in_flight,
                        last_probe_at_ms: cls.last_probe_at_ms,
                        excluded_idx,
                    });
                }
            }
            continue;
        }

        admitted.push(build_cand(false));
    }

    // All-cooled `probeOne`: release at most ONE cooled node (the soonest-expiring candidate
    // that does not already have a probe in flight and honors the 1000ms minimum probe interval)
    // when no healthy candidate remains (Gemini `quota_exhausted` never enters `cooled`).
    if admitted.is_empty() && !cooled.is_empty() {
        cooled.sort_by_key(|c| {
            (
                c.cooldown_until_ms,
                Reverse(c.candidate.effective_weight_tier),
                c.candidate.member_order,
            )
        });
        let pool_throttle_left_ms = pool_last_probe_at_ms
            .filter(|&ts| ts > 0)
            .map(|ts| PROBE_ONE_MIN_INTERVAL_MS.saturating_sub(now_ms.saturating_sub(ts)))
            .unwrap_or(0);
        if pool_throttle_left_ms > 0 {
            let target = cooled
                .iter()
                .find(|c| !c.probe_in_flight && c.candidate.metrics.has_free_slot())
                .or_else(|| cooled.iter().find(|c| !c.probe_in_flight))
                .unwrap_or(&cooled[0]);
            if let Some(entry) = excluded.get_mut(target.excluded_idx) {
                entry.detail.push_str(&format!(
                    "; probe_one_throttled(wait_ms={pool_throttle_left_ms})"
                ));
            }
        } else {
            let node_ready = |c: &&CooledCandidate<'_>| {
                !c.probe_in_flight
                    && (c.last_probe_at_ms == 0
                        || now_ms.saturating_sub(c.last_probe_at_ms) >= PROBE_ONE_MIN_INTERVAL_MS)
            };
            let chosen = cooled
                .iter()
                .find(|c| node_ready(c) && c.candidate.metrics.has_free_slot())
                .or_else(|| cooled.iter().find(node_ready));
            if let Some(chosen) = chosen {
                if let Some(entry) = excluded.get_mut(chosen.excluded_idx) {
                    entry.detail.push_str("; selected_for_probe_one");
                }
                admitted.push(chosen.candidate.clone());
            } else if let Some(throttled) = cooled.iter().find(|c| !c.probe_in_flight) {
                let wait_ms = PROBE_ONE_MIN_INTERVAL_MS
                    .saturating_sub(now_ms.saturating_sub(throttled.last_probe_at_ms));
                if let Some(entry) = excluded.get_mut(throttled.excluded_idx) {
                    entry
                        .detail
                        .push_str(&format!("; probe_one_throttled(wait_ms={wait_ms})"));
                }
            } else if let Some(entry) = excluded.get_mut(cooled[0].excluded_idx) {
                entry.detail.push_str("; probe_one_in_flight");
            }
        }
    }

    (admitted, excluded, earliest_until_ms)
}

fn key_allows_node(pool: &PoolConfig, node: &BackendNodeConfig, req: &AcquireRequest) -> bool {
    let scope = &req.api_key_scope;
    if !scope.resource_routes.is_empty() && req.jev_downgrade_pool_id.as_ref() == Some(&pool.id) {
        // The engine has verified the downgrade target. Trust extends to accounts only.
        return node.node_type != NodeType::ApiEndpoint
            || scope
                .resource_routes
                .iter()
                .any(|r| r.node_keys.contains(&node.node_key));
    }
    scope.allowed_node_keys.is_empty() || scope.allowed_node_keys.contains(&node.node_key)
}

/// Request-level static compatibility check (for `PoolAdmissionQueue` handoff filtering before taking node lock).
pub fn request_matches_static_node(
    pool: &PoolConfig,
    member: &PoolMemberConfig,
    node: &BackendNodeConfig,
    req: &AcquireRequest,
) -> bool {
    if !member.enabled || !node.enabled {
        return false;
    }
    if req.exclude_nodes.contains(&node.node_key)
        || req.transient_tried_nodes.contains(&node.node_key)
    {
        return false;
    }
    if !key_allows_node(pool, node, req) {
        return false;
    }
    if tenant_owner_mismatch(
        req.api_key_scope.owner_id.as_deref(),
        req.api_key_scope.strict_tenant_only,
        node.owner_id.as_deref(),
    ) {
        return false;
    }
    if let Some(ids) = &req.api_key_scope.image_model_ids {
        return image_request_matches(pool, member, node, req, ids);
    }
    let wildcard_probe = skip_model_allowlist_for_wildcard_probe(req);
    if !wildcard_probe
        && !req.api_key_scope.allowed_models.is_empty()
        && !model_matches(&req.api_key_scope.allowed_models, &req.model)
    {
        return false;
    }
    if !wildcard_probe
        && !pool.allowed_models.is_empty()
        && !model_matches_pool_allowlist(&pool.allowed_models, &req.model)
    {
        return false;
    }
    if native_node_matches_request(node, req).is_err() {
        return false;
    }
    if api_endpoint_matches_request(node, req).is_err() {
        return false;
    }
    if !wildcard_probe
        && !node.supported_models.is_empty()
        && !model_matches(&node.supported_models, &req.model)
    {
        return false;
    }
    true
}

pub const PLATFORM_OWNER_SENTINEL: &str = "__platform__";

#[inline]
pub fn tenant_owner_mismatch(
    req_owner: Option<&str>,
    strict_tenant_only: bool,
    node_owner: Option<&str>,
) -> bool {
    let Some(req_owner) = req_owner.filter(|s| !s.is_empty()) else {
        return false;
    };
    match node_owner.filter(|s| !s.is_empty()) {
        Some(no) => no != req_owner,
        None => req_owner != PLATFORM_OWNER_SENTINEL && strict_tenant_only,
    }
}

#[inline]
fn skip_model_allowlist_for_wildcard_probe(req: &AcquireRequest) -> bool {
    req.is_ephemeral_probe && req.no_queue && req.model.trim().is_empty()
}

#[inline]
fn is_timed_all_api_keys_cooling(st: &NodeMutable) -> bool {
    st.unschedulable_reason.as_deref() == Some("no_ready_api_key")
        && st.temp_unschedulable_reason.as_deref() == Some("all_api_keys_cooling")
        && st.temp_unschedulable_until_ms.is_some_and(|u| u > 0)
}

fn protocol_str_to_model_family(raw: &str) -> Option<ModelFamily> {
    let p = raw.trim().to_ascii_lowercase();
    if p.is_empty() {
        return None;
    }
    if p.contains("anthropic") || p.contains("claude") {
        Some(ModelFamily::Claude)
    } else if p.contains("openai")
        || p.contains("responses")
        || p.contains("chat")
        || p.contains("codex")
    {
        Some(ModelFamily::Openai)
    } else if p.contains("google") || p.contains("gemini") {
        Some(ModelFamily::Gemini)
    } else {
        None
    }
}

fn api_endpoint_protocol_family(node: &BackendNodeConfig) -> Option<ModelFamily> {
    if let Some(proto) = node
        .protocol
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return protocol_str_to_model_family(proto);
    }
    match node.provider {
        Provider::Anthropic => Some(ModelFamily::Claude),
        Provider::Openai => Some(ModelFamily::Openai),
        Provider::Google => Some(ModelFamily::Gemini),
        Provider::ApiCustom => None,
    }
}

fn request_target_family(req: &AcquireRequest) -> Option<ModelFamily> {
    if req.model_family != ModelFamily::Other {
        Some(req.model_family)
    } else {
        protocol_str_to_model_family(&req.protocol)
    }
}

fn api_endpoint_matches_request(
    node: &BackendNodeConfig,
    req: &AcquireRequest,
) -> Result<(), String> {
    if node.node_type != NodeType::ApiEndpoint {
        return Ok(());
    }
    let ep_fam = api_endpoint_protocol_family(node);
    let req_fam = request_target_family(req);
    match (ep_fam, req_fam) {
        (Some(ef), Some(rf)) if ef == rf => Ok(()),
        (Some(ef), Some(rf)) => Err(format!(
            "api_endpoint protocol '{}' ({}) incompatible with target {}",
            node.protocol.as_deref().unwrap_or(""),
            ef.as_str(),
            rf.as_str(),
        )),
        (None, Some(rf)) => Err(format!(
            "api_endpoint protocol '{}' unknown/missing for target {}",
            node.protocol.as_deref().unwrap_or(""),
            rf.as_str(),
        )),
        (Some(_), None) => Ok(()),
        (None, None) => Err(format!(
            "api_endpoint protocol '{}' unknown/missing",
            node.protocol.as_deref().unwrap_or(""),
        )),
    }
}

pub const POOL_MODEL_TOKEN_ANTHROPIC_NEW: &str = "@anthropic:new";
pub const POOL_MODEL_TOKEN_ANTHROPIC_LEGACY: &str = "@anthropic:legacy";

fn canonicalize_pool_model_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let bare = trimmed
        .rsplit('/')
        .find(|seg| !seg.is_empty())
        .unwrap_or(trimmed);
    let without_bracket = match bare.rfind('[') {
        Some(idx) if bare.ends_with(']') => bare[..idx].trim(),
        _ => bare.trim(),
    };
    let lower = without_bracket.to_ascii_lowercase();
    if lower.is_empty() {
        return String::new();
    }
    match lower.as_str() {
        "sonnet" => return "claude-sonnet-5-5".to_string(),
        "opus" => return "claude-opus-5".to_string(),
        "haiku" => return "claude-haiku-4-5-20251001".to_string(),
        "fable" => return "claude-fable-5".to_string(),
        "gemini-4-helium" => return "gemini-helium".to_string(),
        _ => {}
    }
    if let Some(rest) = lower.strip_prefix("gemini-4-helium-") {
        return format!("gemini-helium-{rest}");
    }
    if lower.starts_with("claude-") {
        let bytes = lower.as_bytes();
        let mut out = String::with_capacity(lower.len());
        for i in 0..bytes.len() {
            if bytes[i] == b'.'
                && i > 0
                && i + 1 < bytes.len()
                && bytes[i - 1].is_ascii_digit()
                && bytes[i + 1].is_ascii_digit()
            {
                out.push('-');
            } else {
                out.push(bytes[i] as char);
            }
        }
        return out;
    }
    lower
}

fn parse_short_version_digits(token: &str) -> Option<u32> {
    if !token.is_empty() && token.len() <= 2 && token.bytes().all(|b| b.is_ascii_digit()) {
        token.parse::<u32>().ok()
    } else {
        None
    }
}

fn is_alpha_family(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| b.is_ascii_lowercase())
}

fn parse_claude_model_identity(raw: &str) -> Option<(String, u32, u32)> {
    let canonical = canonicalize_pool_model_id(raw);
    let rest = canonical.strip_prefix("claude-")?;
    let tokens: Vec<&str> = rest.split('-').filter(|t| !t.is_empty()).collect();
    if tokens.len() < 2 {
        return None;
    }
    if is_alpha_family(tokens[0]) {
        if let Some(major) = parse_short_version_digits(tokens[1]) {
            let minor = tokens
                .get(2)
                .and_then(|t| parse_short_version_digits(t))
                .unwrap_or(0);
            return Some((tokens[0].to_string(), major, minor));
        }
    }
    if let Some(major) = parse_short_version_digits(tokens[0]) {
        if let (Some(minor), Some(family)) = (
            tokens.get(1).and_then(|t| parse_short_version_digits(t)),
            tokens.get(2).copied().filter(|t| is_alpha_family(t)),
        ) {
            return Some((family.to_string(), major, minor));
        }
        if is_alpha_family(tokens[1]) {
            return Some((tokens[1].to_string(), major, 0));
        }
    }
    None
}

/// Classify Anthropic model identifiers into `"new"` (`>= 5-5`) or `"legacy"` (`< 5-5`).
pub fn classify_anthropic_model_tier(model: &str) -> Option<&'static str> {
    let (_, major, minor) = parse_claude_model_identity(model)?;
    if major > 5 || (major == 5 && minor >= 5) {
        Some("new")
    } else {
        Some("legacy")
    }
}

fn canonicalize_gemini_helium_alias(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower == "gemini-4-helium" {
        Some("gemini-helium".to_owned())
    } else if let Some(rest) = lower.strip_prefix("gemini-4-helium-") {
        Some(format!("gemini-helium-{rest}"))
    } else if lower == "gemini-helium" || lower.starts_with("gemini-helium-") {
        Some(lower)
    } else {
        None
    }
}

pub fn model_matches(allowed: &[CompactString], model: &str) -> bool {
    let target_helium = canonicalize_gemini_helium_alias(model);
    allowed.iter().any(|m| {
        if m.as_str() == "*" || m.eq_ignore_ascii_case(model) {
            return true;
        }
        target_helium
            .as_deref()
            .is_some_and(|t| canonicalize_gemini_helium_alias(m).as_deref() == Some(t))
    })
}

/// Prefix-safe per-node `model_allowlist` matcher matching `slot-model-gate.mjs` rules
/// (never widens across differing Claude `(family, major, minor)` versions such as
/// `claude-sonnet-5` vs `5-5` or `claude-fable-5` vs `5-1`/`5-2`).
pub fn model_matches_allowlist(allowed: &[CompactString], model: &str) -> bool {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return true;
    }
    let m_canon = canonicalize_pool_model_id(trimmed);
    let m_id = parse_claude_model_identity(&m_canon);
    for raw in allowed {
        let item_canon = canonicalize_pool_model_id(raw);
        if item_canon.is_empty() {
            continue;
        }
        if item_canon == "*" || item_canon == m_canon {
            return true;
        }
        let item_id = parse_claude_model_identity(&item_canon);
        if let (Some(a), Some(b)) = (&m_id, &item_id) {
            if a != b {
                continue;
            }
        }
        if m_canon.starts_with(&format!("{item_canon}-"))
            || item_canon.starts_with(&format!("{m_canon}-"))
        {
            return true;
        }
    }
    false
}

/// Pool-level `allowed_models` matcher supporting `@anthropic:new`, `@anthropic:legacy`, `*`,
/// and prefix-safe explicit model IDs (empty allowlist = unrestricted).
pub fn model_matches_pool_allowlist(allowed: &[CompactString], model: &str) -> bool {
    let has_entries = allowed.iter().any(|s| !s.trim().is_empty());
    if !has_entries {
        return true;
    }
    let target = model.trim();
    if target.is_empty() {
        return false;
    }
    for raw in allowed {
        let entry = raw.trim();
        if entry.is_empty() {
            continue;
        }
        let lower = entry.to_ascii_lowercase();
        if lower == "*" {
            return true;
        }
        if lower == POOL_MODEL_TOKEN_ANTHROPIC_NEW {
            if classify_anthropic_model_tier(target) == Some("new") {
                return true;
            }
            continue;
        }
        if lower == POOL_MODEL_TOKEN_ANTHROPIC_LEGACY {
            if classify_anthropic_model_tier(target) == Some("legacy") {
                return true;
            }
            continue;
        }
        if model_matches_allowlist(std::slice::from_ref(raw), target) {
            return true;
        }
    }
    false
}

fn is_codex_node(node: &BackendNodeConfig) -> bool {
    node.node_type == NodeType::CodexVm || node.provider == Provider::Openai
}

fn ratio_to_pct(val: f64) -> f32 {
    let pct = if val > 1.0 { val } else { val * 100.0 };
    (pct as f32).clamp(0.0, 100.0)
}

fn effective_codex_limits(
    node: &BackendNodeConfig,
    st: Option<&NodeMutable>,
    policy: &CodexQuotaPolicy,
) -> (f32, f32, bool, bool) {
    if !is_codex_node(node) {
        return (
            CodexQuotaPolicy::LEGACY_FALLBACK_PCT,
            CodexQuotaPolicy::LEGACY_FALLBACK_PCT,
            true,
            true,
        );
    }
    let quota_override = match st {
        Some(s) if s.quota_override_live_authoritative => s.quota_override_live.as_ref(),
        _ => node.quota_override.as_ref(),
    };
    let lim5 = quota_override
        .and_then(|o| o.limit_5h)
        .map(ratio_to_pct)
        .unwrap_or_else(|| policy.limit_5h_percent());
    let lim7 = quota_override
        .and_then(|o| o.limit_7d)
        .map(ratio_to_pct)
        .unwrap_or_else(|| policy.limit_7d_percent());
    let block5 = quota_override.and_then(|o| o.block_on_5h).unwrap_or(true);
    let block7 = quota_override.and_then(|o| o.block_on_7d).unwrap_or(true);
    (lim5, lim7, block5, block7)
}

/// Mirrors `hasSpendableCodexCredits(vm, now)` (`codex-usage.mjs:164-169`):
/// a fresh reading (within `CODEX_CREDITS_TTL_MS`) with `has_credits || unlimited`
/// waives the 5h/7d quota window gates while keeping explicit 429 cooldowns authoritative.
pub(crate) fn codex_has_spendable_credits(
    node: &BackendNodeConfig,
    st: Option<&NodeMutable>,
    now_ms: u64,
) -> bool {
    is_codex_node(node) && codex_credit_expiry(node, st).is_some_and(|exp| now_ms <= exp)
}

pub(crate) fn codex_credit_expiry(
    node: &BackendNodeConfig,
    st: Option<&NodeMutable>,
) -> Option<u64> {
    let (spendable, expires_at_ms) = match st {
        Some(s) if s.has_spendable_credits_live.is_some() => (
            s.has_spendable_credits_live == Some(true),
            s.codex_credits_expires_at_ms,
        ),
        _ => (
            node.has_spendable_credits == Some(true),
            node.codex_credits_expires_at_ms,
        ),
    };
    expires_at_ms.filter(|&exp| spendable && exp > 0)
}

pub(crate) fn codex_probe_blocked(
    node: &BackendNodeConfig,
    st: Option<&NodeMutable>,
    metrics: &NodeMetricsSnapshot,
    policy: &CodexQuotaPolicy,
    continuing: bool,
    now_ms: u64,
) -> bool {
    node.node_type == NodeType::CodexVm
        && (quota_soft_exhausted_with_state(node, st, metrics, policy, now_ms)
            || (!continuing && codex_new_sessions_blocked(node, st, metrics, policy, now_ms)))
}

fn codex_new_sessions_blocked(
    node: &BackendNodeConfig,
    st: Option<&NodeMutable>,
    metrics: &NodeMetricsSnapshot,
    policy: &CodexQuotaPolicy,
    now_ms: u64,
) -> bool {
    if codex_has_spendable_credits(node, st, now_ms) {
        return false;
    }
    if !(0.3..=1.0).contains(&policy.new_session_ratio) {
        return false;
    }
    let (_, _, block5, block7) = effective_codex_limits(node, st, policy);
    let threshold = (policy.new_session_ratio * 100.0) as f32;
    (block5 && metrics.quota_util_5h_pct >= threshold)
        || (block7 && metrics.quota_util_7d_pct >= threshold)
}

fn quota_soft_exhausted_at(
    node: &BackendNodeConfig,
    metrics: &NodeMetricsSnapshot,
    policy: &CodexQuotaPolicy,
    now_ms: u64,
) -> bool {
    quota_soft_exhausted_with_state(node, None, metrics, policy, now_ms)
}

/// Per-slot thresholds control early cutoffs. A spent plan still needs spendable credits.
pub(crate) fn codex_week_spent(node: &BackendNodeConfig, used_pct: f32) -> bool {
    node.node_type == NodeType::CodexVm && used_pct >= 100.0
}

pub(crate) fn quota_soft_exhausted_with_state(
    node: &BackendNodeConfig,
    st: Option<&NodeMutable>,
    metrics: &NodeMetricsSnapshot,
    policy: &CodexQuotaPolicy,
    now_ms: u64,
) -> bool {
    if matches!(node.node_type, NodeType::ClaudeVm | NodeType::GeminiEnv) {
        return false;
    }
    if codex_has_spendable_credits(node, st, now_ms) {
        return false;
    }
    let (lim5, lim7, block5, block7) = effective_codex_limits(node, st, policy);
    codex_week_spent(node, metrics.quota_util_7d_pct)
        || (block5 && metrics.quota_util_5h_pct >= lim5)
        || (block7 && metrics.quota_util_7d_pct >= lim7)
}

fn temp_park_detail_live(until: Option<u64>, reason: Option<&str>, now_ms: u64) -> Option<String> {
    let until = until.filter(|u| *u > 0)?;
    if until <= now_ms {
        return None;
    }
    let reason = reason
        .filter(|r| !r.is_empty())
        .unwrap_or("temp_unschedulable");
    Some(format!("temp_park_until_ms={until};reason={reason}"))
}

pub(crate) enum LiveMemberState<'a> {
    /// Available node (either unrestricted or restricted-sunk): gets a valid 0-based `rank: Some(idx)`.
    Available(AdmittedCandidate<'a>),
    /// Unavailable node (`disabled`, `permanent_ban`, `auth_dead`, `offline`, `proxy_not_ready`,
    /// `license_invalid`, `hard_fault_cooldown`): `rank: None`, `restricted: false`.
    Unavailable {
        node_key: NodeKey,
        node_id: CompactString,
        tier: u16,
        sub_weight: u32,
        main_pool: Option<scheduler_proto::MainPoolKind>,
        metrics: NodeMetricsSnapshot,
        unavailable_reasons: SmallVec<[UnavailableReason; 4]>,
        legacy_reason: &'static str,
    },
}

/// Read-only, single-SSOT evaluation of a pool member's live 2-state status for `/internal/v1/live`.
pub(crate) fn evaluate_pool_member_live<'a>(
    snap: &'a IndexedSnapshot,
    pool: &PoolConfig,
    member: &PoolMemberConfig,
    nodes: &DashMap<NodeKey, Arc<NodeRuntimeState>>,
    daily_ledger: &DailySessionLedger,
    accounts: Option<&AccountConcurrency>,
    now_ms: u64,
) -> LiveMemberState<'a> {
    let base_tier = if member.node_type == NodeType::CodexVm {
        1
    } else {
        member.weight_tier_override.unwrap_or(5).clamp(1, 10)
    };
    let base_sub = member.sub_weight_override.unwrap_or(10).clamp(1, 1000);
    let Some(node) = snap.get_node(&member.node_key) else {
        let mut reasons = SmallVec::new();
        reasons.push(if !member.enabled {
            UnavailableReason::Disabled
        } else {
            UnavailableReason::Offline
        });
        return LiveMemberState::Unavailable {
            node_key: member.node_key.clone(),
            node_id: member.node_id.clone(),
            tier: base_tier,
            sub_weight: base_sub,
            main_pool: pool.resolved_main_pool(),
            metrics: NodeMetricsSnapshot::default(),
            unavailable_reasons: reasons,
            legacy_reason: if !member.enabled {
                "disabled"
            } else {
                "node_missing"
            },
        };
    };

    let rt = snap
        .get_node_rt(&node.node_key)
        .cloned()
        .or_else(|| nodes.get(&node.node_key).map(|r| Arc::clone(&r)));
    let effective_weight_tier =
        resolve_live_effective_weight_tier(member, node, rt.as_deref(), now_ms);
    let sub_weight = member
        .sub_weight_override
        .unwrap_or(node.sub_weight)
        .clamp(1, 1000);

    let (cls, metrics) = classify_node(
        snap,
        pool,
        member,
        node,
        rt.as_deref(),
        None,
        false,
        false,
        false,
        Some(daily_ledger),
        None,
        accounts,
        now_ms,
    );

    if cls.availability_state == PoolAvailabilityState::Unavailable {
        return LiveMemberState::Unavailable {
            node_key: node.node_key.clone(),
            node_id: node.node_id.clone(),
            tier: effective_weight_tier,
            sub_weight,
            main_pool: node
                .resolved_main_pool()
                .or_else(|| pool.resolved_main_pool()),
            metrics,
            unavailable_reasons: cls.unavailable_reasons,
            legacy_reason: cls.live_reason.unwrap_or("unschedulable"),
        };
    }

    LiveMemberState::Available(AdmittedCandidate {
        node_key: node.node_key.clone(),
        node_type: node.node_type,
        node_id: node.node_id.clone(),
        provider: node.provider,
        effective_weight_tier,
        sub_weight,
        member_role: member.member_role,
        member_order: member.member_order,
        is_probe_one: false,
        is_ban_probe: cls.ban_probe,
        node_cfg: node,
        node_rt: rt,
        metrics,
        restricted_band: cls.restricted_band,
        restricted: cls.restricted,
        restrict_reasons: cls.restrict_reasons,
        restriction_until_ms: cls.restriction_until_ms,
        waitable_seats: cls.waitable_seats,
        continuing: false,
        continuing_known_session: false,
        continuing_own_session: false,
    })
}

#[cfg(test)]
mod fable_7d_gate_tests {
    use super::*;
    use scheduler_proto::{
        ConfigSnapshot, NodeCapacityConfig, NodeTelemetryUpdate, WeightTierMode,
    };

    fn node(id: &str) -> BackendNodeConfig {
        BackendNodeConfig {
            node_key: CompactString::from(format!("claude_vm:{id}")),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(id),
            provider: Provider::Anthropic,
            protocol: None,
            owner_id: None,
            plan_tier: Some(CompactString::const_new("max")),
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 5,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: NodeCapacityConfig {
                max_concurrency: 4,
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
        }
    }

    fn snap_with(policy: AnthropicQuotaPolicy) -> IndexedSnapshot {
        IndexedSnapshot::from_config(ConfigSnapshot {
            config_version: 1,
            nodes: vec![],
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_claude__"),
                ..Default::default()
            }],
            anthropic_quota: Some(policy),
            ..Default::default()
        })
    }

    fn fable_req() -> AcquireRequest {
        AcquireRequest {
            model: CompactString::const_new("claude-fable-5-2"),
            is_fable_model: true,
            ..Default::default()
        }
    }

    fn opus_req() -> AcquireRequest {
        AcquireRequest {
            model: CompactString::const_new("claude-opus-5-5"),
            is_fable_model: false,
            ..Default::default()
        }
    }

    fn fable_window_full_state() -> Arc<NodeRuntimeState> {
        let state = Arc::new(NodeRuntimeState::new());
        state.apply_telemetry_synced(&NodeTelemetryUpdate {
            node_key: CompactString::const_new("claude_vm:f1"),
            quota_fable_util_7d_pct: Some(100.0),
            quota_util_7d_pct: Some(60.0),
            quota_util_5h_pct: Some(30.0),
            ..Default::default()
        });
        state
    }

    /// #4073: with `fable_7d_gate` on, a full Fable window stops Fable dispatches only;
    /// Opus on the same node keeps serving at its own 5h/7d levels.
    #[test]
    fn fable_window_full_gates_fable_only() {
        let mut policy = AnthropicQuotaPolicy::default();
        policy.quota.fable_7d_gate = true;
        let snap = snap_with(policy);
        let cfg = node("f1");
        let member = PoolMemberConfig {
            node_key: cfg.node_key.clone(),
            node_type: cfg.node_type,
            node_id: cfg.node_id.clone(),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 1,
        };
        let state = fable_window_full_state();
        let st = state.inner.lock();
        let st_ref = &*st;

        let (fable_cls, _) = classify_node_with_state(
            &snap,
            &snap.raw.pools[0],
            &member,
            &cfg,
            Some(st_ref),
            Some(&fable_req()),
            false,
            false,
            false,
            None,
            None,
            None,
            1_000,
        );
        assert!(
            !fable_cls.dispatchable_now
                && fable_cls
                    .restrict_reasons
                    .contains(&RestrictReason::QuotaGateReached),
            "fable request must be gated by the full fable window"
        );

        let (opus_cls, _) = classify_node_with_state(
            &snap,
            &snap.raw.pools[0],
            &member,
            &cfg,
            Some(st_ref),
            Some(&opus_req()),
            false,
            false,
            false,
            None,
            None,
            None,
            1_000,
        );
        assert!(
            opus_cls.dispatchable_now,
            "opus must keep serving at its own 5h/7d levels: {:?}",
            opus_cls.restrict_reasons
        );
    }

    /// Default off: the same full Fable window gates nothing by itself.
    #[test]
    fn fable_7d_gate_default_off_keeps_fable_dispatchable() {
        let snap = snap_with(AnthropicQuotaPolicy::default());
        let cfg = node("f1");
        let member = PoolMemberConfig {
            node_key: cfg.node_key.clone(),
            node_type: cfg.node_type,
            node_id: cfg.node_id.clone(),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: 1,
        };
        let state = fable_window_full_state();
        let st = state.inner.lock();
        let (cls, _) = classify_node_with_state(
            &snap,
            &snap.raw.pools[0],
            &member,
            &cfg,
            Some(&*st),
            Some(&fable_req()),
            false,
            false,
            false,
            None,
            None,
            None,
            1_000,
        );
        assert!(
            cls.dispatchable_now,
            "default off: fable stays dispatchable, got {:?}",
            cls.restrict_reasons
        );
    }
}

#[cfg(test)]
mod overload_reason_split_tests {
    use super::*;
    use scheduler_proto::{ConfigSnapshot, NodeCapacityConfig, WeightTierMode};

    fn codex_node(id: &str) -> BackendNodeConfig {
        BackendNodeConfig {
            node_key: CompactString::from(format!("codex_vm:{id}")),
            node_type: NodeType::CodexVm,
            node_id: CompactString::from(id),
            provider: Provider::Openai,
            protocol: None,
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 10,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: NodeCapacityConfig {
                max_concurrency: 2,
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
        }
    }

    fn snap_of(node: BackendNodeConfig) -> IndexedSnapshot {
        IndexedSnapshot::from_config(ConfigSnapshot {
            config_version: 1,
            nodes: vec![node.clone()],
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool-ol"),
                members: vec![PoolMemberConfig {
                    node_key: node.node_key.clone(),
                    node_type: node.node_type,
                    node_id: node.node_id.clone(),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                }],
                ..Default::default()
            }],
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn image_scope_is_identical_on_static_admission_jev_and_fallback_paths() {
        use scheduler_proto::{ApiKeyScope, ConfigSyncRequest};
        let mut node = codex_node("paid");
        node.plan_tier = Some("plus".into());
        node.owner_id = Some("tenant".into());
        let snapshot = "gpt-image-2-2026-04-21";
        node.model_allowlist = vec![snapshot.into()];
        node.supported_models = vec![snapshot.into()];
        let mut config = snap_of(node.clone()).raw;
        let mut fallback = config.pools[0].clone();
        fallback.id = "other".into();
        fallback.pool_role = PoolRole::Downgrade;
        config.pools.push(fallback);
        let pool = &mut config.pools[0];
        pool.allowed_models = vec![snapshot.into()];
        pool.fallback_pool_id = Some("other".into());
        let mut req = AcquireRequest {
            request_id: "image-1".into(),
            attempt_no: 1,
            model: "gpt-image-2".into(),
            model_family: ModelFamily::Openai,
            protocol: "openai.images".into(),
            no_queue: true,
            origin_pool_id: pool.id.clone(),
            ..Default::default()
        };
        req.api_key_scope = ApiKeyScope {
            api_key_id: "images".into(),
            pool_binding_mode: PoolBindingMode::StrictPool,
            allowed_node_keys: vec![node.node_key.clone()],
            allowed_pool_ids: vec![pool.id.clone()],
            default_pool_id: Some(pool.id.clone()),
            owner_id: node.owner_id.clone(),
            strict_tenant_only: true,
            allowed_models: vec![req.model.clone()],
            resource_routes: Vec::new(),
            image_model_ids: Some(vec![req.model.to_string(), snapshot.into()]),
        };
        let engine = crate::SchedulerEngine::new(Default::default());
        engine.sync_config(ConfigSyncRequest {
            config_version: 1,
            config_snapshot: config.clone(),
        });
        let check = |req: &AcquireRequest| {
            request_matches_static_node(&config.pools[0], &config.pools[0].members[0], &node, req)
        };
        assert!(check(&req));
        assert!(engine.explain(req.clone()).await.unwrap().ok);
        let invalid: [fn(&mut AcquireRequest); 8] = [
            |r| r.api_key_scope.image_model_ids = Some(vec![]),
            |r| r.api_key_scope.image_model_ids = Some(vec!["other".into()]),
            |r| r.api_key_scope.allowed_models = vec!["*".into()],
            |r| r.api_key_scope.allowed_node_keys.clear(),
            |r| r.api_key_scope.owner_id = Some("other".into()),
            |r| r.api_key_scope.allowed_pool_ids.push("other".into()),
            |r| r.jev_downgrade_pool_id = Some("other".into()),
            |r| r.model_family = ModelFamily::Gemini,
        ];
        for change in invalid {
            let mut bad = req.clone();
            change(&mut bad);
            assert!(!check(&bad));
            assert!(!engine.explain(bad).await.is_ok_and(|e| e.ok));
        }
        for kind in [
            NodeType::ApiEndpoint,
            NodeType::ClaudeVm,
            NodeType::GeminiEnv,
        ] {
            let mut other = node.clone();
            other.node_type = kind;
            let mut member = config.pools[0].members[0].clone();
            member.node_type = kind;
            assert!(!request_matches_static_node(
                &config.pools[0],
                &member,
                &other,
                &req
            ));
        }
        for rule in ["gpt-image", "gpt-image-2.6", "@anthropic:new", " "] {
            assert!(!image_rules_match(
                &[rule.into()],
                req.api_key_scope.image_model_ids.as_ref().unwrap()
            ));
        }
        config.pools[0].allowed_models = vec!["gpt-image".into()];
        engine.sync_config(ConfigSyncRequest {
            config_version: 2,
            config_snapshot: config,
        });
        let denied = engine.explain(req).await.unwrap();
        assert!(!denied.ok);
        assert!(
            denied
                .explain
                .excluded
                .iter()
                .all(|e| e.pool_id == "pool-ol")
        );
    }

    /// An `overloaded_529` node cooldown must badge as `UpstreamOverloaded`, never as the
    /// per-account `RateLimited429`, while `rate_limit_429` keeps its legacy badge. The
    /// panel reads these strings verbatim; conflating provider overload with account
    /// rate-limiting misdirects ops triage.
    #[test]
    fn node_cooldown_529_badges_upstream_overloaded_not_429() {
        let node = codex_node("ol-1");
        let snap = snap_of(node.clone());
        let pool = &snap.raw.pools[0];
        let now_ms: u64 = 1_000;

        for (reason, expect_overloaded) in [("overloaded_529", true), ("rate_limit_429", false)] {
            let state = Arc::new(NodeRuntimeState::new());
            {
                let mut st = state.inner.lock();
                st.node_cooldown_until_ms = now_ms + 60_000;
                st.node_cooldown_reason = Some(CompactString::const_new(reason));
                st.sync_fast(&state.fast);
            }
            let (cls, _) = classify_node_with_state(
                &snap,
                pool,
                &pool.members[0],
                &node,
                Some(&state.inner.lock()),
                None,
                false,
                false,
                false,
                None,
                None,
                None,
                now_ms,
            );
            assert!(cls.restricted, "{reason} must restrict");
            assert_eq!(
                cls.restrict_reasons
                    .contains(&RestrictReason::UpstreamOverloaded),
                expect_overloaded,
                "{reason}: UpstreamOverloaded presence must be {expect_overloaded}, got {:?}",
                cls.restrict_reasons
            );
            assert_eq!(
                cls.restrict_reasons
                    .contains(&RestrictReason::RateLimited429),
                !expect_overloaded,
                "{reason}: RateLimited429 presence must be {}",
                !expect_overloaded
            );
        }
    }
}

#[cfg(test)]
mod api_endpoint_protocol_tests {
    use super::*;
    use scheduler_proto::{ConfigSnapshot, NodeCapacityConfig, WeightTierMode};

    fn api_node(
        id: &str,
        provider: Provider,
        protocol: Option<&str>,
        supported_models: Vec<&str>,
    ) -> BackendNodeConfig {
        BackendNodeConfig {
            node_key: CompactString::from(format!("api_endpoint:{id}")),
            node_type: NodeType::ApiEndpoint,
            node_id: CompactString::from(id),
            provider,
            protocol: protocol.map(CompactString::from),
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 5,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: supported_models
                .into_iter()
                .map(CompactString::from)
                .collect(),
            capacity: NodeCapacityConfig::default(),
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
        }
    }

    fn acq_req(model: &str, model_family: ModelFamily, protocol: &str) -> AcquireRequest {
        AcquireRequest {
            request_id: CompactString::const_new("req-1"),
            attempt_no: 1,
            controller_epoch: CompactString::const_new("ep1"),
            min_config_version: 0,
            origin_pool_id: CompactString::const_new("pool_1"),
            jev_downgrade_pool_id: None,
            api_key_scope: Default::default(),
            model: CompactString::from(model),
            model_family,
            protocol: CompactString::from(protocol),
            machine_id: None,
            session_id: CompactString::const_new("sess-1"),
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
        }
    }

    #[test]
    fn api_endpoint_rejects_cross_protocol_and_enforces_supported_models() {
        let gem_ep = api_node("goog-1", Provider::Google, Some("gemini"), vec![]);
        let ant_ep = api_node(
            "anth-1",
            Provider::Anthropic,
            Some("anthropic"),
            vec!["claude-sonnet-4-6"],
        );
        let unknown_ep = api_node("unk-1", Provider::ApiCustom, None, vec![]);

        let pool = PoolConfig {
            id: CompactString::const_new("pool_1"),
            members: vec![
                PoolMemberConfig {
                    node_key: gem_ep.node_key.clone(),
                    node_type: NodeType::ApiEndpoint,
                    node_id: gem_ep.node_id.clone(),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 0,
                },
                PoolMemberConfig {
                    node_key: ant_ep.node_key.clone(),
                    node_type: NodeType::ApiEndpoint,
                    node_id: ant_ep.node_id.clone(),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                },
                PoolMemberConfig {
                    node_key: unknown_ep.node_key.clone(),
                    node_type: NodeType::ApiEndpoint,
                    node_id: unknown_ep.node_id.clone(),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 2,
                },
            ],
            ..Default::default()
        };
        let snap = IndexedSnapshot::from_config(ConfigSnapshot {
            config_version: 1,
            pools: vec![pool.clone()],
            nodes: vec![gem_ep.clone(), ant_ep.clone(), unknown_ep.clone()],
            ..Default::default()
        });
        let nodes = DashMap::new();

        // 1. Native Anthropic request -> admits ant_ep, rejects gem_ep & unknown_ep (fail-closed)
        let req_claude = acq_req("claude-sonnet-4-6", ModelFamily::Claude, "anthropic");
        let (adm, excl) = filter_members(&snap, &snap.raw.pools[0], &req_claude, &nodes, 1_000);
        assert_eq!(adm.len(), 1);
        assert_eq!(adm[0].node_key, "api_endpoint:anth-1");
        assert!(
            excl.iter().any(|e| e.node == "api_endpoint:goog-1"
                && e.reason == ExcludeReason::CapabilityMismatch)
        );
        assert!(excl.iter().any(
            |e| e.node == "api_endpoint:unk-1" && e.reason == ExcludeReason::CapabilityMismatch
        ));
        assert!(!request_matches_static_node(
            &pool,
            &pool.members[0],
            &gem_ep,
            &req_claude
        ));
        assert!(request_matches_static_node(
            &pool,
            &pool.members[1],
            &ant_ep,
            &req_claude
        ));

        // 2. Cross-protocol Anthropic -> Gemini (inbound_proto="anthropic", model_family=Gemini)
        //    must admit gem_ep (empty supported_models = wildcard for protocol) and reject ant_ep!
        let req_cross_gem = acq_req("gemini-2.5-pro", ModelFamily::Gemini, "anthropic");
        let (adm2, _) = filter_members(&snap, &snap.raw.pools[0], &req_cross_gem, &nodes, 1_000);
        assert_eq!(adm2.len(), 1);
        assert_eq!(adm2[0].node_key, "api_endpoint:goog-1");

        // 3. Same protocol ("anthropic") with unsupported model -> rejected by supported_models
        let req_other_claude = acq_req("claude-opus-4-6", ModelFamily::Claude, "anthropic");
        let (adm3, excl3) =
            filter_members(&snap, &snap.raw.pools[0], &req_other_claude, &nodes, 1_000);
        assert!(adm3.is_empty());
        assert!(excl3.iter().any(
            |e| e.node == "api_endpoint:anth-1" && e.reason == ExcludeReason::ModelUnsupported
        ));

        // 4. Custom model (`ModelFamily::Other`) arriving on dotted `anthropic.messages`
        //    must still enforce inbound protocol compatibility and reject `goog-1`.
        let ant_wild = api_node("anth-wild", Provider::Anthropic, Some("anthropic"), vec![]);
        let snap_custom = IndexedSnapshot::from_config(ConfigSnapshot {
            config_version: 2,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_custom"),
                members: vec![
                    PoolMemberConfig {
                        node_key: gem_ep.node_key.clone(),
                        node_type: NodeType::ApiEndpoint,
                        node_id: gem_ep.node_id.clone(),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 0,
                    },
                    PoolMemberConfig {
                        node_key: ant_wild.node_key.clone(),
                        node_type: NodeType::ApiEndpoint,
                        node_id: ant_wild.node_id.clone(),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    },
                ],
                ..Default::default()
            }],
            nodes: vec![gem_ep, ant_wild],
            ..Default::default()
        });
        let req_custom = acq_req("custom-model", ModelFamily::Other, "anthropic.messages");
        let (adm4, excl4) = filter_members(
            &snap_custom,
            &snap_custom.raw.pools[0],
            &req_custom,
            &nodes,
            1_000,
        );
        assert_eq!(adm4.len(), 1);
        assert_eq!(adm4[0].node_key, "api_endpoint:anth-wild");
        assert!(excl4.iter().any(|e| {
            e.node == "api_endpoint:goog-1" && e.reason == ExcludeReason::CapabilityMismatch
        }));

        // 5. Wildcard ephemeral explain probe (`is_ephemeral_probe: true, no_queue: true, model: ""`,
        //    e.g. GET /v1/usage) must admit matching-protocol nodes even when supported_models,
        //    allowed_models, and per-node model_allowlist are non-empty, while stateless
        //    `is_ephemeral_probe: true, no_queue: false, model: ""` stays fail-closed.
        let mut ant_allowlist = api_node(
            "anth-allow",
            Provider::Anthropic,
            Some("anthropic"),
            vec!["claude-sonnet-4-6"],
        );
        ant_allowlist.model_allowlist = vec![CompactString::const_new("claude-sonnet-4-6")];
        let snap_probe = IndexedSnapshot::from_config(ConfigSnapshot {
            config_version: 3,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_probe"),
                members: vec![
                    PoolMemberConfig {
                        node_key: CompactString::const_new("api_endpoint:goog-1"),
                        node_type: NodeType::ApiEndpoint,
                        node_id: CompactString::const_new("goog-1"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 0,
                    },
                    PoolMemberConfig {
                        node_key: ant_allowlist.node_key.clone(),
                        node_type: NodeType::ApiEndpoint,
                        node_id: ant_allowlist.node_id.clone(),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    },
                ],
                ..Default::default()
            }],
            nodes: vec![
                api_node("goog-1", Provider::Google, Some("gemini"), vec![]),
                ant_allowlist,
            ],
            ..Default::default()
        });
        let mut req_usage_probe = acq_req("", ModelFamily::Claude, "anthropic");
        req_usage_probe.is_ephemeral_probe = true;
        req_usage_probe.no_queue = true;
        req_usage_probe.api_key_scope.allowed_models =
            vec![CompactString::const_new("claude-sonnet-4-6")];
        let (adm5, excl5) = filter_members(
            &snap_probe,
            &snap_probe.raw.pools[0],
            &req_usage_probe,
            &nodes,
            1_000,
        );
        assert_eq!(adm5.len(), 1);
        assert_eq!(adm5[0].node_key, "api_endpoint:anth-allow");
        assert!(excl5.iter().any(|e| {
            e.node == "api_endpoint:goog-1" && e.reason == ExcludeReason::CapabilityMismatch
        }));

        let mut req_stateless_empty = acq_req("", ModelFamily::Claude, "anthropic");
        req_stateless_empty.is_ephemeral_probe = true;
        req_stateless_empty.no_queue = false;
        let (adm6, _) = filter_members(
            &snap_probe,
            &snap_probe.raw.pools[0],
            &req_stateless_empty,
            &nodes,
            1_000,
        );
        assert!(adm6.is_empty());
    }

    #[test]
    fn codex_spendable_credits_waive_5h_7d_quota_gates_until_ttl_expiry() {
        let now = 1_700_000_000_000u64;
        let credits_exp = now + scheduler_proto::CODEX_CREDITS_TTL_MS;

        let mut node = BackendNodeConfig {
            node_key: CompactString::const_new("codex_vm:c-credits-1"),
            node_type: NodeType::CodexVm,
            node_id: CompactString::const_new("c-credits-1"),
            provider: Provider::Openai,
            protocol: Some(CompactString::const_new("openai_responses")),
            owner_id: None,
            plan_tier: Some(CompactString::const_new("plus")),
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 10,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: NodeCapacityConfig {
                max_concurrency: 2,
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
        };

        let make_snap = |n: BackendNodeConfig| {
            IndexedSnapshot::from_config(ConfigSnapshot {
                config_version: 1,
                nodes: vec![n],
                pools: vec![PoolConfig {
                    id: CompactString::const_new("pool-codex"),
                    members: vec![PoolMemberConfig {
                        node_key: CompactString::const_new("codex_vm:c-credits-1"),
                        node_type: NodeType::CodexVm,
                        node_id: CompactString::const_new("c-credits-1"),
                        enabled: true,
                        member_role: MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            })
        };

        let snap = make_snap(node.clone());
        let nodes: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();
        let state = Arc::new(NodeRuntimeState::new());
        state.apply_telemetry_synced(&scheduler_proto::NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            quota_util_5h_pct: Some(100.0),
            quota_util_7d_pct: Some(100.0),
            quota_reset_5h_at_ms: Some(Some(now + 3_600_000)),
            quota_reset_7d_at_ms: Some(Some(now + 86_400_000)),
            ..Default::default()
        });
        nodes.insert(node.node_key.clone(), Arc::clone(&state));

        let req = acq_req("gpt-5.4", ModelFamily::Openai, "openai_responses");

        // 1. Without credits, 100% 5h/7d excludes the slot.
        let (adm0, excl0) = filter_members(&snap, &snap.raw.pools[0], &req, &nodes, now);
        assert!(adm0.is_empty());
        assert!(
            excl0
                .iter()
                .any(|e| e.node == node.node_key && e.reason == ExcludeReason::QuotaExhausted)
        );

        // 2. With fresh live spendable credits, 5h/7d soft quota gate is waived.
        state.apply_telemetry_scoped_synced(
            &scheduler_proto::NodeTelemetryUpdate {
                node_key: node.node_key.clone(),
                has_spendable_credits: Some(true),
                codex_credits_expires_at_ms: Some(Some(credits_exp)),
                codex_credits_balance: Some(Some(CompactString::const_new("15.00"))),
                ..Default::default()
            },
            false,
            scheduler_proto::TelemetrySource::DataPlane,
        );
        let (adm1, _) = filter_members(&snap, &snap.raw.pools[0], &req, &nodes, now + 10_000);
        assert_eq!(adm1.len(), 1);
        assert_eq!(adm1[0].node_key, node.node_key);
        {
            let st_ref = state.inner.lock();
            let snap_m = st_ref.snapshot_metrics_at(&node.capacity, now + 10_000);
            assert!(!codex_probe_blocked(
                &node,
                Some(&st_ref),
                &snap_m,
                &snap.raw.codex_quota,
                false,
                now + 10_000,
            ));
        }

        // 3. Once the 10-minute credits TTL expires, the 5h/7d gate resumes blocking.
        let (adm2, excl2) =
            filter_members(&snap, &snap.raw.pools[0], &req, &nodes, credits_exp + 1);
        assert!(adm2.is_empty());
        assert!(
            excl2
                .iter()
                .any(|e| e.node == node.node_key && e.reason == ExcludeReason::QuotaExhausted)
        );

        // 4. Explicit 429 cooldown is still enforced even while credits are fresh
        //    (node enters `ExcludeReason::NodeCooldown`; only all-cooled `probeOne` may probe it).
        {
            let mut st_mut = state.inner.lock();
            st_mut.node_cooldown_until_ms = now + 120_000;
            st_mut.node_cooldown_reason = Some(CompactString::const_new("rate_limit_429"));
            st_mut.probe_in_flight = true;
            st_mut.sync_fast(&state.fast);
        }
        let (adm3, excl3) = filter_members(&snap, &snap.raw.pools[0], &req, &nodes, now + 10_000);
        assert!(adm3.is_empty());
        assert!(
            excl3
                .iter()
                .any(|e| e.node == node.node_key && e.reason == ExcludeReason::NodeCooldown)
        );

        // 5. Static config credits also waive 5h/7d before any live telemetry arrives.
        node.has_spendable_credits = Some(true);
        node.codex_credits_expires_at_ms = Some(credits_exp);
        let snap_static = make_snap(node.clone());
        let nodes_static: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();
        let st_static_arc = Arc::new(NodeRuntimeState::new());
        st_static_arc.apply_telemetry_synced(&scheduler_proto::NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            quota_util_5h_pct: Some(100.0),
            quota_util_7d_pct: Some(100.0),
            quota_reset_5h_at_ms: Some(Some(now + 3_600_000)),
            quota_reset_7d_at_ms: Some(Some(now + 86_400_000)),
            ..Default::default()
        });
        nodes_static.insert(node.node_key.clone(), st_static_arc);
        let (adm4, _) = filter_members(
            &snap_static,
            &snap_static.raw.pools[0],
            &req,
            &nodes_static,
            now + 5_000,
        );
        assert_eq!(adm4.len(), 1);
    }

    #[test]
    fn openai_degraded_restricts_regular_keys_while_exempting_diagnostics_and_image_keys() {
        let now = 1_770_000_000_000u64;
        let node = BackendNodeConfig {
            node_key: CompactString::const_new("codex_vm:vm-deg"),
            node_type: NodeType::CodexVm,
            node_id: CompactString::const_new("vm-deg"),
            provider: Provider::Openai,
            protocol: Some(CompactString::const_new("openai_responses")),
            owner_id: None,
            plan_tier: Some(CompactString::const_new("plus")),
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 5,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: NodeCapacityConfig {
                max_concurrency: 4,
                max_sessions: 8,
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
        };
        let pool = PoolConfig {
            id: CompactString::const_new("pool-img"),
            name: "Image Pool".into(),
            provider_scope: ProviderScope::Openai,
            enabled: true,
            members: vec![PoolMemberConfig {
                node_key: node.node_key.clone(),
                node_type: NodeType::CodexVm,
                node_id: node.node_id.clone(),
                enabled: true,
                member_role: MemberRole::Active,
                weight_tier_override: None,
                sub_weight_override: None,
                prompt_mask_override: None,
                member_order: 0,
            }],
            ..Default::default()
        };
        let snap = IndexedSnapshot::from_config(ConfigSnapshot {
            config_version: 1,
            pools: vec![pool.clone()],
            nodes: vec![node.clone()],
            ..Default::default()
        });
        let nodes: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();
        let rt = Arc::new(NodeRuntimeState::new());
        rt.apply_telemetry_synced(&scheduler_proto::NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            openai_degraded_restricted: Some(true),
            ..Default::default()
        });
        nodes.insert(node.node_key.clone(), Arc::clone(&rt));

        // 1. `/live` snapshot (`req_opt = None`) keeps node Available + Restricted(`OpenaiDegraded`).
        let (live_cls, _) = classify_node(
            &snap,
            &snap.raw.pools[0],
            &snap.raw.pools[0].members[0],
            &node,
            Some(&rt),
            None,
            false,
            false,
            false,
            None,
            None,
            None,
            now,
        );
        assert_eq!(
            live_cls.availability_state,
            PoolAvailabilityState::Available
        );
        assert!(live_cls.restricted);
        assert_eq!(
            live_cls.restrict_reasons.as_slice(),
            &[RestrictReason::OpenaiDegraded]
        );
        assert!(!live_cls.dispatchable_now);

        // 2. Regular standard API key traffic is excluded.
        let mut regular_req = acq_req("gpt-6.3-astra", ModelFamily::Openai, "openai.responses");
        regular_req.origin_pool_id = pool.id.clone();
        regular_req.api_key_scope.default_pool_id = Some(pool.id.clone());
        regular_req.api_key_scope.allowed_pool_ids = vec![pool.id.clone()];
        let (adm_reg, excl_reg) =
            filter_members(&snap, &snap.raw.pools[0], &regular_req, &nodes, now);
        assert!(
            adm_reg.is_empty(),
            "regular API key must not dispatch to degraded slot"
        );
        assert!(excl_reg.iter().any(|e| {
            e.node == node.node_key
                && e.reason == ExcludeReason::NotSchedulable
                && e.detail == "openai_degraded"
        }));

        // 2b. Images, Skydive realtime desktop sessions, and native audio transcriptions are
        // eligible without a node pin. Resource scope still limits access.
        let mut regular_sd_req = regular_req.clone();
        regular_sd_req.protocol = CompactString::const_new("openai.skydive");
        regular_sd_req.model = CompactString::const_new("gpt-realtime");
        let (adm_reg_sd, _) =
            filter_members(&snap, &snap.raw.pools[0], &regular_sd_req, &nodes, now);
        assert_eq!(adm_reg_sd.len(), 1);

        let mut regular_stt_req = regular_req.clone();
        regular_stt_req.protocol = CompactString::const_new("openai.transcriptions");
        regular_stt_req.model = CompactString::const_new("whisper-1");
        let (adm_reg_stt, _) =
            filter_members(&snap, &snap.raw.pools[0], &regular_stt_req, &nodes, now);
        assert_eq!(adm_reg_stt.len(), 1);

        let mut regular_img_req = regular_req.clone();
        regular_img_req.protocol = CompactString::const_new("openai.images");
        regular_img_req.model = CompactString::const_new("gpt-image-1.5");
        let (adm_reg_img, _) =
            filter_members(&snap, &snap.raw.pools[0], &regular_img_req, &nodes, now);
        assert_eq!(adm_reg_img.len(), 1);
        regular_img_req.api_key_scope.allowed_node_keys = vec![node.node_key.clone()];
        regular_img_req.api_key_scope.resource_routes = vec![scheduler_proto::ResourceRoute {
            pool_id: pool.id.clone(),
            node_keys: vec![node.node_key.clone()],
            preferred: false,
        }];
        let (scoped, _) = filter_members(&snap, &pool, &regular_img_req, &nodes, now);
        assert_eq!(scoped.len(), 1);
        regular_img_req.api_key_scope.allowed_node_keys = vec!["codex_vm:other".into()];
        regular_img_req.api_key_scope.resource_routes[0].node_keys = vec!["codex_vm:other".into()];
        let (outside, _) = filter_members(&snap, &pool, &regular_img_req, &nodes, now);
        assert!(outside.is_empty());

        // 3. Admin diagnostic / test-chat request is exempt.
        let mut diag_req = regular_req.clone();
        diag_req.is_admin_diagnostic = true;
        let (adm_diag, _) = filter_members(&snap, &snap.raw.pools[0], &diag_req, &nodes, now);
        assert_eq!(adm_diag.len(), 1, "admin diagnostic must remain unaffected");

        // 4. Dedicated image-gen API key (`KeyMode::ImageOnly` -> `image_model_ids: Some(...)`) is exempt.
        let mut image_only_req = regular_req.clone();
        image_only_req.protocol = CompactString::const_new("openai.images");
        image_only_req.model = CompactString::const_new("gpt-image-1.5");
        image_only_req.api_key_scope.pool_binding_mode = PoolBindingMode::StrictPool;
        image_only_req.api_key_scope.allowed_models =
            vec![CompactString::const_new("gpt-image-1.5")];
        image_only_req.api_key_scope.image_model_ids = Some(vec!["gpt-image-1.5".to_owned()]);
        image_only_req.api_key_scope.strict_tenant_only = true;
        image_only_req.api_key_scope.owner_id =
            Some(CompactString::const_new(PLATFORM_OWNER_SENTINEL));
        image_only_req.api_key_scope.allowed_node_keys = vec![node.node_key.clone()];
        let (adm_img_key, excl_img_key) =
            filter_members(&snap, &snap.raw.pools[0], &image_only_req, &nodes, now);
        assert_eq!(
            adm_img_key.len(),
            1,
            "dedicated image-gen key bound to degraded slot must be allowed, excl={excl_img_key:?}"
        );
        image_only_req.protocol = "openai.responses".into();
        let (non_image, _) = filter_members(&snap, &pool, &image_only_req, &nodes, now);
        assert!(non_image.is_empty());

        // Clearing unrelated cooldowns must not recover the plugin's persisted restriction.
        let delta_ring = crate::delta::DirtyDeltaRing::new();
        let events = crate::events::EventRingBuffer::new("ep-1");
        let unrest =
            crate::health::unrest_node(&nodes, &delta_ring, &events, &node.node_key, None, false);
        assert!(unrest.ok);
        assert_eq!(unrest.cleared_cooldowns, 0);
        let (after_unrest, _) =
            filter_members(&snap, &snap.raw.pools[0], &regular_req, &nodes, now);
        assert!(after_unrest.is_empty());
        rt.apply_telemetry_synced(&scheduler_proto::NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            openai_degraded_restricted: Some(false),
            ..Default::default()
        });
        let (adm_recovered, _) =
            filter_members(&snap, &snap.raw.pools[0], &regular_req, &nodes, now);
        assert_eq!(
            adm_recovered.len(),
            1,
            "manual recovery must restore regular scheduling"
        );
    }

    /// An `all_resources` image key routes through the built-in virtual pools. A degraded,
    /// weight-1 Codex account there must stay eligible for the image key and nobody else.
    #[test]
    fn image_key_admits_degraded_weight_one_member_of_builtin_virtual_pool() {
        let now = 1_770_000_000_000u64;
        let node = BackendNodeConfig {
            node_key: CompactString::const_new("codex_vm:vm-virtual"),
            node_type: NodeType::CodexVm,
            node_id: CompactString::const_new("vm-virtual"),
            provider: Provider::Openai,
            protocol: Some(CompactString::const_new("openai_responses")),
            owner_id: None,
            plan_tier: Some(CompactString::const_new("plus")),
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 1,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: NodeCapacityConfig {
                max_concurrency: 4,
                max_sessions: 8,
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
        };
        let snap = IndexedSnapshot::from_config(ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("__virtual_codex__"),
                provider_scope: ProviderScope::Openai,
                enabled: true,
                members: vec![PoolMemberConfig {
                    node_key: node.node_key.clone(),
                    node_type: NodeType::CodexVm,
                    node_id: node.node_id.clone(),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 0,
                }],
                ..Default::default()
            }],
            nodes: vec![node.clone()],
            ..Default::default()
        });
        let pool = &snap.raw.pools[0];
        let nodes: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();
        let rt = Arc::new(NodeRuntimeState::new());
        rt.apply_telemetry_synced(&scheduler_proto::NodeTelemetryUpdate {
            node_key: node.node_key.clone(),
            openai_degraded_restricted: Some(true),
            ..Default::default()
        });
        nodes.insert(node.node_key.clone(), rt);
        let mut image = acq_req("gpt-image-2", ModelFamily::Openai, "openai.images");
        image.origin_pool_id = pool.id.clone();
        image.api_key_scope = scheduler_proto::ApiKeyScope {
            api_key_id: "images".into(),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(pool.id.clone()),
            allowed_pool_ids: vec![pool.id.clone()],
            allowed_models: vec!["gpt-image-2".into()],
            resource_routes: Vec::new(),
            image_model_ids: Some(vec!["gpt-image-2".into()]),
            owner_id: Some(CompactString::const_new(PLATFORM_OWNER_SENTINEL)),
            strict_tenant_only: true,
            allowed_node_keys: vec![node.node_key.clone()],
        };
        assert!(valid_image_scope(&image));
        let (admitted, excluded) = filter_members(&snap, pool, &image, &nodes, now);
        assert_eq!(admitted.len(), 1, "excluded={excluded:?}");
        let mut regular = acq_req("gpt-6.3-astra", ModelFamily::Openai, "openai.responses");
        regular.origin_pool_id = pool.id.clone();
        let (admitted, _) = filter_members(&snap, pool, &regular, &nodes, now);
        assert!(admitted.is_empty(), "standard keys keep the degraded gate");
    }

    #[tokio::test]
    async fn engine_acquire_skips_degraded_sticky_slot_and_allows_image_key_and_admin_pin() {
        use scheduler_proto::{
            ConfigSyncRequest, ReleaseOutcome, ReleaseRequest, TelemetryBatchRequest,
            TelemetrySource, UnrestRequest,
        };
        let make_codex = |id: &str| BackendNodeConfig {
            node_key: CompactString::from(format!("codex_vm:{id}")),
            node_type: NodeType::CodexVm,
            node_id: CompactString::from(id),
            provider: Provider::Openai,
            protocol: Some(CompactString::const_new("openai_responses")),
            owner_id: None,
            plan_tier: Some(CompactString::const_new("plus")),
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 5,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: NodeCapacityConfig {
                max_concurrency: 4,
                max_sessions: 8,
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
        };
        let deg_node = make_codex("deg-1");
        let ok_node = make_codex("ok-2");
        let pool = PoolConfig {
            id: CompactString::const_new("pool-codex-deg"),
            name: "Codex Pool".into(),
            provider_scope: ProviderScope::Openai,
            enabled: true,
            members: vec![
                PoolMemberConfig {
                    node_key: deg_node.node_key.clone(),
                    node_type: NodeType::CodexVm,
                    node_id: deg_node.node_id.clone(),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: Some(10),
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 0,
                },
                PoolMemberConfig {
                    node_key: ok_node.node_key.clone(),
                    node_type: NodeType::CodexVm,
                    node_id: ok_node.node_id.clone(),
                    enabled: true,
                    member_role: MemberRole::Active,
                    weight_tier_override: None,
                    sub_weight_override: None,
                    prompt_mask_override: None,
                    member_order: 1,
                },
            ],
            ..Default::default()
        };
        let engine = crate::SchedulerEngine::new(crate::EngineOptions::default());
        let sync = engine.sync_config(ConfigSyncRequest {
            config_version: 1,
            config_snapshot: ConfigSnapshot {
                config_version: 1,
                pools: vec![pool.clone()],
                nodes: vec![deg_node.clone(), ok_node.clone()],
                ..Default::default()
            },
        });
        assert!(sync.ok);

        let release_ok = |lease_id| {
            let _ = engine.release(ReleaseRequest {
                lease_id,
                outcome: ReleaseOutcome::Ok,
                http_status: Some(200),
                error_class: None,
                error_signature: None,
                error_message: None,
                retry_after_sec: None,
                quota_headers: None,
                upstream_reason: None,
                action_url: None,
                wording_only_ban: false,
                exit_id: None,
                cooldown_scope: None,
                ttft_ms: None,
                tokens_used: None,
                html_or_edge_403: false,
                quota_exhausted_confirmed: None,
            });
        };

        // Pin session to `deg-1` first, then mark `deg-1` degraded-restricted.
        let mut reg = acq_req("gpt-6.3-astra", ModelFamily::Openai, "openai.responses");
        reg.origin_pool_id = pool.id.clone();
        reg.api_key_scope.default_pool_id = Some(pool.id.clone());
        reg.api_key_scope.allowed_pool_ids = vec![pool.id.clone()];
        reg.session_id = CompactString::const_new("sticky-deg-session");

        let mut pin_first = reg.clone();
        pin_first.request_id = CompactString::const_new("req-seed");
        pin_first.is_admin_diagnostic = true;
        pin_first.pin_node_key = Some(deg_node.node_key.clone());
        let first_lease = engine.acquire(pin_first).await.expect("seed acquire");
        assert_eq!(first_lease.selected_node.node_key, deg_node.node_key);
        assert_eq!(first_lease.selected_node.effective_weight_tier, 1);
        release_ok(first_lease.lease_id);

        // Unrestricted degradation changes ranking only. A reset refresh and a config
        // reload must retain the verdict, while recovery uses the latest live reset.
        let now = engine.now_ms();
        let hour = 3_600_000;
        let push = |degraded, reset: Option<u64>| {
            engine.update_telemetry(TelemetryBatchRequest {
                source: TelemetrySource::Full,
                nodes: vec![scheduler_proto::NodeTelemetryUpdate {
                    node_key: deg_node.node_key.clone(),
                    openai_degraded: degraded,
                    quota_reset_7d_at_ms: reset.map(Some),
                    ..Default::default()
                }],
            });
        };
        engine.update_telemetry(TelemetryBatchRequest {
            source: TelemetrySource::ControlPlane,
            nodes: vec![scheduler_proto::NodeTelemetryUpdate {
                node_key: ok_node.node_key.clone(),
                codex_weight_reset_7d_at_ms: Some(now + 84 * hour),
                ..Default::default()
            }],
        });
        for (n, (degraded, reset, tier)) in [
            (Some(false), Some(now + 60 * hour), 5),
            (Some(true), None, 1),
            (None, Some(now + 12 * hour), 1),
            (Some(false), None, 7),
            (None, Some(now - 1), 1),
        ]
        .into_iter()
        .enumerate()
        {
            push(degraded, reset);
            if n == 2 {
                assert!(
                    engine
                        .sync_config(ConfigSyncRequest {
                            config_version: 2,
                            config_snapshot: ConfigSnapshot {
                                config_version: 2,
                                pools: vec![pool.clone()],
                                nodes: vec![deg_node.clone(), ok_node.clone()],
                                ..Default::default()
                            },
                        })
                        .ok
                );
            }
            let live = engine.live_snapshot();
            let slot = live
                .nodes
                .iter()
                .find(|v| v.node_key == deg_node.node_key)
                .unwrap();
            assert_eq!(slot.weight_tier, tier, "round {n}");
            assert!(!slot.restricted);
            let mut fresh = reg.clone();
            fresh.session_id = format!("fresh-{n}").into();
            fresh.request_id = format!("rank-{n}").into();
            let lease = engine.acquire(fresh).await.unwrap();
            assert_eq!(
                lease.selected_node.node_key,
                if tier > 4 { &deg_node } else { &ok_node }.node_key,
                "round {n}"
            );
            assert_eq!(lease.selected_node.effective_weight_tier, tier.max(4));
            release_ok(lease.lease_id);
        }
        push(None, Some(now + 36 * hour));

        engine.update_telemetry(TelemetryBatchRequest {
            source: TelemetrySource::Full,
            nodes: vec![scheduler_proto::NodeTelemetryUpdate {
                node_key: deg_node.node_key.clone(),
                openai_degraded_restricted: Some(true),
                ..Default::default()
            }],
        });

        // 1. Regular API key with same sticky session must bypass degraded `deg-1` and hit `ok-2`.
        let mut next_reg = reg.clone();
        next_reg.request_id = CompactString::const_new("req-reg-after-deg");
        let resp = engine.acquire(next_reg).await.expect("spill to ok-2");
        assert_eq!(resp.selected_node.node_key, ok_node.node_key);
        release_ok(resp.lease_id);

        // 2. Admin diagnostic pin to `deg-1` still succeeds (test-chat / audio-probe unaffected).
        let mut diag_pin = reg.clone();
        diag_pin.request_id = CompactString::const_new("req-diag-pin");
        diag_pin.is_admin_diagnostic = true;
        diag_pin.pin_node_key = Some(deg_node.node_key.clone());
        let resp_diag = engine.acquire(diag_pin).await.expect("admin pin allowed");
        assert_eq!(resp_diag.selected_node.node_key, deg_node.node_key);
        assert_eq!(resp_diag.selected_node.effective_weight_tier, 1);
        release_ok(resp_diag.lease_id);

        // 3. Dedicated image-gen API key explicitly bound to `deg-1` still acquires `deg-1`.
        let mut img_req = acq_req("gpt-image-1.5", ModelFamily::Openai, "openai.images");
        img_req.request_id = CompactString::const_new("req-img-deg");
        img_req.origin_pool_id = pool.id.clone();
        img_req.api_key_scope.pool_binding_mode = PoolBindingMode::StrictPool;
        img_req.api_key_scope.default_pool_id = Some(pool.id.clone());
        img_req.api_key_scope.allowed_pool_ids = vec![pool.id.clone()];
        img_req.api_key_scope.allowed_models = vec![CompactString::const_new("gpt-image-1.5")];
        img_req.api_key_scope.image_model_ids = Some(vec!["gpt-image-1.5".to_owned()]);
        img_req.api_key_scope.strict_tenant_only = true;
        img_req.api_key_scope.owner_id = Some(CompactString::const_new(PLATFORM_OWNER_SENTINEL));
        img_req.api_key_scope.allowed_node_keys = vec![deg_node.node_key.clone()];
        let resp_img = engine.acquire(img_req).await.expect("image key allowed");
        assert_eq!(resp_img.selected_node.node_key, deg_node.node_key);
        release_ok(resp_img.lease_id);

        // 4. Live snapshot exposes `Available` + `restricted: true` + `OpenaiDegraded`.
        let live = engine.live_snapshot();
        let live_deg = live
            .nodes
            .iter()
            .find(|n| n.node_key == deg_node.node_key)
            .expect("deg node in live snapshot");
        assert_eq!(
            live_deg.availability_state,
            PoolAvailabilityState::Available
        );
        assert!(live_deg.restricted);
        assert!(
            live_deg
                .restrict_reasons
                .contains(&RestrictReason::OpenaiDegraded)
        );

        // 5. A credential/cooldown reset followed by partial telemetry cannot release the slot.
        engine.unrest(UnrestRequest {
            node_key: deg_node.node_key.clone(),
            model_scope: None,
            permanent_only: false,
            clear_ban: true,
            credential_replaced: false,
        });
        let push_restriction = |restricted| {
            engine.update_telemetry(TelemetryBatchRequest {
                source: TelemetrySource::ControlPlane,
                nodes: vec![scheduler_proto::NodeTelemetryUpdate {
                    node_key: deg_node.node_key.clone(),
                    openai_degraded_restricted: restricted,
                    ..Default::default()
                }],
            });
        };
        push_restriction(None);
        reg.exclude_nodes = vec![ok_node.node_key.clone()];
        reg.no_queue = true;
        reg.request_id = "req-only-restricted".into();
        assert!(engine.acquire(reg.clone()).await.is_err());

        push_restriction(Some(false));
        reg.request_id = "req-after-recovery".into();
        let recovered = engine.acquire(reg).await.expect("plugin recovered");
        assert_eq!(recovered.selected_node.node_key, deg_node.node_key);
        assert_eq!(recovered.selected_node.effective_weight_tier, 6);
        release_ok(recovered.lease_id);
        let live_after = engine.live_snapshot();
        let live_deg_after = live_after
            .nodes
            .iter()
            .find(|n| n.node_key == deg_node.node_key)
            .expect("deg node after plugin recovery");
        assert!(!live_deg_after.restricted);
        assert!(
            !live_deg_after
                .restrict_reasons
                .contains(&RestrictReason::OpenaiDegraded)
        );
    }

    #[test]
    fn exclusive_custom_pool_members_are_isolated_from_virtual_pools() {
        let mk_claude = |id: &str| BackendNodeConfig {
            node_key: CompactString::from(format!("claude_vm:{id}")),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(id),
            provider: Provider::Anthropic,
            protocol: None,
            owner_id: None,
            plan_tier: None,
            weight_tier_mode: scheduler_proto::WeightTierMode::Manual,
            weight_tier: 10,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: scheduler_proto::NodeCapacityConfig {
                max_concurrency: 2,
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
        };
        let zero_inj_node = mk_claude("cf-zero");
        let official_node = mk_claude("cf-official");
        let mk_member = |nk: &str, order: i32| PoolMemberConfig {
            node_key: CompactString::from(nk),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(nk.trim_start_matches("claude_vm:")),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: order,
        };
        let snap = IndexedSnapshot::from_config(ConfigSnapshot {
            config_version: 1,
            nodes: vec![zero_inj_node.clone(), official_node.clone()],
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("pool_exclusive_1"),
                    enabled: true,
                    exclusive_members: true,
                    members: vec![mk_member("claude_vm:cf-zero", 0)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool_shared_1"),
                    enabled: true,
                    exclusive_members: false,
                    members: vec![mk_member("claude_vm:cf-official", 0)],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    enabled: true,
                    members: vec![
                        mk_member("claude_vm:cf-zero", 0),
                        mk_member("claude_vm:cf-official", 1),
                    ],
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        let nodes: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();
        nodes.insert(
            zero_inj_node.node_key.clone(),
            Arc::new(NodeRuntimeState::new()),
        );
        nodes.insert(
            official_node.node_key.clone(),
            Arc::new(NodeRuntimeState::new()),
        );
        let now = 1_700_000_000_000u64;

        // 1. Unbound legacy/buyer request on `__virtual_claude__` must NOT poach `pool_exclusive_1`.
        let virtual_pool = snap.get_pool("__virtual_claude__").unwrap();
        let mut legacy_req = acq_req("claude-opus-5-5", ModelFamily::Claude, "anthropic.messages");
        legacy_req.origin_pool_id = virtual_pool.id.clone();
        let (admitted, excluded) = filter_members(&snap, virtual_pool, &legacy_req, &nodes, now);
        assert_eq!(admitted.len(), 1);
        assert_eq!(admitted[0].node_key, official_node.node_key);
        assert!(excluded.iter().any(|e| {
            e.node == zero_inj_node.node_key
                && e.reason == ExcludeReason::KeyScopeFiltered
                && e.detail.contains("pool_exclusive_1")
        }));

        // 2. Bound request directly on `pool_exclusive_1` admits `cf-zero`.
        let zero_pool = snap.get_pool("pool_exclusive_1").unwrap();
        let mut zero_req = acq_req("claude-opus-5-5", ModelFamily::Claude, "anthropic.messages");
        zero_req.origin_pool_id = zero_pool.id.clone();
        zero_req.api_key_scope = scheduler_proto::ApiKeyScope {
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(zero_pool.id.clone()),
            allowed_pool_ids: vec![zero_pool.id.clone()],
            ..Default::default()
        };
        let (admitted_zero, _) = filter_members(&snap, zero_pool, &zero_req, &nodes, now);
        assert_eq!(admitted_zero.len(), 1);
        assert_eq!(admitted_zero[0].node_key, zero_inj_node.node_key);

        // 3. Admin diagnostic probe on `__virtual_claude__` still reaches `cf-zero`.
        let mut diag_req = legacy_req.clone();
        diag_req.is_admin_diagnostic = true;
        diag_req.pin_node_key = Some(zero_inj_node.node_key.clone());
        let (admitted_diag, _) = filter_members(&snap, virtual_pool, &diag_req, &nodes, now);
        assert!(
            admitted_diag
                .iter()
                .any(|a| a.node_key == zero_inj_node.node_key)
        );
    }

    #[test]
    fn exclusive_custom_pool_isolates_strict_tenant_only_keys_on_virtual_pools() {
        let mk_claude = |id: &str, owner: Option<&str>| BackendNodeConfig {
            node_key: CompactString::from(format!("claude_vm:{id}")),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(id),
            provider: Provider::Anthropic,
            protocol: None,
            owner_id: owner.map(CompactString::from),
            plan_tier: None,
            weight_tier_mode: WeightTierMode::Manual,
            weight_tier: 10,
            auto_weight_tier: None,
            sub_weight: 10,
            supported_models: vec![],
            capacity: NodeCapacityConfig {
                max_concurrency: 2,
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
            codex_trust_theta: None,
            codex_plan_kappa: None,
        };
        let plat_excl = mk_claude("cf-plat-zero", None);
        let plat_shared = mk_claude("cf-plat-shared", None);
        let tenant_excl = mk_claude("cf-tenant-zero", Some("usr_tenant_1"));
        let tenant_shared = mk_claude("cf-tenant-shared", Some("usr_tenant_1"));
        let mk_member = |nk: &str, order: i32| PoolMemberConfig {
            node_key: CompactString::from(nk),
            node_type: NodeType::ClaudeVm,
            node_id: CompactString::from(nk.trim_start_matches("claude_vm:")),
            enabled: true,
            member_role: MemberRole::Active,
            weight_tier_override: None,
            sub_weight_override: None,
            prompt_mask_override: None,
            member_order: order,
        };
        let snap = IndexedSnapshot::from_config(ConfigSnapshot {
            config_version: 1,
            nodes: vec![
                plat_excl.clone(),
                plat_shared.clone(),
                tenant_excl.clone(),
                tenant_shared.clone(),
            ],
            pools: vec![
                PoolConfig {
                    id: CompactString::const_new("pool_exclusive_1"),
                    enabled: true,
                    exclusive_members: true,
                    members: vec![
                        mk_member("claude_vm:cf-plat-zero", 0),
                        mk_member("claude_vm:cf-tenant-zero", 1),
                    ],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("pool_shared_1"),
                    enabled: true,
                    exclusive_members: false,
                    members: vec![
                        mk_member("claude_vm:cf-plat-shared", 0),
                        mk_member("claude_vm:cf-tenant-shared", 1),
                    ],
                    ..Default::default()
                },
                PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    enabled: true,
                    members: vec![
                        mk_member("claude_vm:cf-plat-zero", 0),
                        mk_member("claude_vm:cf-plat-shared", 1),
                        mk_member("claude_vm:cf-tenant-zero", 2),
                        mk_member("claude_vm:cf-tenant-shared", 3),
                    ],
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        let nodes: DashMap<NodeKey, Arc<NodeRuntimeState>> = DashMap::new();
        for node in [&plat_excl, &plat_shared, &tenant_excl, &tenant_shared] {
            nodes.insert(node.node_key.clone(), Arc::new(NodeRuntimeState::new()));
        }
        let now = 1_700_000_000_000u64;
        let virtual_pool = snap.get_pool("__virtual_claude__").unwrap();
        let exclusive_pool = snap.get_pool("pool_exclusive_1").unwrap();

        // 1. `__master__` and admin `legacy_scope` keys carry `strict_tenant_only: true` in
        // production (`resolve_scheduler_owner_scope(false)` -> `("__platform__", true)`).
        // Neither may poach `pool_exclusive_1` through `__virtual_claude__`.
        for key_id in ["__master__", "ak_admin_legacy"] {
            let mut req = acq_req("claude-opus-5-5", ModelFamily::Claude, "anthropic.messages");
            req.origin_pool_id = virtual_pool.id.clone();
            req.api_key_scope = scheduler_proto::ApiKeyScope {
                api_key_id: CompactString::const_new(key_id),
                pool_binding_mode: PoolBindingMode::LegacyScope,
                owner_id: Some(CompactString::const_new(PLATFORM_OWNER_SENTINEL)),
                strict_tenant_only: true,
                ..Default::default()
            };
            let (admitted, excluded) = filter_members(&snap, virtual_pool, &req, &nodes, now);
            assert_eq!(
                admitted.len(),
                1,
                "{key_id} must only admit shared platform node"
            );
            assert_eq!(admitted[0].node_key, plat_shared.node_key);
            assert!(
                excluded.iter().any(|e| {
                    e.node == plat_excl.node_key
                        && e.reason == ExcludeReason::KeyScopeFiltered
                        && e.detail.contains("pool_exclusive_1")
                }),
                "{key_id} must exclude exclusive platform node on virtual pool"
            );
        }

        // 2. Regular tenant `legacy_scope` key (`strict_tenant_only: true`) must not poach
        // even its own tenant-owned node reserved by `pool_exclusive_1` via `__virtual_claude__`.
        let mut tenant_req = acq_req("claude-opus-5-5", ModelFamily::Claude, "anthropic.messages");
        tenant_req.origin_pool_id = virtual_pool.id.clone();
        tenant_req.api_key_scope = scheduler_proto::ApiKeyScope {
            api_key_id: CompactString::const_new("ak_tenant_legacy"),
            pool_binding_mode: PoolBindingMode::LegacyScope,
            owner_id: Some(CompactString::const_new("usr_tenant_1")),
            strict_tenant_only: true,
            ..Default::default()
        };
        let (admitted_tenant, excluded_tenant) =
            filter_members(&snap, virtual_pool, &tenant_req, &nodes, now);
        assert_eq!(admitted_tenant.len(), 1);
        assert_eq!(admitted_tenant[0].node_key, tenant_shared.node_key);
        assert!(excluded_tenant.iter().any(|e| {
            e.node == tenant_excl.node_key
                && e.reason == ExcludeReason::KeyScopeFiltered
                && e.detail.contains("pool_exclusive_1")
        }));

        // 3. Explicit binding to `pool_exclusive_1` (with `strict_tenant_only: true`) still admits.
        let mut bound_plat = acq_req("claude-opus-5-5", ModelFamily::Claude, "anthropic.messages");
        bound_plat.origin_pool_id = exclusive_pool.id.clone();
        bound_plat.api_key_scope = scheduler_proto::ApiKeyScope {
            api_key_id: CompactString::const_new("ak_bound_plat"),
            pool_binding_mode: PoolBindingMode::StrictPool,
            default_pool_id: Some(exclusive_pool.id.clone()),
            allowed_pool_ids: vec![exclusive_pool.id.clone()],
            owner_id: Some(CompactString::const_new(PLATFORM_OWNER_SENTINEL)),
            strict_tenant_only: true,
            ..Default::default()
        };
        let (admitted_bound_plat, _) =
            filter_members(&snap, exclusive_pool, &bound_plat, &nodes, now);
        assert_eq!(admitted_bound_plat.len(), 1);
        assert_eq!(admitted_bound_plat[0].node_key, plat_excl.node_key);

        let mut bound_tenant = tenant_req.clone();
        bound_tenant.origin_pool_id = exclusive_pool.id.clone();
        bound_tenant.api_key_scope.pool_binding_mode = PoolBindingMode::StrictPool;
        bound_tenant.api_key_scope.default_pool_id = Some(exclusive_pool.id.clone());
        bound_tenant.api_key_scope.allowed_pool_ids = vec![exclusive_pool.id.clone()];
        let (admitted_bound_tenant, _) =
            filter_members(&snap, exclusive_pool, &bound_tenant, &nodes, now);
        assert_eq!(admitted_bound_tenant.len(), 1);
        assert_eq!(admitted_bound_tenant[0].node_key, tenant_excl.node_key);

        // 4. `is_admin_diagnostic: true` alone (without `pin_node_key`) reaches `cf-plat-zero`.
        let mut diag_only = acq_req("claude-opus-5-5", ModelFamily::Claude, "anthropic.messages");
        diag_only.origin_pool_id = virtual_pool.id.clone();
        diag_only.is_admin_diagnostic = true;
        let (admitted_diag_only, _) = filter_members(&snap, virtual_pool, &diag_only, &nodes, now);
        assert!(
            admitted_diag_only
                .iter()
                .any(|a| a.node_key == plat_excl.node_key)
        );

        // 5. Explicit `pin_node_key` alone admits only the pinned exclusive node, not others.
        let mut pin_only = acq_req("claude-opus-5-5", ModelFamily::Claude, "anthropic.messages");
        pin_only.origin_pool_id = virtual_pool.id.clone();
        pin_only.api_key_scope = scheduler_proto::ApiKeyScope {
            api_key_id: CompactString::const_new("__master__"),
            pool_binding_mode: PoolBindingMode::LegacyScope,
            owner_id: Some(CompactString::const_new(PLATFORM_OWNER_SENTINEL)),
            strict_tenant_only: true,
            ..Default::default()
        };
        pin_only.pin_node_key = Some(plat_excl.node_key.clone());
        let (admitted_pin_only, _) = filter_members(&snap, virtual_pool, &pin_only, &nodes, now);
        assert!(
            admitted_pin_only
                .iter()
                .any(|a| a.node_key == plat_excl.node_key)
        );
        pin_only.pin_node_key = Some(plat_shared.node_key.clone());
        let (admitted_other_pin, excluded_other_pin) =
            filter_members(&snap, virtual_pool, &pin_only, &nodes, now);
        assert_eq!(admitted_other_pin.len(), 1);
        assert_eq!(admitted_other_pin[0].node_key, plat_shared.node_key);
        assert!(excluded_other_pin.iter().any(|e| {
            e.node == plat_excl.node_key
                && e.reason == ExcludeReason::KeyScopeFiltered
                && e.detail.contains("pool_exclusive_1")
        }));
    }
}
