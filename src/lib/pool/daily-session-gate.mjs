/**
 * Per-account VM daily new session creation control gate (Anthropic-first).
 *
 * Single source of truth for:
 * - `routing.quota.daily_session_gate` normalization, merge & strict validation
 * - Anthropic account tier resolution (`resolveAnthropicSessionTier`)
 * - Account session ledger key (`resolveAccountSessionKey`)
 * - Effective per-VM daily policy (`resolveEffectiveDailySessionPolicy`)
 * - Scheduler lease gating predicate (`shouldGateSchedulerLease`)
 * - Cross-process atomic reservation & commit + dual-DB persistent daily ledger (`DailySessionGate`)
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
// Cross-process DB lease TTL for crash-orphan recovery; live local handles renew this automatically.
const DEFAULT_DB_RESERVATION_TTL_MS = 900_000
const PRUNE_MIN_INTERVAL_MS = 3_600_000
const DEFAULT_HYDRATE_RETRY_BACKOFF_MS = Object.freeze([5_000, 15_000, 30_000, 60_000])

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
 * - Global switch `enabled: false`: master off (zero behavior change; per-VM overrides stay dormant).
 * - Global switch `enabled: true`:
 *   - Per-VM `daily_session_limit === 0`: explicit unlimited override (exempts VM).
 *   - Per-VM `daily_session_limit >= 1`: explicit per-VM cap override.
 *   - Absent / `null`: inherit global `tier_limits[tier_key]` (0 = unlimited, never falls back to `default`).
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
  if (!gate.enabled) {
    return {
      enabled: false,
      active: false,
      limit: 0,
      tier_key: tierKey,
      source: 'disabled',
    }
  }
  const override = vmQuotaOverrideOf(vm)
  const hasOverride =
    override != null && Object.hasOwn(override, 'daily_session_limit') && override.daily_session_limit != null
  if (hasOverride) {
    const limit = override.daily_session_limit
    return {
      enabled: true,
      active: limit > 0,
      limit,
      tier_key: tierKey,
      source: 'override',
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
 *
 * Security:
 * - Do NOT exempt `subagent_follow_parent`: caller-supplied `x-kin-parent-session`
 *   with a brand-new `session_id` must still be governed by the daily session gate.
 * - Do NOT exempt arbitrary `is_ephemeral_probe` requests (short prompts like
 *   "Explain TCP" must not bypass daily limits). Only genuine `is_admin_diagnostic`
 *   probes or verified same-session continuations (`session_hit`, `session_hit_after_wait`,
 *   or `ephemeral_follow_session` without an untrusted caller-supplied `parent_session_id`
 *   — including server-minted `summary_fork` compaction continuations) are exempted.
 */
export function shouldGateSchedulerLease(req, res) {
  if (res?.selected_node?.node_type !== 'claude_vm') return false
  if (req?.is_admin_diagnostic) return false
  const why = res?.explain?.affinity?.why
  if (why === 'session_hit' || why === 'session_hit_after_wait' || why === 'session_stand_in_hit') return false
  const parentSessionId =
    typeof req?.parent_session_id === 'string' ? req.parent_session_id.trim() : req?.parent_session_id
  const isSummaryFork = req?.session_id_source === 'summary_fork'
  if (why === 'ephemeral_follow_session' && (!parentSessionId || isSummaryFork)) return false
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
    this._onError = typeof options.onError === 'function' ? options.onError : null
    this._onHydrated = typeof options.onHydrated === 'function' ? options.onHydrated : null
    this._isLeaseActive = typeof options.isLeaseActive === 'function' ? options.isLeaseActive : null
    this._repo =
      options.repo ||
      new DailySessionGateRepo({
        db: options.db,
        pgPool: options.pgPool,
        onError: (op, err) => this._reportError(op, err),
      })
    this._retentionMs = Math.max(1, Number(options.retentionDays ?? DEFAULT_RETENTION_DAYS)) * 86_400_000
    this._explicitPendingTtlMs =
      options.pendingTtlMs != null && Number.isFinite(Number(options.pendingTtlMs))
        ? Math.max(1_000, Number(options.pendingTtlMs))
        : null
    this._dbReservationTtlMs = this._explicitPendingTtlMs ?? DEFAULT_DB_RESERVATION_TTL_MS
    this._window = null
    /** @type {Map<string, Map<string, number>>} accountKey -> Map<sessionId, createdAtMs> (current window) */
    this._committed = new Map()
    /** @type {Map<string, Set<string>>} accountKey -> Set<sessionId> (retention window / cross-day) */
    this._committedHistory = new Map()
    /** @type {Map<string, string[]>} bounded hot-path lookup cache: sessionId -> accountKeys[] */
    this._sessionAccountsCache = new Map()
    /** @type {Map<string, { leaseToken: string, accountKey: string, vmId: string, sessionId: string, reservedAt: number, dayStartMs: number, vm: object, isActive: (() => boolean) | null }>} */
    this._pending = new Map()
    /** @type {Map<string, Map<string, Set<string>>>} accountKey -> Map<sessionId, Set<leaseToken>> */
    this._pendingByAccount = new Map()
    this._lastPrunedAt = 0
    this._hydrationPromise = null
    this._hydrationGen = 0
    this._hydrating = false
    this._hydrated = false
    this._hydrationError = null
    this._lastWriteError = null
    this._pendingWrites = new Set()
    const rawBackoff = Array.isArray(options.hydrateRetryBackoffMs)
      ? options.hydrateRetryBackoffMs.map((n) => Math.max(10, Math.floor(Number(n)))).filter(Number.isFinite)
      : []
    this._hydrateRetryBackoffMs = rawBackoff.length ? rawBackoff : DEFAULT_HYDRATE_RETRY_BACKOFF_MS
    this._hydrateRetryTimer = null
    this._hydrateRetryAttempt = 0
    this._lastHydrateRetryAt = 0
    this._closed = false
  }

  close() {
    this._closed = true
    this._clearHydrateRetryTimer()
  }

  stop() {
    this.close()
  }

  _clearHydrateRetryTimer() {
    if (this._hydrateRetryTimer) {
      clearTimeout(this._hydrateRetryTimer)
      this._hydrateRetryTimer = null
    }
  }

  _notifyHydrated(res) {
    try {
      this._onHydrated?.(res)
    } catch {}
  }

  _scheduleHydrateRecovery(now = Date.now()) {
    if (this._closed || !this._config.enabled || !this._hydrationError) return
    if (this._hydrateRetryTimer || this._hydrating) return
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    this._lastHydrateRetryAt = ts
    const idx = Math.min(this._hydrateRetryAttempt, this._hydrateRetryBackoffMs.length - 1)
    const delayMs = this._hydrateRetryBackoffMs[idx]
    this._hydrateRetryAttempt += 1
    this._hydrateRetryTimer = setTimeout(() => {
      this._hydrateRetryTimer = null
      if (this._closed || !this._config.enabled || !this._hydrationError) return
      this._attemptHydrateRecovery(Date.now())
    }, delayMs)
    this._hydrateRetryTimer.unref?.()
  }

  _attemptHydrateRecovery(now = Date.now()) {
    if (this._closed || !this._config.enabled || !this._hydrationError || this._hydrating) return false
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    this._lastHydrateRetryAt = ts
    if (this._repo?.isPgAsyncMode) {
      this._startAsyncHydration(ts)
      return true
    }
    try {
      this.hydrate(ts)
    } catch {
      // hydrate() already recorded _hydrationError and scheduled the next backoff retry.
    }
    return true
  }

  /**
   * Throttled recovery trigger safe to call from telemetry / status refresh loops
   * when hydration previously failed (`hydrationError != null`).
   */
  maybeRetryHydration(now = Date.now()) {
    if (this._closed || !this._config.enabled || !this._hydrationError || this._hydrating) return false
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    const idx = Math.min(Math.max(0, this._hydrateRetryAttempt - 1), this._hydrateRetryBackoffMs.length - 1)
    const minIntervalMs = this._hydrateRetryBackoffMs[idx]
    if (this._lastHydrateRetryAt && ts - this._lastHydrateRetryAt < minIntervalMs) return false
    this._clearHydrateRetryTimer()
    return this._attemptHydrateRecovery(ts)
  }

  _reportError(op, err) {
    if (this._onError) {
      try {
        this._onError(op, err)
        return
      } catch {}
    }
    try {
      console.warn(`[daily-session-gate] ${op} failed:`, err?.message || err)
    } catch {}
  }

  getConfig() {
    this._syncConfig(Date.now())
    return {
      enabled: this._config.enabled,
      reset_timezone: this._config.reset_timezone,
      tier_limits: { ...this._config.tier_limits },
    }
  }

  get isHydrating() {
    return this._hydrating
  }

  get hydrationError() {
    return this._hydrationError
  }

  get lastWriteError() {
    return this._lastWriteError
  }

  whenReady() {
    return this._hydrationPromise || Promise.resolve()
  }

  async flushPendingWrites() {
    if (!this._pendingWrites.size) return { ok: true, failed: 0 }
    const settled = await Promise.allSettled([...this._pendingWrites])
    const failed = settled.filter((r) => r.status === 'rejected').length
    return { ok: failed === 0, failed }
  }

  rebind(db, { pgPool } = {}) {
    this._repo?.rebind?.(db, { pgPool })
    this._committed.clear()
    this._committedHistory.clear()
    this._sessionAccountsCache.clear()
    this._window = null
    this._hydrated = false
    this._hydrationError = null
    this._hydrating = false
    this._hydrationPromise = null
    this._hydrateRetryAttempt = 0
    this._lastHydrateRetryAt = 0
    this._clearHydrateRetryTimer()
  }

  _syncConfig(now) {
    if (!this._getRoutingConfig) return false
    const next = normalizeDailySessionGate(extractGateSource(this._getRoutingConfig()))
    return this._applyConfig(next, now).timezoneChanged
  }

  _applyConfig(nextConfig, now) {
    const prev = this._config
    const timezoneChanged = prev.reset_timezone !== nextConfig.reset_timezone
    const newlyEnabled = !prev.enabled && nextConfig.enabled
    const changed =
      timezoneChanged ||
      prev.enabled !== nextConfig.enabled ||
      DAILY_SESSION_TIERS.some((tier) => prev.tier_limits[tier] !== nextConfig.tier_limits[tier])
    this._config = nextConfig
    if (nextConfig.enabled && (newlyEnabled || (timezoneChanged && this._window))) {
      this._handleWindowOrEnableTransition(now)
    } else if (!nextConfig.enabled && prev.enabled) {
      this._hydrating = false
      this._hydrationError = null
      this._hydrateRetryAttempt = 0
      this._lastHydrateRetryAt = 0
      this._clearHydrateRetryTimer()
    }
    return { changed, timezoneChanged, newlyEnabled }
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
    if (this._hydrationPromise) {
      await this._hydrationPromise
    }
    return res
  }

  _startAsyncHydration(ts) {
    this._clearHydrateRetryTimer()
    const gen = ++this._hydrationGen
    this._hydrating = true
    const p = this.hydrateAsync(ts)
      .then((res) => {
        if (this._hydrationGen === gen) {
          this._hydrating = false
          this._hydrationPromise = null
          this._notifyHydrated(res)
        }
        return res
      })
      .catch((err) => {
        if (this._hydrationGen === gen) {
          this._hydrating = false
          this._hydrationPromise = null
          this._hydrationError = err
          this._scheduleHydrateRecovery(Date.now())
        }
        throw err
      })
    // Prevent unhandled rejection crashes when callers use sync reloadConfig;
    // the error remains recorded in `this._hydrationError` so admission fails closed.
    p.catch(() => {})
    this._hydrationPromise = p
    return p
  }

  _handleWindowOrEnableTransition(now) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    const nextWindow = resolveDayWindow(ts, this._config.reset_timezone)
    this._window = nextWindow
    this._pruneInMemoryCommitted(nextWindow.dayStartMs)
    this._rebuildPendingIndex(nextWindow.dayStartMs)
    if (!this._config.enabled) return
    if (this._repo?.isPgAsyncMode) {
      this._startAsyncHydration(ts)
    } else if (typeof this._repo?.listSince === 'function') {
      const wasDegraded = this._hydrationError != null
      try {
        const sinceMs = Math.min(nextWindow.dayStartMs, ts - this._retentionMs)
        const rows = this._repo.listSince(this._platform, sinceMs)
        const loaded = this._mergeRows(rows, nextWindow.dayStartMs)
        this._hydrated = true
        this._hydrationError = null
        this._hydrateRetryAttempt = 0
        this._lastHydrateRetryAt = 0
        this._clearHydrateRetryTimer()
        if (wasDegraded) {
          this._notifyHydrated({ loaded, window: nextWindow })
        }
      } catch (err) {
        this._hydrationError = err
        this._reportError('hydrate', err)
        this._scheduleHydrateRecovery(ts)
      }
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
      this._handleWindowOrEnableTransition(ts)
      return this._window
    }
    if (this._window.dayStartMs !== nextWindow.dayStartMs) {
      this._window = nextWindow
      this._pruneInMemoryCommitted(nextWindow.dayStartMs)
      this._rebuildPendingIndex(nextWindow.dayStartMs)
      if (this._config.enabled) this._maybePruneDb(ts)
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

  /**
   * Preserve ALL live in-flight reservations across midnight rollovers and timezone switches
   * because an in-flight request that commits after midnight will land in the new day window.
   */
  _rebuildPendingIndex(dayStartMs) {
    this._pendingByAccount.clear()
    for (const entry of this._pending.values()) {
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

  _isEntryLive(entry) {
    if (typeof entry?.isActive === 'function') {
      try {
        return Boolean(entry.isActive())
      } catch {
        return true
      }
    }
    if (this._isLeaseActive) {
      try {
        return Boolean(this._isLeaseActive(entry.leaseToken))
      } catch {
        return true
      }
    }
    // Without an explicit TTL override, in-process tracked reservations stay alive until
    // explicitly committed or released (never prematurely dropped at 180s while in-flight).
    return this._explicitPendingTtlMs === null
  }

  _sweepExpiredPending(now) {
    if (this._pending.size === 0) return
    for (const [token, entry] of this._pending.entries()) {
      if (this._isEntryLive(entry)) continue
      const ttl = this._explicitPendingTtlMs ?? this._dbReservationTtlMs
      if (now - entry.reservedAt >= ttl) {
        this._pending.delete(token)
        this._unindexPendingEntry(entry)
      }
    }
  }

  /** Renew DB lease expiry for all live in-process reservations so peer instances respect them. */
  heartbeatReservations(now = Date.now()) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    if (!this._pending.size) return 0
    const liveTokens = []
    for (const [token, entry] of this._pending.entries()) {
      if (this._isEntryLive(entry)) liveTokens.push(token)
    }
    if (!liveTokens.length) return 0
    try {
      return this._repo?.touchReservations?.(liveTokens, ts + this._dbReservationTtlMs) || 0
    } catch {
      return 0
    }
  }

  _syncLiveSqliteReservations(now) {
    if (!this._pending.size || this._repo?.isPgAsyncMode) return
    if (typeof this._repo?.touchReservations !== 'function') return
    const liveTokens = []
    for (const [token, entry] of this._pending.entries()) {
      if (this._isEntryLive(entry)) liveTokens.push(token)
    }
    if (!liveTokens.length) return
    try {
      this._repo.touchReservations(liveTokens, now + this._dbReservationTtlMs)
    } catch {}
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

  _isCommittedInHistory(accountKey, sessionId) {
    return Boolean(
      this._committed.get(accountKey)?.has(sessionId) || this._committedHistory.get(accountKey)?.has(sessionId),
    )
  }

  _recordCommittedInMemory(accountKey, sessionId, createdAt, { inWindow = true } = {}) {
    this._sessionAccountsCache.delete(sessionId)
    let history = this._committedHistory.get(accountKey)
    if (!history) {
      history = new Set()
      this._committedHistory.set(accountKey, history)
    }
    history.add(sessionId)
    if (!inWindow) return false
    let sessions = this._committed.get(accountKey)
    if (!sessions) {
      sessions = new Map()
      this._committed.set(accountKey, sessions)
    }
    if (sessions.has(sessionId)) return false
    sessions.set(sessionId, createdAt)
    return true
  }

  _rollbackCommittedInMemory(accountKey, sessionId, { hadInHistory = false } = {}) {
    this._sessionAccountsCache.delete(sessionId)
    const sessions = this._committed.get(accountKey)
    if (sessions) {
      sessions.delete(sessionId)
      if (sessions.size === 0) this._committed.delete(accountKey)
    }
    if (!hadInHistory) {
      const history = this._committedHistory.get(accountKey)
      if (history) {
        history.delete(sessionId)
        if (history.size === 0) this._committedHistory.delete(accountKey)
      }
    }
  }

  _mergeRows(rows, dayStartMs) {
    let loaded = 0
    for (const row of rows || []) {
      const accountKey = String(row?.account_key || '').trim()
      const sessionId = String(row?.session_id || '').trim()
      const createdAt = Number(row?.created_at)
      if (!accountKey || !sessionId || !Number.isFinite(createdAt)) continue
      const inWindow = createdAt >= dayStartMs
      if (this._recordCommittedInMemory(accountKey, sessionId, Math.floor(createdAt), { inWindow })) {
        loaded += 1
        this._clearPendingSession(accountKey, sessionId)
      }
    }
    return loaded
  }

  /** Synchronous startup / re-hydration for SQLite. Skips DB query when disabled. */
  hydrate(now = Date.now()) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    const window = this._ensureWindow(ts)
    if (!this._config.enabled) {
      return { loaded: 0, skipped: true, window }
    }
    this._pruneInMemoryCommitted(window.dayStartMs)
    const wasDegraded = this._hydrationError != null
    if (!this._repo || typeof this._repo.listSince !== 'function') {
      this._hydrated = true
      this._hydrationError = null
      this._hydrateRetryAttempt = 0
      this._lastHydrateRetryAt = 0
      this._clearHydrateRetryTimer()
      const res = { loaded: 0, window }
      if (wasDegraded) this._notifyHydrated(res)
      return res
    }
    try {
      const sinceMs = Math.min(window.dayStartMs, ts - this._retentionMs)
      const rows = this._repo.listSince(this._platform, sinceMs)
      const loaded = this._mergeRows(rows, window.dayStartMs)
      this._rebuildPendingIndex(window.dayStartMs)
      this._hydrated = true
      this._hydrationError = null
      this._hydrateRetryAttempt = 0
      this._lastHydrateRetryAt = 0
      this._clearHydrateRetryTimer()
      const res = { loaded, window }
      if (wasDegraded) this._notifyHydrated(res)
      return res
    } catch (err) {
      this._hydrated = false
      this._hydrationError = err
      this._reportError('hydrate', err)
      this._scheduleHydrateRecovery(ts)
      throw err
    }
  }

  /** Async startup / re-hydration for PostgreSQL 18 (and SQLite fallback). Skips DB query when disabled. */
  async hydrateAsync(now = Date.now()) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    const window = this._ensureWindow(ts)
    if (!this._config.enabled) {
      return { loaded: 0, skipped: true, window }
    }
    this._pruneInMemoryCommitted(window.dayStartMs)
    const wasDegraded = this._hydrationError != null
    if (!this._repo || typeof this._repo.listSinceAsync !== 'function') {
      this._hydrated = true
      this._hydrationError = null
      this._hydrateRetryAttempt = 0
      this._lastHydrateRetryAt = 0
      this._clearHydrateRetryTimer()
      const res = { loaded: 0, window }
      if (wasDegraded && !this._hydrating) this._notifyHydrated(res)
      return res
    }
    try {
      const sinceMs = Math.min(window.dayStartMs, ts - this._retentionMs)
      const rows = await this._repo.listSinceAsync(this._platform, sinceMs)
      const activeWindow = this._window || window
      const loaded = this._mergeRows(rows, activeWindow.dayStartMs)
      this._rebuildPendingIndex(activeWindow.dayStartMs)
      this._hydrated = true
      this._hydrationError = null
      this._hydrateRetryAttempt = 0
      this._lastHydrateRetryAt = 0
      this._clearHydrateRetryTimer()
      const res = { loaded, window: activeWindow }
      if (wasDegraded && !this._hydrating) this._notifyHydrated(res)
      return res
    } catch (err) {
      this._hydrated = false
      this._hydrationError = err
      this._reportError('hydrateAsync', err)
      this._scheduleHydrateRecovery(ts)
      throw err
    }
  }

  _usedCount(accountKey) {
    return this._committed.get(accountKey)?.size || 0
  }

  _pendingCount(accountKey) {
    return this._pendingByAccount.get(accountKey)?.size || 0
  }

  _effectiveCounts(accountKey, window, now) {
    if (!accountKey) return { used: 0, pending: 0 }
    if (!this._repo?.isPgAsyncMode && typeof this._repo?.accountCounts === 'function') {
      try {
        this._syncLiveSqliteReservations(now)
        const dbCounts = this._repo.accountCounts(this._platform, accountKey, window.dayStartMs, now)
        if (dbCounts) return dbCounts
      } catch (err) {
        this._reportError('accountCounts', err)
      }
    }
    return {
      used: this._usedCount(accountKey),
      pending: this._pendingCount(accountKey),
    }
  }

  _buildStatus(vm, window, { now = Date.now(), countsOverride = null } = {}) {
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
    if (!policy.enabled) {
      return {
        enabled: false,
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
        source: 'disabled',
      }
    }
    const accountKey = resolveAccountSessionKey(vm)
    const { used, pending } = countsOverride || this._effectiveCounts(accountKey, window, now)
    const limit = policy.limit
    const active = policy.active && limit > 0
    const degraded = active && (this._hydrating || this._hydrationError != null)
    const remaining = active ? (degraded ? 0 : Math.max(0, limit - used - pending)) : null
    const blocked = active && (degraded || used + pending >= limit)
    return {
      enabled: policy.enabled,
      active,
      used,
      pending,
      limit,
      remaining,
      blocked,
      ...(this._hydrating ? { hydrating: true } : {}),
      ...(this._hydrationError ? { degraded: true } : {}),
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
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    const window = this._ensureWindow(ts)
    return this._buildStatus(vm, window, { now: ts })
  }

  isVmNewSessionsBlocked(vm, now = Date.now()) {
    return this.statusForVm(vm, now).blocked
  }

  /**
   * Recognize sessions committed on `vm`'s account either today OR on a prior day
   * so cross-day session resumes are allowed even when today's cap is full.
   */
  hasCommittedSession(vm, sessionId, now = Date.now()) {
    if (!isAnthropicSessionVm(vm)) return false
    const sid = String(sessionId || '').trim()
    if (!sid) return false
    this._ensureWindow(now)
    const accountKey = resolveAccountSessionKey(vm)
    if (!accountKey) return false
    if (this._isCommittedInHistory(accountKey, sid)) return true
    if (!this._repo?.isPgAsyncMode && typeof this._repo?.hasCommittedSession === 'function') {
      try {
        if (this._repo.hasCommittedSession(this._platform, accountKey, sid)) {
          this._recordCommittedInMemory(accountKey, sid, 0, { inWindow: false })
          return true
        }
      } catch (err) {
        this._reportError('hasCommittedSession', err)
      }
    }
    return false
  }

  async hasCommittedSessionAsync(vm, sessionId, now = Date.now()) {
    if (!isAnthropicSessionVm(vm)) return false
    const sid = String(sessionId || '').trim()
    if (!sid) return false
    await this.whenReady().catch(() => {})
    this._ensureWindow(now)
    const accountKey = resolveAccountSessionKey(vm)
    if (!accountKey) return false
    if (this._isCommittedInHistory(accountKey, sid)) return true
    if (typeof this._repo?.hasCommittedSessionAsync === 'function') {
      const hit = await this._repo.hasCommittedSessionAsync(this._platform, accountKey, sid)
      if (hit) {
        this._recordCommittedInMemory(accountKey, sid, 0, { inWindow: false })
        return true
      }
    }
    return false
  }

  /** Find all `accountKey`s where `sessionId` was previously committed (any day). */
  async findCommittedAccountsForSessionAsync(sessionId, now = Date.now()) {
    const sid = String(sessionId || '').trim()
    if (!sid) return []
    if (!this._config.enabled) return []
    await this.whenReady().catch(() => {})
    this._ensureWindow(now)
    const cached = this._sessionAccountsCache.get(sid)
    if (cached !== undefined) return cached
    const accounts = new Set()
    for (const [acc, set] of this._committedHistory.entries()) {
      if (set.has(sid)) accounts.add(acc)
    }
    for (const [acc, map] of this._committed.entries()) {
      if (map.has(sid)) accounts.add(acc)
    }
    if (typeof this._repo?.findCommittedAccountsForSessionAsync === 'function') {
      try {
        const dbAccounts = await this._repo.findCommittedAccountsForSessionAsync(this._platform, sid)
        for (const acc of dbAccounts || []) {
          accounts.add(acc)
          this._recordCommittedInMemory(acc, sid, 0, { inWindow: false })
        }
      } catch (err) {
        this._reportError('findCommittedAccountsForSessionAsync', err)
      }
    }
    const result = [...accounts]
    if (this._sessionAccountsCache.size >= 4096) {
      this._sessionAccountsCache.delete(this._sessionAccountsCache.keys().next().value)
    }
    this._sessionAccountsCache.set(sid, result)
    return result
  }

  canAcceptNewSession(vm, sessionId, now = Date.now()) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    const window = this._ensureWindow(ts)
    const status = this._buildStatus(vm, window, { now: ts })
    if (!isAnthropicSessionVm(vm) || !status.active) {
      return { ok: true, reason: null, status }
    }
    const sid = String(sessionId || '').trim()
    const accountKey = resolveAccountSessionKey(vm)
    if (sid && accountKey) {
      if (this.hasCommittedSession(vm, sid, ts) || this._pendingByAccount.get(accountKey)?.has(sid)) {
        return { ok: true, reason: null, status }
      }
    }
    if (this._hydrating) {
      return { ok: false, reason: 'daily_session_gate_hydrating', hydrating: true, status }
    }
    if (this._hydrationError) {
      return { ok: false, reason: 'daily_session_gate_unavailable', error: this._hydrationError, status }
    }
    if (status.blocked) {
      return { ok: false, reason: 'daily_session_limit', status }
    }
    return { ok: true, reason: null, status }
  }

  async canAcceptNewSessionAsync(vm, sessionId, now = Date.now()) {
    await this.whenReady().catch(() => {})
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    if (this._config.enabled && this._hydrationError) {
      await this.hydrateAsync(ts).catch(() => {})
    }
    if (sessionId && (await this.hasCommittedSessionAsync(vm, sessionId, ts).catch(() => false))) {
      return { ok: true, reason: null, status: this.statusForVm(vm, ts) }
    }
    return this.canAcceptNewSession(vm, sessionId, ts)
  }

  /**
   * Synchronous check & reserve (atomic via SQLite `BEGIN IMMEDIATE` when SQLite DB is bound).
   * - Global disabled (`enabled: false`): strict no-op (zero memory/DB mutations).
   * - Cross-day committed session: allowed without consuming today's cap.
   * - Hydrating or hydrate-failed (PG): fail closed when active.
   */
  tryReserveNewSession({ vm, sessionId, leaseToken, now = Date.now(), isActive = null } = {}) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    const window = this._ensureWindow(ts)
    if (!this._config.enabled || !isAnthropicSessionVm(vm)) {
      return {
        ok: true,
        reserved: false,
        duplicate: false,
        tracked: false,
        reason: null,
        newlyCapped: false,
        leaseToken: leaseToken || null,
        status: this._buildStatus(vm, window, { now: ts }),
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
        status: this._buildStatus(vm, window, { now: ts }),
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
        status: this._buildStatus(vm, window, { now: ts }),
      }
    }
    if (existingToken) {
      this._pending.delete(token)
      this._unindexPendingEntry(existingToken)
    }

    const beforeStatus = this._buildStatus(vm, window, { now: ts })

    // Cross-day or same-day committed session -> never double-count or reject.
    if (this.hasCommittedSession(vm, sid, ts)) {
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

    if (beforeStatus.active && this._hydrating) {
      return {
        ok: false,
        reserved: false,
        duplicate: false,
        tracked: false,
        reason: 'daily_session_gate_hydrating',
        hydrating: true,
        newlyCapped: false,
        leaseToken: token,
        status: beforeStatus,
      }
    }
    if (beforeStatus.active && this._hydrationError) {
      return {
        ok: false,
        reserved: false,
        duplicate: false,
        tracked: false,
        reason: 'daily_session_gate_unavailable',
        error: this._hydrationError,
        newlyCapped: false,
        leaseToken: token,
        status: beforeStatus,
      }
    }

    // Atomic SQLite cross-process reservation path.
    if (
      !this._repo?.isPgAsyncMode &&
      typeof this._repo?.tryReserveAtomic === 'function' &&
      this._repo.hasPersistentStore
    ) {
      this._syncLiveSqliteReservations(ts)
      let dbRes
      try {
        dbRes = this._repo.tryReserveAtomic({
          platform: this._platform,
          accountKey,
          sessionId: sid,
          vmId: String(vm?.id || accountKey),
          leaseToken: token,
          dayStartMs: window.dayStartMs,
          limit: beforeStatus.limit,
          active: beforeStatus.active,
          now: ts,
          expiresAt: ts + this._dbReservationTtlMs,
        })
      } catch (err) {
        this._reportError('tryReserveAtomic', err)
        return {
          ok: false,
          reserved: false,
          duplicate: false,
          tracked: false,
          reason: 'daily_session_gate_unavailable',
          error: err,
          newlyCapped: false,
          leaseToken: token,
          status: beforeStatus,
        }
      }
      if (dbRes) {
        const counts = { used: dbRes.used, pending: dbRes.pending }
        const afterStatus = this._buildStatus(vm, window, { now: ts, countsOverride: counts })
        if (dbRes.alreadyCommitted) {
          this._recordCommittedInMemory(accountKey, sid, 0, { inWindow: false })
          return {
            ok: true,
            reserved: false,
            duplicate: true,
            tracked: false,
            reason: null,
            newlyCapped: false,
            leaseToken: token,
            status: afterStatus,
          }
        }
        if (!dbRes.ok) {
          return {
            ok: false,
            reserved: false,
            duplicate: false,
            tracked: false,
            reason: 'daily_session_limit',
            newlyCapped: false,
            leaseToken: token,
            status: afterStatus,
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
          isActive: typeof isActive === 'function' ? isActive : null,
        }
        this._pending.set(token, entry)
        this._indexPendingEntry(entry)
        return {
          ok: true,
          reserved: Boolean(dbRes.reserved),
          duplicate: Boolean(dbRes.duplicate),
          tracked: true,
          reason: null,
          newlyCapped: !beforeStatus.blocked && afterStatus.blocked,
          leaseToken: token,
          status: afterStatus,
        }
      }
    }

    // In-memory (no DB bound or PG sync fallback) path.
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
      isActive: typeof isActive === 'function' ? isActive : null,
    }
    this._pending.set(token, entry)
    this._indexPendingEntry(entry)

    const afterStatus = this._buildStatus(vm, window, { now: ts })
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
   * Async admission & atomic cross-process reservation (preferred on async hot paths & PG 18).
   * - Awaits pending timezone/startup hydration (`whenReady()`), eliminating PG hot-switch gaps.
   * - Recovers from prior hydrate failure or fails closed if DB remains unreachable.
   * - Uses `pg_advisory_xact_lock` in PG mode and `BEGIN IMMEDIATE` in SQLite mode.
   */
  async tryReserveNewSessionAsync({ vm, sessionId, leaseToken, now = Date.now(), isActive = null } = {}) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    this._ensureWindow(ts)
    if (!this._config.enabled || !isAnthropicSessionVm(vm)) {
      return this.tryReserveNewSession({ vm, sessionId, leaseToken, now: ts, isActive })
    }

    // Always wait for any in-flight timezone/startup hydration before admitting.
    if (this._hydrationPromise) {
      await this._hydrationPromise.catch(() => {})
    }
    if (this._hydrationError) {
      await this.hydrateAsync(ts).catch(() => {})
    }

    const window = this._ensureWindow(ts)
    if (!this._repo?.isPgAsyncMode) {
      return this.tryReserveNewSession({ vm, sessionId, leaseToken, now: ts, isActive })
    }

    const accountKey = resolveAccountSessionKey(vm)
    const sid = String(sessionId || '').trim()
    const token = String(leaseToken || '').trim() || crypto.randomUUID()
    if (!accountKey || !sid) {
      return {
        ok: true,
        reserved: false,
        duplicate: false,
        tracked: false,
        reason: null,
        newlyCapped: false,
        leaseToken: token,
        status: this._buildStatus(vm, window, { now: ts }),
      }
    }

    const beforeStatus = this._buildStatus(vm, window, { now: ts })
    if (beforeStatus.active && this._hydrationError) {
      return {
        ok: false,
        reserved: false,
        duplicate: false,
        tracked: false,
        reason: 'daily_session_gate_unavailable',
        error: this._hydrationError,
        newlyCapped: false,
        leaseToken: token,
        status: beforeStatus,
      }
    }

    // Full PG pool with `.connect()`: run cross-process atomic advisory-locked transaction.
    const pgPool = this._repo?._resolvePgPool?.()
    if (pgPool && typeof pgPool.connect === 'function' && typeof this._repo.tryReserveAtomicAsync === 'function') {
      let dbRes
      try {
        dbRes = await this._repo.tryReserveAtomicAsync({
          platform: this._platform,
          accountKey,
          sessionId: sid,
          vmId: String(vm?.id || accountKey),
          leaseToken: token,
          dayStartMs: window.dayStartMs,
          limit: beforeStatus.limit,
          active: beforeStatus.active,
          now: ts,
          expiresAt: ts + this._dbReservationTtlMs,
        })
      } catch (err) {
        this._reportError('tryReserveAtomicAsync', err)
        return {
          ok: false,
          reserved: false,
          duplicate: false,
          tracked: false,
          reason: 'daily_session_gate_unavailable',
          error: err,
          newlyCapped: false,
          leaseToken: token,
          status: beforeStatus,
        }
      }
      if (dbRes) {
        const afterStatus = this._buildStatus(vm, window, {
          now: ts,
          countsOverride: { used: dbRes.used, pending: dbRes.pending },
        })
        if (dbRes.alreadyCommitted) {
          this._recordCommittedInMemory(accountKey, sid, 0, { inWindow: false })
          return {
            ok: true,
            reserved: false,
            duplicate: true,
            tracked: false,
            reason: null,
            newlyCapped: false,
            leaseToken: token,
            status: afterStatus,
          }
        }
        if (!dbRes.ok) {
          return {
            ok: false,
            reserved: false,
            duplicate: false,
            tracked: false,
            reason: 'daily_session_limit',
            newlyCapped: false,
            leaseToken: token,
            status: afterStatus,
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
          isActive: typeof isActive === 'function' ? isActive : null,
        }
        this._pending.set(token, entry)
        this._indexPendingEntry(entry)
        return {
          ok: true,
          reserved: Boolean(dbRes.reserved),
          duplicate: Boolean(dbRes.duplicate),
          tracked: true,
          reason: null,
          newlyCapped: !beforeStatus.blocked && afterStatus.blocked,
          leaseToken: token,
          status: afterStatus,
        }
      }
    }

    // Lightweight PG mock pool (no `.connect()`): hydration already completed above, delegate safely.
    if (await this.hasCommittedSessionAsync(vm, sid, ts).catch(() => false)) {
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
    return this.tryReserveNewSession({ vm, sessionId, leaseToken: token, now: ts, isActive })
  }

  /**
   * Commit a reserved (or directly supplied) new primary Anthropic session.
   * - Global disabled (`enabled: false`): strict no-op, ZERO DB writes.
   * - Re-verifies the cap at commit time so even after an explicit TTL expiry or direct commit,
   *   `used` cannot exceed `limit`.
   * - On PG async mode, surfaces write errors via `onError` + `lastWriteError` and rolls back
   *   optimistic in-memory dedup so retries persist cleanly instead of silently dropping records.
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

    if (!this._config.enabled) {
      return {
        recorded: false,
        duplicate: false,
        rejected: false,
        persisted: false,
        newlyCapped: false,
        vmId: targetVm?.id || pendingEntry?.vmId || null,
        accountKey: null,
        status: targetVm ? this._buildStatus(targetVm, window, { now: ts }) : null,
      }
    }

    if (targetVm && !isAnthropicSessionVm(targetVm)) {
      return {
        recorded: false,
        duplicate: false,
        rejected: false,
        persisted: false,
        newlyCapped: false,
        vmId: targetVm?.id || null,
        accountKey: null,
        status: this._buildStatus(targetVm, window, { now: ts }),
      }
    }

    const accountKey = (targetVm ? resolveAccountSessionKey(targetVm) : '') || pendingEntry?.accountKey || ''
    const sid = String(sessionId || pendingEntry?.sessionId || '').trim()
    const vmId = String(targetVm?.id || pendingEntry?.vmId || accountKey).trim() || null

    if (!accountKey || !sid) {
      return {
        recorded: false,
        duplicate: false,
        rejected: false,
        persisted: false,
        newlyCapped: false,
        vmId,
        accountKey: accountKey || null,
        status: targetVm ? this._buildStatus(targetVm, window, { now: ts }) : null,
      }
    }

    const beforeStatus = targetVm ? this._buildStatus(targetVm, window, { now: ts }) : null
    const policy = targetVm ? resolveEffectiveDailySessionPolicy(targetVm, this._config) : { active: false, limit: 0 }

    // Atomic SQLite cross-process commit path.
    if (!this._repo?.isPgAsyncMode && typeof this._repo?.commitAtomic === 'function' && this._repo.hasPersistentStore) {
      this._syncLiveSqliteReservations(ts)
      let dbRes
      try {
        dbRes = this._repo.commitAtomic({
          platform: this._platform,
          accountKey,
          dayKey: window.dayKey,
          sessionId: sid,
          vmId: vmId || accountKey,
          leaseToken: token,
          dayStartMs: window.dayStartMs,
          limit: policy.limit,
          active: policy.active,
          now: ts,
        })
      } catch (err) {
        this._lastWriteError = err
        this._reportError('commitAtomic', err)
        return {
          recorded: false,
          duplicate: false,
          rejected: false,
          persisted: false,
          error: err,
          newlyCapped: false,
          vmId,
          accountKey,
          status: beforeStatus,
        }
      }
      if (dbRes) {
        const afterStatus = targetVm
          ? this._buildStatus(targetVm, window, {
              now: ts,
              countsOverride: { used: dbRes.used, pending: dbRes.pending },
            })
          : null
        if (dbRes.rejected) {
          this._clearPendingSession(accountKey, sid)
          return {
            recorded: false,
            duplicate: false,
            rejected: true,
            reason: dbRes.reason || 'daily_session_limit',
            persisted: false,
            newlyCapped: false,
            vmId,
            accountKey,
            status: afterStatus,
          }
        }
        if (dbRes.recorded) {
          this._recordCommittedInMemory(accountKey, sid, ts, { inWindow: true })
        } else if (dbRes.duplicate) {
          this._recordCommittedInMemory(accountKey, sid, 0, { inWindow: false })
        }
        this._clearPendingSession(accountKey, sid)
        return {
          recorded: Boolean(dbRes.recorded),
          duplicate: Boolean(dbRes.duplicate),
          rejected: false,
          persisted: Boolean(dbRes.persisted),
          newlyCapped: Boolean(beforeStatus && afterStatus && !beforeStatus.blocked && afterStatus.blocked),
          vmId,
          accountKey,
          status: afterStatus,
        }
      }
    }

    // In-memory / PG sync path: check cross-day dedup first.
    if (this._isCommittedInHistory(accountKey, sid)) {
      this._clearPendingSession(accountKey, sid)
      const afterStatus = targetVm ? this._buildStatus(targetVm, window, { now: ts }) : null
      return {
        recorded: false,
        duplicate: true,
        rejected: false,
        persisted: true,
        newlyCapped: false,
        vmId,
        accountKey,
        status: afterStatus,
      }
    }

    // Re-check cap excluding this session's own pending tokens.
    if (policy.active && policy.limit > 0) {
      const used = this._usedCount(accountKey)
      let otherPending = 0
      const bySession = this._pendingByAccount.get(accountKey)
      if (bySession) {
        for (const otherSid of bySession.keys()) {
          if (otherSid !== sid) otherPending += 1
        }
      }
      if (used + otherPending >= policy.limit) {
        this._clearPendingSession(accountKey, sid)
        const afterStatus = targetVm ? this._buildStatus(targetVm, window, { now: ts }) : null
        return {
          recorded: false,
          duplicate: false,
          rejected: true,
          reason: 'daily_session_limit',
          persisted: false,
          newlyCapped: false,
          vmId,
          accountKey,
          status: afterStatus,
        }
      }
    }

    const hadInHistory = Boolean(this._committedHistory.get(accountKey)?.has(sid))
    const inserted = this._recordCommittedInMemory(accountKey, sid, ts, { inWindow: true })
    let pendingWrite = null
    if (inserted) {
      this._clearPendingSession(accountKey, sid)
      if (this._repo?.isPgAsyncMode && typeof this._repo.commitAtomicAsync === 'function') {
        const writeP = this._repo
          .commitAtomicAsync({
            platform: this._platform,
            accountKey,
            dayKey: window.dayKey,
            sessionId: sid,
            vmId: vmId || accountKey,
            leaseToken: token,
            dayStartMs: window.dayStartMs,
            limit: policy.limit,
            active: policy.active,
            now: ts,
          })
          .then((res) => {
            if (res?.rejected) {
              this._rollbackCommittedInMemory(accountKey, sid, { hadInHistory })
            }
            return res
          })
          .catch((err) => {
            this._lastWriteError = err
            this._rollbackCommittedInMemory(accountKey, sid, { hadInHistory })
            this._reportError('commitReservation', err)
            throw err
          })
          .finally(() => {
            this._pendingWrites.delete(writeP)
          })
        // Attach a passive handler so callers who do not inspect `pendingWrite`
        // do not crash Node with UnhandledPromiseRejection, while `pendingWrite`
        // itself still rejects if awaited explicitly.
        writeP.catch(() => {})
        this._pendingWrites.add(writeP)
        pendingWrite = writeP
      } else if (typeof this._repo?.recordCreation === 'function') {
        try {
          this._repo.recordCreation({
            platform: this._platform,
            accountKey,
            dayKey: window.dayKey,
            sessionId: sid,
            vmId: vmId || accountKey,
            createdAt: ts,
          })
        } catch (err) {
          this._lastWriteError = err
          this._rollbackCommittedInMemory(accountKey, sid, { hadInHistory })
          this._reportError('commitReservation', err)
          return {
            recorded: false,
            duplicate: false,
            rejected: false,
            persisted: false,
            error: err,
            newlyCapped: false,
            vmId,
            accountKey,
            status: targetVm ? this._buildStatus(targetVm, window, { now: ts }) : null,
          }
        }
      }
    }

    const afterStatus = targetVm ? this._buildStatus(targetVm, window, { now: ts }) : null
    return {
      recorded: inserted,
      duplicate: !inserted,
      rejected: false,
      persisted: !pendingWrite,
      ...(pendingWrite ? { pendingWrite } : {}),
      newlyCapped: Boolean(beforeStatus && afterStatus && !beforeStatus.blocked && afterStatus.blocked),
      vmId,
      accountKey,
      status: afterStatus,
    }
  }

  /**
   * Async durable commit (used by `schedulerRuntime.commitLease` and PG 18 callers).
   * Awaits PG durability before marking in-memory dedup; DB errors return `{ recorded: false, persisted: false, error }`
   * instead of silently swallowing and losing the count across restarts.
   */
  async commitReservationAsync(leaseToken, { vm = null, sessionId = null, now = Date.now() } = {}) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    if (!this._config.enabled) {
      return this.commitReservation(leaseToken, { vm, sessionId, now: ts })
    }
    if (this._hydrationPromise) {
      await this._hydrationPromise.catch(() => {})
    }
    if (!this._repo?.isPgAsyncMode) {
      return this.commitReservation(leaseToken, { vm, sessionId, now: ts })
    }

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
        rejected: false,
        persisted: false,
        newlyCapped: false,
        vmId: targetVm?.id || null,
        accountKey: null,
        status: this._buildStatus(targetVm, window, { now: ts }),
      }
    }

    const accountKey = (targetVm ? resolveAccountSessionKey(targetVm) : '') || pendingEntry?.accountKey || ''
    const sid = String(sessionId || pendingEntry?.sessionId || '').trim()
    const vmId = String(targetVm?.id || pendingEntry?.vmId || accountKey).trim() || null
    if (!accountKey || !sid) {
      return {
        recorded: false,
        duplicate: false,
        rejected: false,
        persisted: false,
        newlyCapped: false,
        vmId,
        accountKey: accountKey || null,
        status: targetVm ? this._buildStatus(targetVm, window, { now: ts }) : null,
      }
    }

    const beforeStatus = targetVm ? this._buildStatus(targetVm, window, { now: ts }) : null
    const policy = targetVm ? resolveEffectiveDailySessionPolicy(targetVm, this._config) : { active: false, limit: 0 }

    if (this._isCommittedInHistory(accountKey, sid)) {
      this._clearPendingSession(accountKey, sid)
      const afterStatus = targetVm ? this._buildStatus(targetVm, window, { now: ts }) : null
      return {
        recorded: false,
        duplicate: true,
        rejected: false,
        persisted: true,
        newlyCapped: false,
        vmId,
        accountKey,
        status: afterStatus,
      }
    }

    let dbRes
    try {
      dbRes = await this._repo.commitAtomicAsync({
        platform: this._platform,
        accountKey,
        dayKey: window.dayKey,
        sessionId: sid,
        vmId: vmId || accountKey,
        leaseToken: token,
        dayStartMs: window.dayStartMs,
        limit: policy.limit,
        active: policy.active,
        now: ts,
      })
    } catch (err) {
      this._lastWriteError = err
      this._reportError('commitReservationAsync', err)
      return {
        recorded: false,
        duplicate: false,
        rejected: false,
        persisted: false,
        error: err,
        newlyCapped: false,
        vmId,
        accountKey,
        status: beforeStatus,
      }
    }

    if (dbRes?.rejected) {
      this._clearPendingSession(accountKey, sid)
      const afterStatus = targetVm
        ? this._buildStatus(targetVm, window, {
            now: ts,
            countsOverride: dbRes.used != null ? { used: dbRes.used, pending: dbRes.pending ?? 0 } : null,
          })
        : null
      return {
        recorded: false,
        duplicate: false,
        rejected: true,
        reason: dbRes.reason || 'daily_session_limit',
        persisted: false,
        newlyCapped: false,
        vmId,
        accountKey,
        status: afterStatus,
      }
    }

    const recorded = Boolean(dbRes?.recorded)
    if (recorded) {
      this._recordCommittedInMemory(accountKey, sid, ts, { inWindow: true })
    } else if (dbRes?.duplicate) {
      this._recordCommittedInMemory(accountKey, sid, 0, { inWindow: false })
    }
    this._clearPendingSession(accountKey, sid)

    const afterStatus = targetVm
      ? this._buildStatus(targetVm, window, {
          now: ts,
          countsOverride: dbRes?.used != null ? { used: dbRes.used, pending: dbRes.pending ?? 0 } : null,
        })
      : null
    return {
      recorded,
      duplicate: !recorded,
      rejected: false,
      persisted: true,
      newlyCapped: Boolean(beforeStatus && afterStatus && !beforeStatus.blocked && afterStatus.blocked),
      vmId,
      accountKey,
      status: afterStatus,
    }
  }

  /** Release a pre-commit pending reservation without counting it as a created session. */
  _releaseReservationLocal(leaseToken, now = Date.now(), { skipPgFireAndForget = false } = {}) {
    const ts = Number.isFinite(Number(now)) ? Math.floor(Number(now)) : Date.now()
    const window = this._ensureWindow(ts)
    const token = String(leaseToken || '').trim()
    if (!token) {
      return { released: false, uncapped: false, vmId: null, accountKey: null, status: null }
    }
    const shouldSyncRepoRelease = !(skipPgFireAndForget && this._repo?.isPgAsyncMode)
    const entry = this._pending.get(token)
    if (!entry) {
      if (this._config.enabled && shouldSyncRepoRelease) {
        try {
          this._repo?.releaseReservation?.(token)
        } catch {}
      }
      return { released: false, uncapped: false, vmId: null, accountKey: null, status: null }
    }
    const beforeBlocked = entry.vm ? this._buildStatus(entry.vm, window, { now: ts }).blocked : false
    this._pending.delete(token)
    this._unindexPendingEntry(entry)
    if (shouldSyncRepoRelease) {
      try {
        this._repo?.releaseReservation?.(token)
      } catch (err) {
        this._reportError('releaseReservation', err)
      }
    }
    const afterStatus = entry.vm ? this._buildStatus(entry.vm, window, { now: ts }) : null
    return {
      released: true,
      uncapped: Boolean(beforeBlocked && afterStatus && !afterStatus.blocked),
      vmId: entry.vmId,
      accountKey: entry.accountKey,
      status: afterStatus,
    }
  }

  releaseReservation(leaseToken, now = Date.now()) {
    return this._releaseReservationLocal(leaseToken, now, { skipPgFireAndForget: false })
  }

  async releaseReservationAsync(leaseToken, now = Date.now()) {
    const res = this._releaseReservationLocal(leaseToken, now, { skipPgFireAndForget: true })
    const token = String(leaseToken || '').trim()
    if (token && this._repo?.isPgAsyncMode && typeof this._repo?.releaseReservationAsync === 'function') {
      try {
        await this._repo.releaseReservationAsync(token)
      } catch (err) {
        this._reportError('releaseReservationAsync', err)
      }
    }
    return res
  }
}

export function createDailySessionGate(options = {}) {
  return new DailySessionGate(options)
}
