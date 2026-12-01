/**
 * Per-account VM daily new session creation control gate (Anthropic-first).
 *
 * Single source of truth for:
 * - `routing.quota.daily_session_gate` normalization, merge & strict validation
 * - Anthropic account tier resolution (`resolveAnthropicSessionTier`)
 * - Account session ledger key (`resolveAccountSessionKey`)
 * - Effective per-VM daily policy (`resolveEffectiveDailySessionPolicy`)
 * - Scheduler lease gating predicate (`shouldGateSchedulerLease`)
 * - In-memory reservation + dual-DB persistent daily ledger (`DailySessionGate`)
 */
import crypto from 'node:crypto'
import { validTimezone, zonedDayStartMs, zonedParts } from '../core/timezone.mjs'
import { DailySessionGateRepo } from '../db/repos/daily-session-gate-repo.mjs'
import { normalizeSubscriptionType } from '../oauth/oauth-identity.mjs'
import { isCodexVm } from '../vm/vm-kind.mjs'
import { isProRateLimitTier } from './claude-tier.mjs'
import { vmQuotaOverrideOf } from './vm-quota-override.mjs'

export const DAILY_SESSION_PLATFORM_ANTHROPIC = 'anthropic'
export const DAILY_SESSION_TIERS = Object.freeze(['default', 'pro', 'max_5x', 'max_20x', 'team', 'enterprise'])
export const DAILY_SESSION_LIMIT_MAX = 100_000

const DAILY_SESSION_TIER_SET = new Set(DAILY_SESSION_TIERS)
const ALLOWED_GATE_KEYS = new Set(['enabled', 'reset_timezone', 'tier_limits'])

export const DEFAULT_DAILY_SESSION_GATE = Object.freeze({
  enabled: false,
  reset_timezone: 'UTC',
  tier_limits: Object.freeze({
    default: 0,
    pro: 0,
    max_5x: 0,
    max_20x: 0,
    team: 0,
    enterprise: 0,
  }),
})

const MAX_20X_TIER_RE = /(?:^|_)claude_max_20x(?:_|$)|(?:^|_)max_20x(?:_|$)|^20x$/i
const MAX_5X_TIER_RE = /(?:^|_)claude_max_5x(?:_|$)|(?:^|_)max_5x(?:_|$)|^5x$/i
const ENTERPRISE_TIER_RE = /(?:^|_)claude_enterprise(?:_|$)/i
const TEAM_TIER_RE = /(?:^|_)claude_team(?:_|$)/i

const DEFAULT_RETENTION_DAYS = 7
const DEFAULT_PENDING_TTL_MS = 180_000
const PRUNE_MIN_INTERVAL_MS = 3_600_000

function quotaValidationError(message) {
  const error = new TypeError(message)
  error.code = 'invalid_quota_config'
  return error
}

function isPlainObject(value) {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value)
}

function normalizeLimitInt(value) {
  if (typeof value !== 'number' || !Number.isInteger(value)) return 0
  if (value < 0 || value > DAILY_SESSION_LIMIT_MAX) return 0
  return value
}

function pad2(n) {
  return String(n).padStart(2, '0')
}

function extractGateSource(raw) {
  if (!isPlainObject(raw)) return {}
  if (isPlainObject(raw.quota?.daily_session_gate)) return raw.quota.daily_session_gate
  if (isPlainObject(raw.daily_session_gate)) return raw.daily_session_gate
  return raw
}

/** Whether `vm` belongs to Anthropic / Claude (skips Codex / OpenAI / Gemini). */
export function isAnthropicSessionVm(vm) {
  if (!vm || typeof vm !== 'object') return false
  if (isCodexVm(vm)) return false
  const provider = String(vm.provider || '')
    .trim()
    .toLowerCase()
  if (provider && provider !== 'anthropic' && provider !== 'claude') return false
  const platform = String(vm.platform || '')
    .trim()
    .toLowerCase()
  if (platform && platform !== 'anthropic' && platform !== 'claude') return false
  const family = String(vm.family || '')
    .trim()
    .toLowerCase()
  if (family && family !== 'anthropic' && family !== 'claude') return false
  return true
}

/** Lenient canonicalization of `routing.quota.daily_session_gate`. */
export function normalizeDailySessionGate(raw) {
  const src = isPlainObject(raw) ? raw : {}
  const rawLimits = isPlainObject(src.tier_limits) ? src.tier_limits : {}
  const tierLimits = {}
  for (const tier of DAILY_SESSION_TIERS) {
    tierLimits[tier] = normalizeLimitInt(rawLimits[tier])
  }
  return {
    enabled: src.enabled === true,
    reset_timezone: validTimezone(src.reset_timezone) || 'UTC',
    tier_limits: tierLimits,
  }
}

/** Deep-merge a partial `daily_session_gate` patch over an existing config. */
export function mergeDailySessionGate(prev, patch) {
  const base = normalizeDailySessionGate(prev)
  if (!isPlainObject(patch)) return base
  const nextLimits = { ...base.tier_limits }
  if (isPlainObject(patch.tier_limits)) {
    for (const tier of DAILY_SESSION_TIERS) {
      if (Object.hasOwn(patch.tier_limits, tier)) {
        nextLimits[tier] = normalizeLimitInt(patch.tier_limits[tier])
      }
    }
  }
  return {
    enabled: Object.hasOwn(patch, 'enabled') ? patch.enabled === true : base.enabled,
    reset_timezone: Object.hasOwn(patch, 'reset_timezone')
      ? validTimezone(patch.reset_timezone) || base.reset_timezone
      : base.reset_timezone,
    tier_limits: nextLimits,
  }
}

/**
 * Strict validator for `routing.quota.daily_session_gate` patches.
 * Throws `TypeError` with `err.code = 'invalid_quota_config'` on any violation.
 */
export function validateDailySessionGatePatch(patch) {
  if (!isPlainObject(patch)) {
    throw quotaValidationError('quota.daily_session_gate 必须是对象')
  }
  for (const key of Object.keys(patch)) {
    if (!ALLOWED_GATE_KEYS.has(key)) {
      throw quotaValidationError(`quota.daily_session_gate.${key} 不受支持`)
    }
  }
  if (Object.hasOwn(patch, 'enabled') && typeof patch.enabled !== 'boolean') {
    throw quotaValidationError('quota.daily_session_gate.enabled 必须是布尔值')
  }
  if (Object.hasOwn(patch, 'reset_timezone')) {
    if (typeof patch.reset_timezone !== 'string' || !validTimezone(patch.reset_timezone)) {
      throw quotaValidationError('quota.daily_session_gate.reset_timezone 必须是有效的 IANA 时区')
    }
  }
  if (Object.hasOwn(patch, 'tier_limits')) {
    if (!isPlainObject(patch.tier_limits)) {
      throw quotaValidationError('quota.daily_session_gate.tier_limits 必须是对象')
    }
    for (const [tier, value] of Object.entries(patch.tier_limits)) {
      if (!DAILY_SESSION_TIER_SET.has(tier)) {
        throw quotaValidationError(`quota.daily_session_gate.tier_limits.${tier} 不是有效的等级`)
      }
      if (typeof value !== 'number' || !Number.isInteger(value) || value < 0 || value > DAILY_SESSION_LIMIT_MAX) {
        throw quotaValidationError(
          `quota.daily_session_gate.tier_limits.${tier} 必须是 0 到 ${DAILY_SESSION_LIMIT_MAX} 之间的整数`,
        )
      }
    }
  }
}

/**
 * Resolve an Anthropic account's session-gate tier key.
 * Precedence: rate_limit_tier -> subscription_type -> default_claude_ai veto -> account_tier -> 'default'.
 */
export function resolveAnthropicSessionTier(vm) {
  if (!vm || typeof vm !== 'object') return 'default'

  const rateLimitTier = String(vm?.claude?.rate_limit_tier || vm?.rate_limit_tier || '').trim()
  if (rateLimitTier) {
    if (MAX_20X_TIER_RE.test(rateLimitTier)) return 'max_20x'
    if (MAX_5X_TIER_RE.test(rateLimitTier)) return 'max_5x'
    if (ENTERPRISE_TIER_RE.test(rateLimitTier)) return 'enterprise'
    if (TEAM_TIER_RE.test(rateLimitTier)) return 'team'
  }

  const rawSub = vm?.claude?.subscription_type || vm?.subscription_type || ''
  const sub = normalizeSubscriptionType(rawSub) || String(rawSub).trim().toLowerCase()
  if (sub === 'enterprise') return 'enterprise'
  if (sub === 'team') return 'team'
  if (sub === 'pro') return 'pro'
  if (sub === 'max') return 'max_5x'
  if (sub === 'free') return 'default'

  if (isProRateLimitTier(rateLimitTier)) return 'pro'

  const accountTier = String(vm?.claude?.account_tier || vm?.account_tier || '')
    .trim()
    .toLowerCase()
  if (accountTier === 'max') return 'max_5x'
  if (accountTier === 'pro') return 'pro'

  return 'default'
}

/** Canonical account key for daily session accounting (shared across VMs of the same Anthropic account). */
export function resolveAccountSessionKey(vm) {
  return String(vm?.claude?.account_uuid || vm?.account_uuid || '').trim() || String(vm?.id || '').trim()
}

/** Resolve the inherited global tier cap for `vm` (ignoring per-VM override). */
export function resolveInheritedDailySessionLimit(vm, gateConfig) {
  if (!isAnthropicSessionVm(vm)) return 0
  const gate = normalizeDailySessionGate(gateConfig)
  if (!gate.enabled) return 0
  const tierKey = resolveAnthropicSessionTier(vm)
  return gate.tier_limits[tierKey] ?? 0
}

/**
 * Resolve effective daily session creation policy for `vm`.
 * - Per-VM `daily_session_limit === 0`: explicit unlimited override (exempts VM even when global gate enabled).
 * - Per-VM `daily_session_limit >= 1`: explicit cap override (enforced even when global gate disabled).
 * - Absent / `null`: inherit global `tier_limits[tier_key]` when global gate enabled (0 = unlimited, never falls back to `default`).
 */
export function resolveEffectiveDailySessionPolicy(vm, gateConfig) {
  const gate = normalizeDailySessionGate(gateConfig)
  if (!isAnthropicSessionVm(vm)) {
    return {
      enabled: gate.enabled,
      active: false,
      limit: 0,
      tier_key: 'default',
      source: 'unsupported',
    }
  }
  const tierKey = resolveAnthropicSessionTier(vm)
  const override = vmQuotaOverrideOf(vm)
  const hasOverride =
    override != null && Object.hasOwn(override, 'daily_session_limit') && override.daily_session_limit != null
  if (hasOverride) {
    const limit = override.daily_session_limit
    return {
      enabled: gate.enabled,
      active: limit > 0,
      limit,
      tier_key: tierKey,
      source: 'override',
    }
  }
  if (!gate.enabled) {
    return {
      enabled: false,
      active: false,
      limit: 0,
      tier_key: tierKey,
      source: 'disabled',
    }
  }
  const limit = gate.tier_limits[tierKey] ?? 0
  return {
    enabled: true,
    active: limit > 0,
    limit,
    tier_key: tierKey,
    source: 'tier',
  }
}

/** Compute the calendar-day window in `resetTimezone` containing `now`. */
export function resolveDayWindow(now = Date.now(), resetTimezone = 'UTC') {
  const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
  const timezone = validTimezone(resetTimezone) || 'UTC'
  const parts = zonedParts(ts, timezone)
  const dayKey = `${parts.year}-${pad2(parts.month)}-${pad2(parts.day)}`
  const dayStartMs = zonedDayStartMs(ts, timezone, 0)
  const resetAtMs = zonedDayStartMs(ts, timezone, 1)
  return {
    dayKey,
    dayStartMs,
    resetAtMs,
    resetAt: new Date(resetAtMs).toISOString(),
    timezone,
  }
}

/**
 * Determine whether a scheduler lease represents a new primary Anthropic session
 * that should be governed by the daily session creation gate.
 */
export function shouldGateSchedulerLease(req, res) {
  if (res?.selected_node?.node_type !== 'claude_vm') return false
  if (req?.is_ephemeral_probe) return false
  if (req?.parent_session_id) return false
  const why = res?.explain?.affinity?.why
  if (why === 'subagent_follow_parent') return false
  if (why === 'session_hit') return false
  if (why === 'session_hit_after_wait') return false
  if (req?.is_admin_diagnostic && req?.pin_node_key) return false
  const sessionId = typeof req?.session_id === 'string' ? req.session_id.trim() : req?.session_id
  return Boolean(sessionId)
}

export class DailySessionGate {
  constructor(options = {}) {
    this._platform =
      String(options.platform || DAILY_SESSION_PLATFORM_ANTHROPIC).trim() || DAILY_SESSION_PLATFORM_ANTHROPIC
    this._getRoutingConfig = typeof options.getRoutingConfig === 'function' ? options.getRoutingConfig : null
    const initialSource = this._getRoutingConfig
      ? extractGateSource(this._getRoutingConfig())
      : extractGateSource(options.config)
    this._config = normalizeDailySessionGate(initialSource)
    this._repo =
      options.repo ||
      new DailySessionGateRepo({
        db: options.db,
        pgPool: options.pgPool,
        onError: options.onError,
      })
    this._retentionMs = Math.max(1, Number(options.retentionDays ?? DEFAULT_RETENTION_DAYS)) * 86_400_000
    this._pendingTtlMs = Math.max(1_000, Number(options.pendingTtlMs ?? DEFAULT_PENDING_TTL_MS))
    this._window = null
    /** @type {Map<string, Map<string, number>>} accountKey -> Map<sessionId, createdAtMs> */
    this._committed = new Map()
    /** @type {Map<string, { leaseToken: string, accountKey: string, vmId: string, sessionId: string, reservedAt: number, dayStartMs: number, vm: object }>} */
    this._pending = new Map()
    /** @type {Map<string, Map<string, Set<string>>>} accountKey -> Map<sessionId, Set<leaseToken>> (current window only) */
    this._pendingByAccount = new Map()
    this._lastPrunedAt = 0
    this._hydrationPromise = null
  }

  getConfig() {
    this._syncConfig(Date.now())
    return {
      enabled: this._config.enabled,
      reset_timezone: this._config.reset_timezone,
      tier_limits: { ...this._config.tier_limits },
    }
  }

  whenReady() {
    return this._hydrationPromise || Promise.resolve()
  }

  rebind(db, { pgPool } = {}) {
    this._repo?.rebind?.(db, { pgPool })
    this._committed.clear()
    this._window = null
  }

  _syncConfig(now) {
    if (!this._getRoutingConfig) return false
    const next = normalizeDailySessionGate(extractGateSource(this._getRoutingConfig()))
    return this._applyConfig(next, now).timezoneChanged
  }

  _applyConfig(nextConfig, now) {
    const prev = this._config
    const timezoneChanged = prev.reset_timezone !== nextConfig.reset_timezone
    const changed =
      timezoneChanged ||
      prev.enabled !== nextConfig.enabled ||
      DAILY_SESSION_TIERS.some((tier) => prev.tier_limits[tier] !== nextConfig.tier_limits[tier])
    this._config = nextConfig
    if (timezoneChanged && this._window) {
      this._handleTimezoneChange(now)
    }
    return { changed, timezoneChanged }
  }

  reloadConfig(routingOrGate, now = Date.now()) {
    const next = normalizeDailySessionGate(extractGateSource(routingOrGate))
    const { changed, timezoneChanged } = this._applyConfig(next, now)
    return {
      changed,
      timezoneChanged,
      config: {
        enabled: this._config.enabled,
        reset_timezone: this._config.reset_timezone,
        tier_limits: { ...this._config.tier_limits },
      },
    }
  }

  async reloadConfigAsync(routingOrGate, now = Date.now()) {
    const res = this.reloadConfig(routingOrGate, now)
    if (res.timezoneChanged && this._hydrationPromise) {
      await this._hydrationPromise
    }
    return res
  }

  _handleTimezoneChange(now) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    const nextWindow = resolveDayWindow(ts, this._config.reset_timezone)
    this._window = nextWindow
    this._pruneInMemoryCommitted(nextWindow.dayStartMs)
    this._rebuildPendingIndex(nextWindow.dayStartMs)
    if (this._repo?.isPgAsyncMode) {
      this._hydrationPromise = this.hydrateAsync(ts).catch(() => ({ loaded: 0, window: nextWindow }))
    } else if (typeof this._repo?.listSince === 'function') {
      try {
        const rows = this._repo.listSince(this._platform, nextWindow.dayStartMs)
        this._mergeRows(rows, nextWindow.dayStartMs)
      } catch {}
    }
  }

  _ensureWindow(now = Date.now()) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    this._syncConfig(ts)
    const nextWindow = resolveDayWindow(ts, this._config.reset_timezone)
    this._sweepExpiredPending(ts)
    if (!this._window) {
      this._window = nextWindow
      return this._window
    }
    if (this._window.timezone !== nextWindow.timezone) {
      this._handleTimezoneChange(ts)
      return this._window
    }
    if (this._window.dayStartMs !== nextWindow.dayStartMs) {
      this._window = nextWindow
      this._pruneInMemoryCommitted(nextWindow.dayStartMs)
      this._rebuildPendingIndex(nextWindow.dayStartMs)
      this._maybePruneDb(ts)
    }
    return this._window
  }

  _pruneInMemoryCommitted(dayStartMs) {
    for (const [accountKey, sessions] of this._committed.entries()) {
      for (const [sessionId, createdAt] of sessions.entries()) {
        if (createdAt < dayStartMs) sessions.delete(sessionId)
      }
      if (sessions.size === 0) this._committed.delete(accountKey)
    }
  }

  _rebuildPendingIndex(dayStartMs) {
    this._pendingByAccount.clear()
    for (const entry of this._pending.values()) {
      if (entry.reservedAt < dayStartMs) continue
      entry.dayStartMs = dayStartMs
      if (this._isCommittedInMemory(entry.accountKey, entry.sessionId)) continue
      this._indexPendingEntry(entry)
    }
  }

  _indexPendingEntry(entry) {
    let bySession = this._pendingByAccount.get(entry.accountKey)
    if (!bySession) {
      bySession = new Map()
      this._pendingByAccount.set(entry.accountKey, bySession)
    }
    let tokens = bySession.get(entry.sessionId)
    if (!tokens) {
      tokens = new Set()
      bySession.set(entry.sessionId, tokens)
    }
    tokens.add(entry.leaseToken)
  }

  _unindexPendingEntry(entry) {
    const bySession = this._pendingByAccount.get(entry.accountKey)
    if (!bySession) return
    const tokens = bySession.get(entry.sessionId)
    if (!tokens) return
    tokens.delete(entry.leaseToken)
    if (tokens.size === 0) bySession.delete(entry.sessionId)
    if (bySession.size === 0) this._pendingByAccount.delete(entry.accountKey)
  }

  _clearPendingSession(accountKey, sessionId) {
    const bySession = this._pendingByAccount.get(accountKey)
    if (!bySession) return
    const tokens = bySession.get(sessionId)
    if (tokens) {
      for (const token of tokens) {
        this._pending.delete(token)
      }
    }
    bySession.delete(sessionId)
    if (bySession.size === 0) this._pendingByAccount.delete(accountKey)
  }

  _sweepExpiredPending(now) {
    if (this._pending.size === 0) return
    for (const [token, entry] of this._pending.entries()) {
      if (now - entry.reservedAt >= this._pendingTtlMs) {
        this._pending.delete(token)
        this._unindexPendingEntry(entry)
      }
    }
  }

  _maybePruneDb(now) {
    if (!this._repo || typeof this._repo.pruneBefore !== 'function') return
    if (this._lastPrunedAt && now - this._lastPrunedAt < PRUNE_MIN_INTERVAL_MS) return
    this._lastPrunedAt = now
    try {
      this._repo.pruneBefore(this._platform, now - this._retentionMs)
    } catch {}
  }

  _isCommittedInMemory(accountKey, sessionId) {
    return Boolean(this._committed.get(accountKey)?.has(sessionId))
  }

  _recordCommittedInMemory(accountKey, sessionId, createdAt) {
    let sessions = this._committed.get(accountKey)
    if (!sessions) {
      sessions = new Map()
      this._committed.set(accountKey, sessions)
    }
    if (sessions.has(sessionId)) return false
    sessions.set(sessionId, createdAt)
    return true
  }

  _mergeRows(rows, dayStartMs) {
    let loaded = 0
    for (const row of rows || []) {
      const accountKey = String(row?.account_key || '').trim()
      const sessionId = String(row?.session_id || '').trim()
      const createdAt = Number(row?.created_at)
      if (!accountKey || !sessionId || !Number.isFinite(createdAt)) continue
      if (createdAt < dayStartMs) continue
      if (this._recordCommittedInMemory(accountKey, sessionId, Math.floor(createdAt))) {
        loaded += 1
        this._clearPendingSession(accountKey, sessionId)
      }
    }
    return loaded
  }

  /** Synchronous startup / re-hydration for SQLite. */
  hydrate(now = Date.now()) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    const window = this._ensureWindow(ts)
    this._pruneInMemoryCommitted(window.dayStartMs)
    if (!this._repo || typeof this._repo.listSince !== 'function') {
      return { loaded: 0, window }
    }
    const rows = this._repo.listSince(this._platform, window.dayStartMs)
    const loaded = this._mergeRows(rows, window.dayStartMs)
    this._rebuildPendingIndex(window.dayStartMs)
    return { loaded, window }
  }

  /** Async startup / re-hydration for PostgreSQL 18 (and SQLite fallback). */
  async hydrateAsync(now = Date.now()) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    const window = this._ensureWindow(ts)
    this._pruneInMemoryCommitted(window.dayStartMs)
    if (!this._repo || typeof this._repo.listSinceAsync !== 'function') {
      return { loaded: 0, window }
    }
    const rows = await this._repo.listSinceAsync(this._platform, window.dayStartMs)
    const activeWindow = this._window || window
    const loaded = this._mergeRows(rows, activeWindow.dayStartMs)
    this._rebuildPendingIndex(activeWindow.dayStartMs)
    return { loaded, window: activeWindow }
  }

  _usedCount(accountKey) {
    return this._committed.get(accountKey)?.size || 0
  }

  _pendingCount(accountKey) {
    return this._pendingByAccount.get(accountKey)?.size || 0
  }

  _buildStatus(vm, window) {
    const policy = resolveEffectiveDailySessionPolicy(vm, this._config)
    if (policy.source === 'unsupported') {
      return {
        enabled: policy.enabled,
        active: false,
        used: 0,
        pending: 0,
        limit: 0,
        remaining: null,
        blocked: false,
        day_key: window.dayKey,
        timezone: window.timezone,
        reset_at: window.resetAt,
        reset_at_ms: window.resetAtMs,
        tier_key: policy.tier_key,
        source: 'unsupported',
      }
    }
    const accountKey = resolveAccountSessionKey(vm)
    const used = accountKey ? this._usedCount(accountKey) : 0
    const pending = accountKey ? this._pendingCount(accountKey) : 0
    const limit = policy.limit
    const active = policy.active && limit > 0
    const remaining = active ? Math.max(0, limit - used - pending) : null
    const blocked = active && used + pending >= limit
    return {
      enabled: policy.enabled,
      active,
      used,
      pending,
      limit,
      remaining,
      blocked,
      day_key: window.dayKey,
      timezone: window.timezone,
      reset_at: window.resetAt,
      reset_at_ms: window.resetAtMs,
      tier_key: policy.tier_key,
      source: policy.source,
    }
  }

  inheritedLimitForVm(vm) {
    this._syncConfig(Date.now())
    return resolveInheritedDailySessionLimit(vm, this._config)
  }

  statusForVm(vm, now = Date.now()) {
    const window = this._ensureWindow(now)
    return this._buildStatus(vm, window)
  }

  isVmNewSessionsBlocked(vm, now = Date.now()) {
    return this.statusForVm(vm, now).blocked
  }

  hasCommittedSession(vm, sessionId, now = Date.now()) {
    if (!isAnthropicSessionVm(vm)) return false
    const sid = String(sessionId || '').trim()
    if (!sid) return false
    this._ensureWindow(now)
    const accountKey = resolveAccountSessionKey(vm)
    return accountKey ? this._isCommittedInMemory(accountKey, sid) : false
  }

  canAcceptNewSession(vm, sessionId, now = Date.now()) {
    const window = this._ensureWindow(now)
    const status = this._buildStatus(vm, window)
    if (!isAnthropicSessionVm(vm) || !status.active) {
      return { ok: true, reason: null, status }
    }
    const sid = String(sessionId || '').trim()
    const accountKey = resolveAccountSessionKey(vm)
    if (
      sid &&
      accountKey &&
      (this._isCommittedInMemory(accountKey, sid) || this._pendingByAccount.get(accountKey)?.has(sid))
    ) {
      return { ok: true, reason: null, status }
    }
    if (status.blocked) {
      return { ok: false, reason: 'daily_session_limit', status }
    }
    return { ok: true, reason: null, status }
  }

  /**
   * Atomically check and reserve an in-memory pending slot for a new primary Anthropic session.
   * - Already-committed or already-pending `sessionId` for the same account is allowed without consuming another slot.
   * - When `limit === 0` or gate disabled, still tracks the lease token so `commitReservation` records the session for observability & mid-day enable.
   */
  tryReserveNewSession({ vm, sessionId, leaseToken, now = Date.now() } = {}) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    const window = this._ensureWindow(ts)
    if (!isAnthropicSessionVm(vm)) {
      return {
        ok: true,
        reserved: false,
        duplicate: false,
        tracked: false,
        reason: null,
        newlyCapped: false,
        leaseToken: leaseToken || null,
        status: this._buildStatus(vm, window),
      }
    }

    const accountKey = resolveAccountSessionKey(vm)
    const sid = String(sessionId || '').trim()
    if (!accountKey || !sid) {
      return {
        ok: true,
        reserved: false,
        duplicate: false,
        tracked: false,
        reason: null,
        newlyCapped: false,
        leaseToken: leaseToken || null,
        status: this._buildStatus(vm, window),
      }
    }

    const token = String(leaseToken || '').trim() || crypto.randomUUID()
    const existingToken = this._pending.get(token)
    if (existingToken && existingToken.accountKey === accountKey && existingToken.sessionId === sid) {
      return {
        ok: true,
        reserved: false,
        duplicate: true,
        tracked: true,
        reason: null,
        newlyCapped: false,
        leaseToken: token,
        status: this._buildStatus(vm, window),
      }
    }
    if (existingToken) {
      this._pending.delete(token)
      this._unindexPendingEntry(existingToken)
    }

    const beforeStatus = this._buildStatus(vm, window)

    // Already committed today -> never double-count or reject.
    if (this._isCommittedInMemory(accountKey, sid)) {
      return {
        ok: true,
        reserved: false,
        duplicate: true,
        tracked: false,
        reason: null,
        newlyCapped: false,
        leaseToken: token,
        status: beforeStatus,
      }
    }

    const alreadyPending = Boolean(this._pendingByAccount.get(accountKey)?.has(sid))
    if (beforeStatus.active && beforeStatus.blocked && !alreadyPending) {
      return {
        ok: false,
        reserved: false,
        duplicate: false,
        tracked: false,
        reason: 'daily_session_limit',
        newlyCapped: false,
        leaseToken: token,
        status: beforeStatus,
      }
    }

    const entry = {
      leaseToken: token,
      accountKey,
      vmId: String(vm?.id || accountKey),
      sessionId: sid,
      reservedAt: ts,
      dayStartMs: window.dayStartMs,
      vm,
    }
    this._pending.set(token, entry)
    this._indexPendingEntry(entry)

    const afterStatus = this._buildStatus(vm, window)
    return {
      ok: true,
      reserved: !alreadyPending,
      duplicate: alreadyPending,
      tracked: true,
      reason: null,
      newlyCapped: !beforeStatus.blocked && afterStatus.blocked,
      leaseToken: token,
      status: afterStatus,
    }
  }

  /**
   * Commit a reserved (or directly supplied) new primary Anthropic session.
   * Always records committed primary sessions even when `limit === 0` or global gate is disabled
   * so observability and mid-day enabling remain accurate; O(1) idempotent dedup prevents duplicate DB writes.
   */
  commitReservation(leaseToken, { vm = null, sessionId = null, now = Date.now() } = {}) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    const window = this._ensureWindow(ts)
    const token = String(leaseToken || '').trim()
    const pendingEntry = token ? this._pending.get(token) || null : null
    const targetVm = vm || pendingEntry?.vm || null

    if (pendingEntry) {
      this._pending.delete(token)
      this._unindexPendingEntry(pendingEntry)
    }

    if (targetVm && !isAnthropicSessionVm(targetVm)) {
      return {
        recorded: false,
        duplicate: false,
        newlyCapped: false,
        vmId: targetVm?.id || null,
        accountKey: null,
        status: this._buildStatus(targetVm, window),
      }
    }

    const accountKey = (targetVm ? resolveAccountSessionKey(targetVm) : '') || pendingEntry?.accountKey || ''
    const sid = String(sessionId || pendingEntry?.sessionId || '').trim()
    const vmId = String(targetVm?.id || pendingEntry?.vmId || accountKey).trim() || null

    if (!accountKey || !sid) {
      return {
        recorded: false,
        duplicate: false,
        newlyCapped: false,
        vmId,
        accountKey: accountKey || null,
        status: targetVm ? this._buildStatus(targetVm, window) : null,
      }
    }

    const beforeStatus = targetVm ? this._buildStatus(targetVm, window) : null
    const inserted = this._recordCommittedInMemory(accountKey, sid, ts)
    if (inserted) {
      this._clearPendingSession(accountKey, sid)
      try {
        this._repo?.recordCreation?.({
          platform: this._platform,
          accountKey,
          dayKey: window.dayKey,
          sessionId: sid,
          vmId: vmId || accountKey,
          createdAt: ts,
        })
      } catch {}
    }

    const afterStatus = targetVm ? this._buildStatus(targetVm, window) : null
    return {
      recorded: inserted,
      duplicate: !inserted,
      newlyCapped: Boolean(beforeStatus && afterStatus && !beforeStatus.blocked && afterStatus.blocked),
      vmId,
      accountKey,
      status: afterStatus,
    }
  }

  /** Release a pre-commit pending reservation without counting it as a created session. */
  releaseReservation(leaseToken, now = Date.now()) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    const window = this._ensureWindow(ts)
    const token = String(leaseToken || '').trim()
    if (!token) {
      return { released: false, uncapped: false, vmId: null, accountKey: null, status: null }
    }
    const entry = this._pending.get(token)
    if (!entry) {
      return { released: false, uncapped: false, vmId: null, accountKey: null, status: null }
    }
    const beforeBlocked = entry.vm ? this._buildStatus(entry.vm, window).blocked : false
    this._pending.delete(token)
    this._unindexPendingEntry(entry)
    const afterStatus = entry.vm ? this._buildStatus(entry.vm, window) : null
    return {
      released: true,
      uncapped: Boolean(beforeBlocked && afterStatus && !afterStatus.blocked),
      vmId: entry.vmId,
      accountKey: entry.accountKey,
      status: afterStatus,
    }
  }
}

export function createDailySessionGate(options = {}) {
  return new DailySessionGate(options)
}
