/**
 * Credential Full-Lifecycle Statistics Tracker (`credential_lifecycles` +
 * `credential_lifecycle_events`).
 *
 * Tracks every credential across Anthropic (Claude), OpenAI (Codex), and Gemini
 * starting from its first "normal loading" timestamp (`loaded_at`) until swap,
 * revocation, ban, unload, disable, migration, or slot deletion, and records an
 * append-only audit event stream shared with dead-slot auto-close.
 *
 * Hot-path performance & PG18 design:
 * - Zero main-thread DB I/O per request: `recordRequest()` and `recordAttemptError()`
 *   update the in-memory `activeBySlot` snapshot and accumulate into `pendingDeltas`.
 * - Periodic flushes (`flushIntervalMs = 2500`) persist structural rows, additive
 *   deltas, and audit events asynchronously:
 *     - PostgreSQL 18: fixed-parameter `UNNEST` batches on `pgPool` (`0 Atomics.wait`).
 *     - SQLite: write-behind queue (`enqueueWrite`) on periodic ticks, direct
 *       transaction on explicit `flush()` / `stop()`.
 * - All raw tokens/API keys passed to `deriveCredentialKey()` are one-way hashed
 *   (SHA-256 16-hex) and NEVER stored in memory or DB. Detail strings are redacted
 *   and clamped to <= 300 chars.
 */
import crypto from 'node:crypto'
import { getDb, getPgPool, isDbOpen, withTransaction } from '../db/database.mjs'
import {
  CredentialLifecyclesRepo,
  aggregateCredentialKeyPgAsync,
  applyCredentialLifecycleDeltasPgAsync,
  backfillMissingOwnerUserIdsPgAsync,
  createEmptyLifecycleSummary,
  insertCredentialLifecycleEventsBatchPgAsync,
  listActiveCredentialLifecyclesBySlotsPgAsync,
  listActiveCredentialLifecyclesPgAsync,
  listCredentialLifecyclesPgAsync,
  listSlotCredentialLifecyclesPgAsync,
  normalizeCredentialLifecycleEvent,
  normalizeEventTypeFilter,
  normalizeProviderFilter,
  normalizeStatusFilter,
  queryCredentialLifecycleEventsPgAsync,
  sanitizeLifecycleDetail,
  summarizeCredentialLifecyclesPgAsync,
  upsertCredentialLifecyclesBatchPgAsync,
} from '../db/repos/credential-lifecycles-repo.mjs'
import { enqueueWrite, writeBehindArmed } from '../db/write-behind.mjs'
import { canonicalSlotId, normalizeSlotProvider, rawIdFromSlotId } from '../vm/slot-code.mjs'

const TERMINAL_STATUSES = new Set(['swapped', 'revoked', 'banned', 'unloaded', 'disabled', 'deleted', 'migrated'])

function cleanStr(val) {
  if (val == null) return null
  const s = String(val).trim()
  return s || null
}

function normEmail(val) {
  const s = cleanStr(val)
  return s ? s.toLowerCase() : null
}

function hashSecret16(secret) {
  const s = cleanStr(secret)
  if (!s) return null
  return crypto.createHash('sha256').update(s).digest('hex').slice(0, 16)
}

function toIso(ts, fallbackMs = Date.now()) {
  if (typeof ts === 'string' && ts.trim()) {
    const parsed = Date.parse(ts)
    if (Number.isFinite(parsed)) return new Date(parsed).toISOString()
  }
  if (typeof ts === 'number' && Number.isFinite(ts) && ts > 0) {
    return new Date(Math.floor(ts)).toISOString()
  }
  return new Date(fallbackMs).toISOString()
}

function parseMs(iso) {
  if (!iso) return null
  const n = Date.parse(String(iso))
  return Number.isFinite(n) ? n : null
}

function nonNegInt(val) {
  const n = Number(val)
  if (!Number.isFinite(n) || n <= 0) return 0
  return Math.floor(n)
}

function nonNegNum(val) {
  const n = Number(val)
  if (!Number.isFinite(n) || n <= 0) return 0
  return n
}

function cloneRow(row) {
  return row ? { ...row } : null
}

function clampLimit(val, fallback = 50, max = 500) {
  const n = Number(val)
  if (!Number.isFinite(n) || n < 1) return fallback
  return Math.min(max, Math.floor(n))
}

function clampOffset(val) {
  const n = Number(val)
  if (!Number.isFinite(n) || n < 0) return 0
  return Math.floor(n)
}

function eventTypeForTerminalStatus(status, reason) {
  const st = String(status || '').toLowerCase()
  const rs = String(reason || '').toLowerCase()
  if (st === 'revoked') return 'revoked'
  if (st === 'banned') return 'banned'
  if (st === 'deleted') return 'deleted'
  if (st === 'disabled') return 'disabled'
  if (st === 'migrated') return 'migrated'
  if (st === 'swapped') return 'swapped'
  if (st === 'unloaded' && rs === 'vm_reset') return 'slot_reset'
  return 'cleared'
}

/**
 * Derive a stable, secret-free canonical `credential_key` across all 3 providers.
 * Compatible with existing `openai:<chatgpt_account_id>` (`openaiUsageAccountId`).
 *
 * @param {{
 *   provider: string,
 *   accountUuid?: string|null,
 *   chatgptAccountId?: string|null,
 *   googleSub?: string|null,
 *   email?: string|null,
 *   secretMaterial?: string|null,
 *   authMethod?: string|null,
 * }} opts
 * @returns {string|null}
 */
export function deriveCredentialKey({
  provider,
  accountUuid = null,
  chatgptAccountId = null,
  googleSub = null,
  email = null,
  secretMaterial = null,
  authMethod = null,
} = {}) {
  const p = normalizeSlotProvider(provider)
  const method = String(authMethod || '')
    .trim()
    .toLowerCase()
  const cleanEmail = normEmail(email)

  if (p === 'anthropic') {
    const uuid = cleanStr(accountUuid)
    if (uuid) return `claude:${uuid}`
    const isApiKey = method === 'apikey' || method === 'api_key'
    const digest = hashSecret16(secretMaterial)
    if (isApiKey && digest) return `claude:key:${digest}`
    if (cleanEmail) return `claude:email:${cleanEmail}`
    if (digest) return `claude:tok:${digest}`
    return null
  }

  if (p === 'openai') {
    const acctId = cleanStr(chatgptAccountId)
    if (acctId) return `openai:${acctId}`
    if (cleanEmail) return `openai:email:${cleanEmail}`
    const digest = hashSecret16(secretMaterial)
    if (digest) return `openai:tok:${digest}`
    return null
  }

  if (p === 'gemini') {
    const isApiKey = method === 'apikey' || method === 'api_key'
    const digest = hashSecret16(secretMaterial)
    if (isApiKey) {
      if (digest) return `gemini:key:${digest}`
      if (cleanEmail) return `gemini:email:${cleanEmail}`
      return null
    }
    const sub = cleanStr(googleSub)
    if (sub) return `gemini:sub:${sub}`
    if (cleanEmail) return `gemini:email:${cleanEmail}`
    if (digest) return `gemini:tok:${digest}`
    return null
  }

  return null
}

const BENIGN_CREDENTIAL_HEALTH_STATES = new Set([
  'valid',
  'unknown',
  'healthy',
  'active',
  'authorized',
  'online',
  'ready',
  'running',
  'ok',
])

function isBenignCredentialHealthState(value) {
  const s = cleanStr(value)
  return Boolean(s && BENIGN_CREDENTIAL_HEALTH_STATES.has(s.toLowerCase()))
}

/**
 * Derive active live availability/health reason & detail for an active lifecycle entry
 * without leaking healthy verdicts (`valid`/`unknown`) or stale slot errors onto
 * healthy or already-ended records.
 */
export function deriveLiveLifecycleHealth({ item, env = null, pref = null, vm = null, liveNode = null } = {}) {
  if (!item || typeof item !== 'object' || item.status !== 'active') return {}

  const isGemini = item.provider === 'gemini' || String(item.slot_id || '').startsWith('gemini:')
  const verdictFinding = Array.isArray(liveNode?.health_verdict?.findings) ? liveNode.health_verdict.findings[0] : null
  const rawVerdictCredKind = cleanStr(liveNode?.health_verdict?.credential?.kind)
  const verdictCredKind =
    rawVerdictCredKind && !isBenignCredentialHealthState(rawVerdictCredKind) ? rawVerdictCredKind : null
  const rawFindingCode = cleanStr(verdictFinding?.reason_code || verdictFinding?.code)
  const verdictFindingCode = rawFindingCode && !isBenignCredentialHealthState(rawFindingCode) ? rawFindingCode : null
  const verdictSummary = cleanStr(liveNode?.health_verdict?.summary)
  const verdictFindingDetail = cleanStr(verdictFinding?.message || verdictFinding?.detail)

  let currentAvailability = null
  let rawReason = null
  let rawDetail = null

  if (isGemini) {
    if (
      pref?.schedulable === false ||
      pref?.unschedulable ||
      (env && env.auth_state && env.auth_state !== 'authorized') ||
      liveNode?.availability_state === 'unavailable'
    ) {
      currentAvailability = 'unavailable'
    } else if (liveNode?.restricted) {
      currentAvailability = 'restricted'
    } else if (env || liveNode) {
      currentAvailability = 'available'
    }

    rawReason =
      cleanStr(pref?.unschedulable_reason) ||
      cleanStr(env?.unschedulable_reason) ||
      (pref?.schedulable === false ? 'manual_off' : null) ||
      (env?.auth_state && env.auth_state !== 'authorized' ? cleanStr(env.auth_state) : null) ||
      cleanStr(env?.account?.eligibility) ||
      cleanStr(liveNode?.unavailable_reasons?.[0]) ||
      verdictCredKind ||
      (currentAvailability && currentAvailability !== 'available' ? verdictFindingCode : null) ||
      (currentAvailability !== 'available' && !isBenignCredentialHealthState(item.last_reason)
        ? cleanStr(item.last_reason)
        : null)

    const reason = rawReason && !isBenignCredentialHealthState(rawReason) ? rawReason : null
    if (currentAvailability !== 'available' || reason) {
      rawDetail =
        cleanStr(pref?.unschedulable_detail) ||
        cleanStr(env?.unschedulable_detail) ||
        (reason ? cleanStr(env?.account?.error_message) : null) ||
        (env?.last_inference?.state === 'failed' && currentAvailability !== 'available'
          ? cleanStr(env?.last_inference?.error_detail)
          : null) ||
        (reason || currentAvailability !== 'available' ? verdictFindingDetail || verdictSummary : null) ||
        (currentAvailability !== 'available' ? cleanStr(item.last_detail) : null)
    }

    return {
      ...(reason ? { current_health_reason: reason } : {}),
      ...(rawDetail ? { current_health_detail: rawDetail } : {}),
      ...(currentAvailability ? { current_availability: currentAvailability } : {}),
    }
  }

  if (vm || liveNode) {
    if (vm?.schedulable === false || vm?.unschedulable || liveNode?.availability_state === 'unavailable') {
      currentAvailability = 'unavailable'
    } else if (liveNode?.restricted) {
      currentAvailability = 'restricted'
    } else {
      currentAvailability = 'available'
    }
  }

  rawReason =
    cleanStr(vm?.unschedulable?.reason) ||
    cleanStr(vm?.schedule_off_reason) ||
    (vm?.schedulable === false ? 'manual_off' : null) ||
    cleanStr(liveNode?.unavailable_reasons?.[0]) ||
    verdictCredKind ||
    (currentAvailability && currentAvailability !== 'available' ? verdictFindingCode : null) ||
    (currentAvailability !== 'available' && !isBenignCredentialHealthState(item.last_reason)
      ? cleanStr(item.last_reason)
      : null)

  const reason = rawReason && !isBenignCredentialHealthState(rawReason) ? rawReason : null
  if (currentAvailability !== 'available' || reason) {
    rawDetail =
      cleanStr(vm?.unschedulable?.detail) ||
      (currentAvailability !== 'available' ? cleanStr(vm?.refresh_error) : null) ||
      (reason || currentAvailability !== 'available' ? verdictFindingDetail || verdictSummary : null) ||
      (currentAvailability !== 'available' ? cleanStr(item.last_detail) : null)
  }

  return {
    ...(reason ? { current_health_reason: reason } : {}),
    ...(rawDetail ? { current_health_detail: rawDetail } : {}),
    ...(currentAvailability ? { current_availability: currentAvailability } : {}),
  }
}

/**
 * Format a `credential_lifecycles` row into the exact public contract summary.
 * Computes live `active_ms` (including open `active_since`), `total_ms`,
 * `total_tokens`, `avg_duration_ms`, and `avg_ttft_ms`.
 *
 * @param {object|null} row
 * @param {number} [nowMs]
 * @returns {object|null}
 */
export function formatLifecycleSummary(row, nowMs = Date.now()) {
  if (!row || !row.lifecycle_id) return null
  const loadedMs = parseMs(row.loaded_at)
  const endedMs = parseMs(row.ended_at)
  const endRef = endedMs ?? nowMs
  const totalMs = loadedMs != null ? Math.max(0, endRef - loadedMs) : 0

  let activeMs = nonNegInt(row.active_ms)
  if (row.status === 'active' && row.active_since) {
    const sinceMs = parseMs(row.active_since)
    if (sinceMs != null && nowMs > sinceMs) {
      activeMs += Math.floor(nowMs - sinceMs)
    }
  }

  const inputTokens = nonNegInt(row.input_tokens)
  const outputTokens = nonNegInt(row.output_tokens)
  const cacheReadTokens = nonNegInt(row.cache_read_tokens)
  const cacheCreationTokens = nonNegInt(row.cache_creation_tokens)
  const requests = nonNegInt(row.requests)
  const durationMsSum = nonNegInt(row.duration_ms_sum)
  const ttftMsSum = nonNegInt(row.ttft_ms_sum)
  const ttftCount = nonNegInt(row.ttft_count)

  return {
    lifecycle_id: String(row.lifecycle_id),
    credential_key: String(row.credential_key),
    provider: String(row.provider),
    auth_method: cleanStr(row.auth_method) || 'oauth',
    slot_id: String(row.slot_id),
    slot_code: cleanStr(row.slot_code),
    email: cleanStr(row.email),
    owner_user_id: cleanStr(row.owner_user_id),
    load_source: cleanStr(row.load_source),
    actor: cleanStr(row.actor),
    status: cleanStr(row.status) || 'active',
    last_state: cleanStr(row.last_state),
    last_reason: cleanStr(row.last_reason),
    last_detail: cleanStr(row.last_detail),
    loaded_at: String(row.loaded_at),
    first_used_at: cleanStr(row.first_used_at),
    last_used_at: cleanStr(row.last_used_at),
    ended_at: cleanStr(row.ended_at),
    end_reason: cleanStr(row.end_reason),
    end_detail: cleanStr(row.end_detail),
    active_ms: activeMs,
    total_ms: totalMs,
    refresh_count: nonNegInt(row.refresh_count),
    refresh_fail_count: nonNegInt(row.refresh_fail_count),
    last_refreshed_at: cleanStr(row.last_refreshed_at),
    requests,
    success_requests: nonNegInt(row.success_requests),
    error_requests: nonNegInt(row.error_requests),
    status_429_count: nonNegInt(row.status_429_count),
    status_401_count: nonNegInt(row.status_401_count),
    status_403_count: nonNegInt(row.status_403_count),
    status_5xx_count: nonNegInt(row.status_5xx_count),
    status_529_count: nonNegInt(row.status_529_count),
    attempt_errors: nonNegInt(row.attempt_errors),
    input_tokens: inputTokens,
    output_tokens: outputTokens,
    cache_read_tokens: cacheReadTokens,
    cache_creation_tokens: cacheCreationTokens,
    total_tokens: inputTokens + outputTokens + cacheReadTokens + cacheCreationTokens,
    total_cost: nonNegNum(row.total_cost),
    actual_cost: nonNegNum(row.actual_cost),
    avg_duration_ms: requests > 0 ? Math.round(durationMsSum / requests) : 0,
    avg_ttft_ms: ttftCount > 0 ? Math.round(ttftMsSum / ttftCount) : 0,
  }
}

function emptyDelta(lifecycleId, nowIso) {
  return {
    lifecycle_id: lifecycleId,
    active_ms_delta: 0,
    refresh_count: 0,
    refresh_fail_count: 0,
    last_refreshed_at: null,
    first_used_at: null,
    last_used_at: null,
    requests: 0,
    success_requests: 0,
    error_requests: 0,
    status_429_count: 0,
    status_401_count: 0,
    status_403_count: 0,
    status_5xx_count: 0,
    status_529_count: 0,
    attempt_errors: 0,
    input_tokens: 0,
    output_tokens: 0,
    cache_read_tokens: 0,
    cache_creation_tokens: 0,
    total_cost: 0,
    actual_cost: 0,
    duration_ms_sum: 0,
    ttft_ms_sum: 0,
    ttft_count: 0,
    updated_at: nowIso,
  }
}

function addIntoDelta(target, patch) {
  target.active_ms_delta += nonNegInt(patch.active_ms_delta)
  target.refresh_count += nonNegInt(patch.refresh_count)
  target.refresh_fail_count += nonNegInt(patch.refresh_fail_count)
  if (patch.last_refreshed_at && (!target.last_refreshed_at || patch.last_refreshed_at > target.last_refreshed_at)) {
    target.last_refreshed_at = patch.last_refreshed_at
  }
  if (patch.first_used_at && (!target.first_used_at || patch.first_used_at < target.first_used_at)) {
    target.first_used_at = patch.first_used_at
  }
  if (patch.last_used_at && (!target.last_used_at || patch.last_used_at > target.last_used_at)) {
    target.last_used_at = patch.last_used_at
  }
  target.requests += nonNegInt(patch.requests)
  target.success_requests += nonNegInt(patch.success_requests)
  target.error_requests += nonNegInt(patch.error_requests)
  target.status_429_count += nonNegInt(patch.status_429_count)
  target.status_401_count += nonNegInt(patch.status_401_count)
  target.status_403_count += nonNegInt(patch.status_403_count)
  target.status_5xx_count += nonNegInt(patch.status_5xx_count)
  target.status_529_count += nonNegInt(patch.status_529_count)
  target.attempt_errors += nonNegInt(patch.attempt_errors)
  target.input_tokens += nonNegInt(patch.input_tokens)
  target.output_tokens += nonNegInt(patch.output_tokens)
  target.cache_read_tokens += nonNegInt(patch.cache_read_tokens)
  target.cache_creation_tokens += nonNegInt(patch.cache_creation_tokens)
  target.total_cost += nonNegNum(patch.total_cost)
  target.actual_cost += nonNegNum(patch.actual_cost)
  target.duration_ms_sum += nonNegInt(patch.duration_ms_sum)
  target.ttft_ms_sum += nonNegInt(patch.ttft_ms_sum)
  target.ttft_count += nonNegInt(patch.ttft_count)
  if (patch.updated_at && patch.updated_at > target.updated_at) {
    target.updated_at = patch.updated_at
  }
}

function classifyStatusBuckets(code) {
  const n = Number(code) || 0
  return {
    s429: n === 429 ? 1 : 0,
    s401: n === 401 ? 1 : 0,
    s403: n === 403 ? 1 : 0,
    s529: n === 529 ? 1 : 0,
    s5xx: n >= 500 && n < 600 ? 1 : 0,
  }
}

function isVmBackfillEligible(vm) {
  if (!vm || !vm.id) return false
  const p = normalizeSlotProvider(vm)
  if (p === 'openai') {
    const hasToken = Boolean(vm.has_token || vm.codex?.has_access || vm.codex?.chatgpt_account_id || vm.org_uuid)
    if (!hasToken) return false
    if (vm.refresh_error || vm.codex?.refresh_error) return false
    const unsched = String(vm.unschedulable?.reason || '').toLowerCase()
    if (unsched === 'oauth_revoked' || unsched === 'organization_disabled' || unsched === 'no_credential') return false
    return true
  }
  const hasToken = Boolean(vm.has_token || vm.claude?.has_access || vm.claude?.account_uuid || vm.account_uuid)
  if (!hasToken) return false
  if (vm.refresh_error || vm.claude?.refresh_error) return false
  const unsched = String(vm.unschedulable?.reason || '').toLowerCase()
  if (
    unsched === 'oauth_revoked' ||
    unsched === 'oauth_invalid_grant' ||
    unsched === 'organization_disabled' ||
    unsched === 'account_disabled' ||
    unsched === 'oauth_no_refresh' ||
    unsched === 'no_credential'
  ) {
    return false
  }
  return true
}

function isGeminiBackfillEligible(env) {
  if (!env || !env.id) return false
  if (String(env.auth_state || '').toLowerCase() !== 'authorized') return false
  const accState = String(env.account?.state || '').toLowerCase()
  if (accState && accState !== 'ok' && accState !== 'partial') return false
  const unsched = String(env.unschedulable?.reason || '').toLowerCase()
  if (
    unsched === 'reauth_required' ||
    unsched === 'account_suspended' ||
    unsched === 'account_tos_disabled' ||
    unsched === 'permanent_ban'
  ) {
    return false
  }
  return true
}

function inferProviderFromCredentialPrefix(key) {
  const s = String(key || '')
    .trim()
    .toLowerCase()
  if (!s) return ''
  if (s.startsWith('openai:')) return 'openai'
  if (s.startsWith('gemini:')) return 'gemini'
  if (s.startsWith('claude:')) return 'anthropic'
  return ''
}

function inferProviderFromVia(via) {
  const s = String(via || '')
    .trim()
    .toLowerCase()
  if (!s) return ''
  if (s.startsWith('codex')) return 'openai'
  if (s === 'craggemini' || s.startsWith('gemini')) return 'gemini'
  return ''
}

function inferProviderFromEntry(slotId, entry = null, slotRegistry = null) {
  const explicit = normalizeSlotProvider(entry?.provider)
  if (explicit) return explicit
  const fromRegistry = normalizeSlotProvider(slotRegistry?.resolveSlotIdentity?.(slotId)?.provider)
  if (fromRegistry) return fromRegistry
  const fromKey =
    inferProviderFromCredentialPrefix(entry?.credential_key) ||
    inferProviderFromCredentialPrefix(entry?.usage_account_id)
  if (fromKey) return fromKey
  const fromVia = inferProviderFromVia(entry?.via)
  if (fromVia) return fromVia
  if (String(slotId || '').startsWith('gemini:') || String(slotId || '').startsWith('gemini-')) return 'gemini'
  return 'anthropic'
}

function matchesLifecycleFilters(row, filters = {}, { ignoreStatus = false } = {}) {
  if (!row) return false
  const p = normalizeProviderFilter(filters.provider)
  if (p && normalizeProviderFilter(row.provider) !== p) return false
  const sId = cleanStr(filters.slotId ?? filters.slot_id)
  if (sId && String(row.slot_id || '') !== sId) return false
  const cKey = cleanStr(filters.credentialKey ?? filters.credential_key)
  if (cKey && String(row.credential_key || '') !== cKey) return false
  if (!ignoreStatus) {
    const statuses = normalizeStatusFilter(filters.status)
    if (statuses.length && !statuses.includes(String(row.status || '').toLowerCase())) return false
  }
  const ownerId = cleanStr(filters.ownerUserId ?? filters.owner_user_id)
  if (ownerId && String(row.owner_user_id || '') !== ownerId) return false
  const endReason = cleanStr(filters.endReason ?? filters.end_reason)
  if (endReason && String(row.end_reason || '').toLowerCase() !== endReason.toLowerCase()) return false
  const q = cleanStr(filters.q)?.toLowerCase()
  if (q) {
    const haystack = [row.email, row.slot_code, row.slot_id, row.credential_key, row.end_reason]
      .filter(Boolean)
      .map((v) => String(v).toLowerCase())
    if (!haystack.some((v) => v.includes(q))) return false
  }
  const rawTimeField = cleanStr(filters.timeField ?? filters.time_field)?.toLowerCase()
  const since = cleanStr(filters.since)
  const until = cleanStr(filters.until)
  if (rawTimeField === 'active') {
    const loadedAt = cleanStr(row.loaded_at)
    const endedAt = cleanStr(row.ended_at)
    if (since && endedAt && endedAt < since) return false
    if (until && (!loadedAt || loadedAt > until)) return false
  } else {
    const timeVal = rawTimeField === 'ended_at' ? cleanStr(row.ended_at) : cleanStr(row.loaded_at)
    if (since && (!timeVal || timeVal < since)) return false
    if (until && (!timeVal || timeVal > until)) return false
  }
  return true
}

function matchesEventFilters(ev, filters = {}, { ignoreEventType = false } = {}) {
  if (!ev) return false
  const p = normalizeProviderFilter(filters.provider)
  if (p && normalizeProviderFilter(ev.provider) !== p) return false
  const sId = cleanStr(filters.slotId ?? filters.slot_id)
  if (sId && String(ev.slot_id || '') !== sId) return false
  const lcId = cleanStr(filters.lifecycleId ?? filters.lifecycle_id)
  if (lcId && String(ev.lifecycle_id || '') !== lcId) return false
  const cKey = cleanStr(filters.credentialKey ?? filters.credential_key)
  if (cKey && String(ev.credential_key || '') !== cKey) return false
  const ownerId = cleanStr(filters.ownerUserId ?? filters.owner_user_id)
  if (ownerId && String(ev.owner_user_id || '') !== ownerId) return false
  if (!ignoreEventType) {
    const types = normalizeEventTypeFilter(filters.eventType ?? filters.event_type)
    if (types.length && !types.includes(String(ev.event_type || '').toLowerCase())) return false
  }
  const q = cleanStr(filters.q)?.toLowerCase()
  if (q) {
    const haystack = [ev.email, ev.slot_code, ev.slot_id, ev.credential_key, ev.reason, ev.detail, ev.actor]
      .filter(Boolean)
      .map((v) => String(v).toLowerCase())
    if (!haystack.some((v) => v.includes(q))) return false
  }
  const since = cleanStr(filters.since)
  if (since && (!ev.created_at || ev.created_at < since)) return false
  const until = cleanStr(filters.until)
  if (until && (!ev.created_at || ev.created_at > until)) return false
  return true
}

function compareLifecycleRows(a, b, sort) {
  const s = String(sort || '')
    .trim()
    .toLowerCase()
  if (s === 'ended_at_desc') {
    const aNull = !a.ended_at
    const bNull = !b.ended_at
    if (aNull !== bNull) return aNull ? 1 : -1
    if (a.ended_at !== b.ended_at) return a.ended_at < b.ended_at ? 1 : -1
  } else if (s === 'total_cost_desc') {
    const diff = nonNegNum(b.total_cost) - nonNegNum(a.total_cost)
    if (diff !== 0) return diff
  } else if (s === 'requests_desc') {
    const diff = nonNegInt(b.requests) - nonNegInt(a.requests)
    if (diff !== 0) return diff
  }
  if (a.loaded_at !== b.loaded_at) return a.loaded_at < b.loaded_at ? 1 : -1
  const ac = a.created_at || a.loaded_at || ''
  const bc = b.created_at || b.loaded_at || ''
  if (ac !== bc) return ac < bc ? 1 : -1
  return String(b.lifecycle_id || '').localeCompare(String(a.lifecycle_id || ''))
}

function adjustSummaryStatusBucket(summary, provider, status, delta) {
  if (!delta) return
  const st = cleanStr(status)?.toLowerCase() || 'active'
  const prov = normalizeProviderFilter(provider) || 'anthropic'
  summary.total_imported = Math.max(0, summary.total_imported + delta)
  summary.by_status[st] = Math.max(0, (summary.by_status[st] || 0) + delta)
  if (st === 'revoked' || st === 'banned') {
    summary.dead_total = Math.max(0, summary.dead_total + delta)
  }
  if (!summary.by_provider[prov]) {
    summary.by_provider[prov] = {
      total: 0,
      active: 0,
      dead: 0,
      unloaded: 0,
      swapped: 0,
      disabled: 0,
      deleted: 0,
      migrated: 0,
    }
  }
  const pb = summary.by_provider[prov]
  pb.total = Math.max(0, pb.total + delta)
  if (st === 'revoked' || st === 'banned') {
    pb.dead = Math.max(0, pb.dead + delta)
  } else if (Object.hasOwn(pb, st)) {
    pb[st] = Math.max(0, pb[st] + delta)
  }
}

/**
 * Create the non-blocking Credential Lifecycle Tracker.
 *
 * @param {{
 *   db?: object,
 *   pgPool?: import('pg').Pool|null,
 *   slotRegistry?: object|null,
 *   flushIntervalMs?: number,
 *   useWriteBehind?: boolean,
 *   onEnded?: ((event: object) => void)|null,
 * }} [opts]
 */
export function createCredentialLifecycleTracker({
  db = getDb(),
  pgPool = undefined,
  slotRegistry = null,
  flushIntervalMs = 2500,
  useWriteBehind = true,
  onEnded = null,
} = {}) {
  const resolvedPgPool =
    pgPool !== undefined ? pgPool : db?.engine === 'postgres' && isDbOpen() && db === getDb() ? getPgPool() : null

  const repo = new CredentialLifecyclesRepo(db)

  /** @type {Map<string, object>} canonical slot_id -> live active lifecycle row */
  const activeBySlot = new Map()
  /** @type {Map<string, object>} lifecycle_id -> pending structural row snapshot */
  const pendingStructural = new Map()
  /** @type {Map<string, object>} lifecycle_id -> pending additive counter delta */
  const pendingDeltas = new Map()
  /** @type {Set<string>} lifecycle_ids newly created in memory, not yet flushed to DB */
  const unpersistedIds = new Set()
  /** @type {Map<string, object>} lifecycle_id -> pre-mutation persisted metadata snapshot */
  const persistedSnapshots = new Map()
  /** @type {object[]} pending lifecycle audit events not yet flushed to DB */
  const pendingEvents = []
  /** @type {Set<string>} idempotency keys currently queued in pendingEvents */
  const pendingEventIdemKeys = new Set()

  let flushInFlight = null
  /** @type {Set<string>|null} terminal lifecycle_ids currently being flushed to DB */
  let flushingEndedIds = null
  /** Monotonic generation bumped on local termination/swap/migration-out and ended-flush completion. */
  let lifecycleEndGen = 0
  /** @type {Map<string, number>} canonical slot_id -> latest end/eviction generation */
  const slotEndGen = new Map()
  let timer = null

  function bumpSlotEndGen(slotId) {
    const key = cleanStr(slotId)
    if (!key) return
    lifecycleEndGen += 1
    slotEndGen.set(key, lifecycleEndGen)
  }
  let stopped = false
  let ownerBackfilled = false
  /** Legacy single-slot listener preserved for `setEndedListener` compatibility. */
  let legacyEndedListener = typeof onEnded === 'function' ? onEnded : null
  /** Multicast ended listeners registered via `addEndedListener(fn)`. */
  const endedListeners = new Set()

  // Synchronous startup hydration for SQLite / PgSyncDb (when not using async PG pool).
  if (!resolvedPgPool) {
    try {
      repo.backfillMissingOwnerUserIds()
      ownerBackfilled = true
    } catch {}
    try {
      for (const row of repo.listActive()) {
        if (!activeBySlot.has(row.slot_id)) {
          activeBySlot.set(row.slot_id, row)
        }
      }
    } catch {}
  }

  async function hydrateAsync() {
    if (!ownerBackfilled) {
      try {
        if (resolvedPgPool) {
          await backfillMissingOwnerUserIdsPgAsync(resolvedPgPool)
        } else {
          repo.backfillMissingOwnerUserIds()
        }
        ownerBackfilled = true
      } catch {}
    }
    const rows = resolvedPgPool ? await listActiveCredentialLifecyclesPgAsync(resolvedPgPool) : repo.listActive()
    for (const row of rows) {
      if (!activeBySlot.has(row.slot_id)) {
        activeBySlot.set(row.slot_id, row)
      }
    }
    return activeBySlot.size
  }

  function resolveCanonicalSlotId(slotId, provider = null) {
    const raw = cleanStr(slotId)
    if (!raw) return ''
    if (activeBySlot.has(raw)) return raw
    const p = normalizeSlotProvider(provider)
    if (p) return canonicalSlotId(raw, p)
    if (raw.startsWith('gemini-')) {
      return canonicalSlotId(raw, 'gemini')
    }
    return raw
  }

  function lookupSlotIdentity(slotId) {
    if (!slotRegistry || !slotId) return null
    return slotRegistry.resolveSlotIdentity?.(slotId) || slotRegistry.getBySlotId?.(slotId) || null
  }

  function lookupSlotCode(slotId, explicitCode = null) {
    const explicit = cleanStr(explicitCode)
    if (explicit) return explicit
    const ident = lookupSlotIdentity(slotId)
    return cleanStr(ident?.slot_code)
  }

  function rememberPersistedBeforeMutate(row) {
    if (!row?.lifecycle_id) return
    if (unpersistedIds.has(row.lifecycle_id)) return
    if (!persistedSnapshots.has(row.lifecycle_id)) {
      persistedSnapshots.set(row.lifecycle_id, cloneRow(row))
    }
  }

  function markStructuralDirty(row) {
    if (!row?.lifecycle_id) return
    pendingStructural.set(row.lifecycle_id, cloneRow(row))
  }

  function queueDelta(lifecycleId, patch, nowIso) {
    if (!lifecycleId) return
    let d = pendingDeltas.get(lifecycleId)
    if (!d) {
      d = emptyDelta(lifecycleId, nowIso)
      pendingDeltas.set(lifecycleId, d)
    }
    addIntoDelta(d, { ...patch, updated_at: nowIso })
  }

  function settleActiveWindow(row, atIso) {
    if (!row || !row.active_since) return 0
    const sinceMs = parseMs(row.active_since)
    const atMs = parseMs(atIso) ?? Date.now()
    const elapsed = sinceMs != null && atMs > sinceMs ? Math.floor(atMs - sinceMs) : 0
    row.active_since = null
    if (elapsed > 0) {
      row.active_ms = nonNegInt(row.active_ms) + elapsed
      queueDelta(row.lifecycle_id, { active_ms_delta: elapsed }, atIso)
    }
    return elapsed
  }

  function recordEvent(input = {}) {
    if (!input || typeof input !== 'object') return null
    const rawSlot = cleanStr(input.slotId ?? input.slot_id ?? input.rawId ?? input.raw_id)
    const activeByRaw = rawSlot ? activeBySlot.get(rawSlot) : null
    const provider =
      normalizeSlotProvider(input.provider) ||
      normalizeSlotProvider(activeByRaw?.provider) ||
      normalizeSlotProvider(lookupSlotIdentity(rawSlot)?.provider) ||
      (rawSlot && (rawSlot.startsWith('gemini:') || rawSlot.startsWith('gemini-')) ? 'gemini' : '')
    const canonical = rawSlot ? resolveCanonicalSlotId(rawSlot, provider || null) : ''
    const active = canonical ? activeBySlot.get(canonical) || activeByRaw : activeByRaw
    const finalProvider = provider || normalizeSlotProvider(active?.provider)
    const finalSlotId = canonical || cleanStr(active?.slot_id)
    if (!finalProvider || !finalSlotId) return null

    const createdIso = toIso(input.createdAt ?? input.created_at ?? input.at)
    const ident = lookupSlotIdentity(finalSlotId)
    const norm = normalizeCredentialLifecycleEvent(
      {
        event_id: input.eventId ?? input.event_id,
        idempotency_key: input.idempotencyKey ?? input.idempotency_key,
        lifecycle_id: cleanStr(input.lifecycleId ?? input.lifecycle_id) || active?.lifecycle_id || null,
        credential_key: cleanStr(input.credentialKey ?? input.credential_key) || active?.credential_key || null,
        provider: finalProvider,
        slot_id: finalSlotId,
        slot_code: cleanStr(input.slotCode ?? input.slot_code) || active?.slot_code || cleanStr(ident?.slot_code),
        email: cleanStr(input.email) || active?.email || cleanStr(ident?.email),
        owner_user_id: cleanStr(input.ownerUserId ?? input.owner_user_id) || active?.owner_user_id || null,
        event_type: input.eventType ?? input.event_type,
        reason: input.reason,
        detail: input.detail,
        actor: cleanStr(input.actor) || active?.actor || 'system',
        meta: input.meta,
        meta_json: input.metaJson ?? input.meta_json,
        created_at: createdIso,
      },
      createdIso,
    )
    if (!norm) return null
    if (norm.idempotency_key && pendingEventIdemKeys.has(norm.idempotency_key)) {
      return null
    }
    if (norm.idempotency_key) {
      pendingEventIdemKeys.add(norm.idempotency_key)
    }
    pendingEvents.push(norm)
    return { ...norm }
  }

  function onCredentialLoaded({
    slotId,
    rawId = null,
    provider,
    credentialKey,
    authMethod = 'oauth',
    externalAccountId = null,
    email = null,
    ownerUserId = null,
    owner_user_id = null,
    loadSource = null,
    load_source = null,
    actor = null,
    loadedAt = new Date().toISOString(),
    state = 'ok',
    isHealthy = true,
    slotCode = null,
    recordReloadEvent = false,
    suppressEvents = false,
  } = {}) {
    const p = normalizeSlotProvider(provider)
    const key = cleanStr(credentialKey)
    const canonical = canonicalSlotId(slotId || rawId, p)
    if (!p || !key || !canonical) return null

    const loadedIso = toIso(loadedAt)
    const resolvedCode = lookupSlotCode(canonical, slotCode)
    const cleanEmail = cleanStr(email)
    const cleanExtId = cleanStr(externalAccountId)
    const cleanOwnerId = cleanStr(ownerUserId ?? owner_user_id)
    const cleanLoadSource = cleanStr(loadSource ?? load_source)
    const cleanActor = cleanStr(actor)
    const cleanMethod = cleanStr(authMethod) || 'oauth'
    const cleanState = cleanStr(state) || 'ok'

    let existing = activeBySlot.get(canonical)
    if (!existing && !resolvedPgPool) {
      const fromDb = repo.getActiveBySlot(canonical)
      if (fromDb) {
        activeBySlot.set(canonical, fromDb)
        existing = fromDb
      }
    }

    if (existing && existing.credential_key === key) {
      let changed = false
      const beforeMutate = () => {
        if (!changed) rememberPersistedBeforeMutate(existing)
        changed = true
      }
      if (resolvedCode && resolvedCode !== existing.slot_code) {
        beforeMutate()
        existing.slot_code = resolvedCode
      }
      if (cleanEmail && cleanEmail !== existing.email) {
        beforeMutate()
        existing.email = cleanEmail
      }
      if (cleanExtId && cleanExtId !== existing.external_account_id) {
        beforeMutate()
        existing.external_account_id = cleanExtId
      }
      if (cleanMethod && cleanMethod !== existing.auth_method) {
        beforeMutate()
        existing.auth_method = cleanMethod
      }
      if (cleanOwnerId && cleanOwnerId !== existing.owner_user_id) {
        beforeMutate()
        existing.owner_user_id = cleanOwnerId
      }
      if (cleanLoadSource && cleanLoadSource !== existing.load_source) {
        beforeMutate()
        existing.load_source = cleanLoadSource
      }
      if (cleanActor && cleanActor !== existing.actor) {
        beforeMutate()
        existing.actor = cleanActor
      }
      if (cleanState && cleanState !== existing.last_state) {
        beforeMutate()
        existing.last_state = cleanState
      }
      if (isHealthy && (existing.last_reason || existing.last_detail)) {
        beforeMutate()
        existing.last_reason = null
        existing.last_detail = null
      }
      if (isHealthy && !existing.active_since) {
        beforeMutate()
        existing.active_since = loadedIso
      }
      if (changed) {
        existing.updated_at = loadedIso
        markStructuralDirty(existing)
      }
      if (!suppressEvents && (recordReloadEvent || (cleanLoadSource && cleanLoadSource !== 'backfill'))) {
        recordEvent({
          slotId: canonical,
          provider: p,
          lifecycleId: existing.lifecycle_id,
          credentialKey: key,
          slotCode: existing.slot_code,
          email: existing.email,
          ownerUserId: existing.owner_user_id,
          eventType: 'reimported',
          reason: cleanLoadSource || 'reimported',
          actor: cleanActor || existing.actor || 'system',
          meta: cleanLoadSource ? { load_source: cleanLoadSource } : null,
          createdAt: loadedIso,
        })
      }
      return formatLifecycleSummary(existing, parseMs(loadedIso) ?? Date.now())
    }

    let swappedFrom = null
    if (existing) {
      rememberPersistedBeforeMutate(existing)
      settleActiveWindow(existing, loadedIso)
      existing.status = 'swapped'
      existing.ended_at = loadedIso
      existing.end_reason = 'account_swapped'
      existing.last_state = 'swapped'
      if (cleanActor) existing.actor = cleanActor
      existing.updated_at = loadedIso
      markStructuralDirty(existing)
      activeBySlot.delete(canonical)
      bumpSlotEndGen(canonical)
      swappedFrom = existing
    }

    const row = {
      lifecycle_id: crypto.randomUUID(),
      credential_key: key,
      provider: p,
      auth_method: cleanMethod,
      slot_id: canonical,
      slot_code: resolvedCode,
      external_account_id: cleanExtId,
      email: cleanEmail,
      owner_user_id: cleanOwnerId || swappedFrom?.owner_user_id || null,
      load_source: cleanLoadSource,
      end_detail: null,
      actor: cleanActor,
      status: 'active',
      loaded_at: loadedIso,
      first_used_at: null,
      last_used_at: null,
      ended_at: null,
      end_reason: null,
      active_since: isHealthy ? loadedIso : null,
      active_ms: 0,
      last_state: cleanState,
      last_reason: null,
      last_detail: null,
      refresh_count: 0,
      refresh_fail_count: 0,
      last_refreshed_at: null,
      requests: 0,
      success_requests: 0,
      error_requests: 0,
      status_429_count: 0,
      status_401_count: 0,
      status_403_count: 0,
      status_5xx_count: 0,
      status_529_count: 0,
      attempt_errors: 0,
      input_tokens: 0,
      output_tokens: 0,
      cache_read_tokens: 0,
      cache_creation_tokens: 0,
      total_cost: 0,
      actual_cost: 0,
      duration_ms_sum: 0,
      ttft_ms_sum: 0,
      ttft_count: 0,
      created_at: loadedIso,
      updated_at: loadedIso,
    }

    activeBySlot.set(canonical, row)
    unpersistedIds.add(row.lifecycle_id)
    markStructuralDirty(row)

    if (!suppressEvents) {
      if (swappedFrom) {
        recordEvent({
          slotId: canonical,
          provider: p,
          lifecycleId: swappedFrom.lifecycle_id,
          credentialKey: swappedFrom.credential_key,
          slotCode: swappedFrom.slot_code || resolvedCode,
          email: swappedFrom.email,
          ownerUserId: swappedFrom.owner_user_id,
          eventType: 'swapped',
          reason: 'account_swapped',
          actor: cleanActor || 'system',
          meta: { next_lifecycle_id: row.lifecycle_id, next_credential_key: key },
          idempotencyKey: `${swappedFrom.lifecycle_id}:ended:swapped`,
          createdAt: loadedIso,
        })
      }
      recordEvent({
        slotId: canonical,
        provider: p,
        lifecycleId: row.lifecycle_id,
        credentialKey: key,
        slotCode: resolvedCode,
        email: cleanEmail,
        ownerUserId: row.owner_user_id,
        eventType: 'imported',
        reason: cleanLoadSource || 'imported',
        actor: cleanActor || 'system',
        meta:
          cleanLoadSource || swappedFrom
            ? {
                ...(cleanLoadSource ? { load_source: cleanLoadSource } : {}),
                ...(swappedFrom
                  ? {
                      prev_lifecycle_id: swappedFrom.lifecycle_id,
                      prev_credential_key: swappedFrom.credential_key,
                    }
                  : {}),
              }
            : null,
        idempotencyKey: `${row.lifecycle_id}:imported`,
        createdAt: loadedIso,
      })
    }

    return formatLifecycleSummary(row, parseMs(loadedIso) ?? Date.now())
  }

  function onCredentialStateChange({
    slotId,
    provider = null,
    isHealthy,
    state = null,
    reason = null,
    detail = null,
    actor = null,
    at = new Date().toISOString(),
  } = {}) {
    const canonical = resolveCanonicalSlotId(slotId, provider)
    if (!canonical) return null
    const row = activeBySlot.get(canonical)
    if (!row) return null
    const atIso = toIso(at)
    const nextState = cleanStr(state)

    rememberPersistedBeforeMutate(row)
    if (isHealthy) {
      if (!row.active_since) {
        row.active_since = atIso
      }
      if (nextState) row.last_state = nextState
      row.last_reason = null
      row.last_detail = null
    } else {
      settleActiveWindow(row, atIso)
      if (nextState) row.last_state = nextState
      const prevReason = row.last_reason
      const cleanReason = cleanStr(reason)
      const cleanDetail = sanitizeLifecycleDetail(detail)
      if (cleanReason) row.last_reason = cleanReason
      else if (nextState) row.last_reason = nextState
      if (cleanDetail) row.last_detail = cleanDetail
      else if (row.last_reason !== prevReason) row.last_detail = null
    }

    row.updated_at = atIso
    markStructuralDirty(row)

    const lowerState = nextState?.toLowerCase()
    if (lowerState === 'stopped' || lowerState === 'started') {
      recordEvent({
        slotId: canonical,
        provider: row.provider,
        lifecycleId: row.lifecycle_id,
        credentialKey: row.credential_key,
        slotCode: row.slot_code,
        email: row.email,
        ownerUserId: row.owner_user_id,
        eventType: lowerState === 'stopped' ? 'slot_stopped' : 'slot_started',
        reason: cleanStr(reason) || lowerState,
        detail,
        actor: cleanStr(actor) || 'system',
        createdAt: atIso,
      })
    }

    return formatLifecycleSummary(row, parseMs(atIso) ?? Date.now())
  }

  function onCredentialRefresh({ slotId, provider = null, ok = true, at = new Date().toISOString() } = {}) {
    const canonical = resolveCanonicalSlotId(slotId, provider)
    if (!canonical) return null
    const row = activeBySlot.get(canonical)
    if (!row) return null
    const atIso = toIso(at)

    if (ok) {
      row.refresh_count = nonNegInt(row.refresh_count) + 1
      row.last_refreshed_at = atIso
      queueDelta(row.lifecycle_id, { refresh_count: 1, last_refreshed_at: atIso }, atIso)
    } else {
      row.refresh_fail_count = nonNegInt(row.refresh_fail_count) + 1
      queueDelta(row.lifecycle_id, { refresh_fail_count: 1 }, atIso)
    }
    row.updated_at = atIso
    return formatLifecycleSummary(row, parseMs(atIso) ?? Date.now())
  }

  function onCredentialEnded({
    slotId,
    provider = null,
    status = 'unloaded',
    reason = null,
    detail = null,
    endDetail = null,
    end_detail = null,
    actor = null,
    at = new Date().toISOString(),
    suppressEvents = false,
  } = {}) {
    const canonical = resolveCanonicalSlotId(slotId, provider)
    if (!canonical) return null
    const row = activeBySlot.get(canonical)
    if (!row) return null
    const atIso = toIso(at)
    const normalizedStatus = TERMINAL_STATUSES.has(String(status || '').toLowerCase())
      ? String(status).toLowerCase()
      : 'unloaded'
    const cleanReason = cleanStr(reason) || normalizedStatus
    const sanitizedDetail = sanitizeLifecycleDetail(endDetail ?? end_detail ?? detail)
    const cleanActor = cleanStr(actor)

    rememberPersistedBeforeMutate(row)
    settleActiveWindow(row, atIso)
    row.status = normalizedStatus
    row.ended_at = atIso
    row.end_reason = cleanReason
    if (sanitizedDetail) row.end_detail = sanitizedDetail
    if (cleanActor) row.actor = cleanActor
    row.last_state = normalizedStatus
    row.updated_at = atIso
    activeBySlot.delete(canonical)
    bumpSlotEndGen(canonical)
    markStructuralDirty(row)

    if (!suppressEvents) {
      const eventType = eventTypeForTerminalStatus(normalizedStatus, cleanReason)
      recordEvent({
        slotId: canonical,
        provider: row.provider,
        lifecycleId: row.lifecycle_id,
        credentialKey: row.credential_key,
        slotCode: row.slot_code,
        email: row.email,
        ownerUserId: row.owner_user_id,
        eventType,
        reason: cleanReason,
        detail: sanitizedDetail,
        actor: cleanActor || row.actor || 'system',
        idempotencyKey: `${row.lifecycle_id}:ended:${eventType}`,
        createdAt: atIso,
      })
    }

    const payload = {
      lifecycleId: row.lifecycle_id,
      credentialKey: row.credential_key,
      slotId: canonical,
      slotCode: row.slot_code || null,
      provider: row.provider,
      status: normalizedStatus,
      reason: row.end_reason,
      endDetail: row.end_detail || null,
      actor: cleanActor || row.actor || 'system',
      ownerUserId: row.owner_user_id || null,
      email: row.email || null,
      externalAccountId: row.external_account_id || null,
      loadedAt: row.loaded_at || null,
      at: atIso,
    }
    if (legacyEndedListener) {
      try {
        legacyEndedListener(payload)
      } catch {}
    }
    for (const listener of endedListeners) {
      try {
        listener(payload)
      } catch {}
    }
    return formatLifecycleSummary(row, parseMs(atIso) ?? Date.now())
  }

  function addEndedListener(fn) {
    if (typeof fn !== 'function') return () => {}
    endedListeners.add(fn)
    return () => {
      endedListeners.delete(fn)
    }
  }

  function setEndedListener(fn) {
    legacyEndedListener = typeof fn === 'function' ? fn : null
  }

  function onGeminiMigrated({
    oldSlotId = null,
    newSlotId = null,
    oldRawId = null,
    newRawId = null,
    credentialKey = null,
    email = null,
    externalAccountId = null,
    authMethod = null,
    slotCode = null,
    ownerUserId = null,
    owner_user_id = null,
    actor = null,
    at = new Date().toISOString(),
  } = {}) {
    const oldId = canonicalSlotId(oldSlotId || oldRawId, 'gemini')
    const newId = canonicalSlotId(newSlotId || newRawId, 'gemini')
    if (!newId) return null
    const atIso = toIso(at)
    const prev = oldId ? activeBySlot.get(oldId) : null
    const nextEmail = cleanStr(email)
    const cleanOwnerId = cleanStr(ownerUserId ?? owner_user_id)
    const cleanActor = cleanStr(actor)
    const nextKey =
      cleanStr(credentialKey) ||
      (nextEmail ? deriveCredentialKey({ provider: 'gemini', email: nextEmail, authMethod }) : null) ||
      prev?.credential_key ||
      null
    const resolvedCode = lookupSlotCode(newId, slotCode || prev?.slot_code)

    if (prev) {
      if (nextKey && prev.credential_key === nextKey) {
        rememberPersistedBeforeMutate(prev)
        if (oldId !== newId) {
          activeBySlot.delete(oldId)
          bumpSlotEndGen(oldId)
          prev.slot_id = newId
          activeBySlot.set(newId, prev)
        }
        if (resolvedCode) prev.slot_code = resolvedCode
        if (nextEmail) prev.email = nextEmail
        if (cleanStr(externalAccountId)) prev.external_account_id = cleanStr(externalAccountId)
        if (cleanStr(authMethod)) prev.auth_method = cleanStr(authMethod)
        if (cleanOwnerId) prev.owner_user_id = cleanOwnerId
        if (cleanActor) prev.actor = cleanActor
        prev.updated_at = atIso
        markStructuralDirty(prev)
        recordEvent({
          slotId: newId,
          provider: 'gemini',
          lifecycleId: prev.lifecycle_id,
          credentialKey: prev.credential_key,
          slotCode: prev.slot_code,
          email: prev.email,
          ownerUserId: prev.owner_user_id,
          eventType: 'migrated',
          reason: 'gemini_slot_migrated',
          actor: cleanActor || 'system',
          meta: { old_slot_id: oldId, new_slot_id: newId },
          createdAt: atIso,
        })
        return formatLifecycleSummary(prev, parseMs(atIso) ?? Date.now())
      }

      // Different credential loaded during Gemini re-import: close old and open new.
      onCredentialEnded({
        slotId: oldId,
        provider: 'gemini',
        status: 'migrated',
        reason: 'gemini_reimport_account_changed',
        actor: cleanActor,
        at: atIso,
      })
    }

    if (!nextKey) return null
    return onCredentialLoaded({
      slotId: newId,
      provider: 'gemini',
      credentialKey: nextKey,
      authMethod: authMethod || 'oauth',
      externalAccountId,
      email: nextEmail,
      ownerUserId: cleanOwnerId || prev?.owner_user_id || null,
      loadSource: 'gemini_reimport',
      actor: cleanActor,
      loadedAt: atIso,
      state: 'authorized',
      isHealthy: true,
      slotCode: resolvedCode,
    })
  }

  function recordRequest(entry) {
    if (!entry || typeof entry !== 'object') return false
    const rawSlotId = cleanStr(entry.slot_id || entry.vm_id)
    if (!rawSlotId) return false
    const provider = inferProviderFromEntry(rawSlotId, entry, slotRegistry)
    const canonical = resolveCanonicalSlotId(rawSlotId, provider)
    const tsIso = toIso(entry.created_at ?? entry.ts)

    let row = activeBySlot.get(canonical)
    if (!row) {
      // Fallback auto-open when traffic reaches a healthy slot before startup backfill ran.
      const fallbackKey =
        cleanStr(entry.credential_key) ||
        cleanStr(entry.usage_account_id) ||
        (cleanStr(entry.final_account_id) && cleanStr(entry.final_account_id) !== rawSlotId
          ? provider === 'anthropic'
            ? `claude:${cleanStr(entry.final_account_id)}`
            : provider === 'openai' && !cleanStr(entry.final_account_id).startsWith('openai:')
              ? `openai:${cleanStr(entry.final_account_id)}`
              : cleanStr(entry.final_account_id)
          : null) ||
        (cleanStr(entry.account_id) && cleanStr(entry.account_id) !== rawSlotId
          ? provider === 'anthropic'
            ? `claude:${cleanStr(entry.account_id)}`
            : provider === 'openai' && !cleanStr(entry.account_id).startsWith('openai:')
              ? `openai:${cleanStr(entry.account_id)}`
              : cleanStr(entry.account_id)
          : null) ||
        (normEmail(entry.email) ? deriveCredentialKey({ provider, email: entry.email }) : null) ||
        `${provider}:slot:${rawIdFromSlotId(canonical)}`

      onCredentialLoaded({
        slotId: canonical,
        provider,
        credentialKey: fallbackKey,
        authMethod: entry.auth_method || 'oauth',
        externalAccountId: cleanStr(entry.final_account_id || entry.account_id),
        email: cleanStr(entry.email),
        ownerUserId: cleanStr(entry.vm_owner_user_id || entry.owner_user_id),
        loadSource: 'traffic_auto_open',
        loadedAt: tsIso,
        state: 'ok',
        isHealthy: true,
        suppressEvents: true,
      })
      row = activeBySlot.get(canonical)
      if (!row) return false
    }

    const httpStatus = Number(entry.status) || 0
    const upstreamStatus = Number(entry.upstream_status ?? entry.status) || 0
    const isSuccess =
      entry.ok === true || (entry.ok !== false && httpStatus >= 200 && httpStatus < 300 && !entry.error_code)
    const buckets = classifyStatusBuckets(upstreamStatus || httpStatus)

    const usage = entry.usage && typeof entry.usage === 'object' ? entry.usage : {}
    const inputTokens = nonNegInt(entry.input_tokens ?? usage.input_tokens)
    const outputTokens = nonNegInt(entry.output_tokens ?? usage.output_tokens)
    const cacheReadTokens = nonNegInt(
      entry.cache_read_tokens ?? usage.cache_read_input_tokens ?? usage.cache_read_tokens,
    )
    const cacheCreationTokens = nonNegInt(
      entry.cache_creation_tokens ?? usage.cache_creation_input_tokens ?? usage.cache_creation_tokens,
    )
    const totalCost = nonNegNum(entry.total_cost)
    const actualCost = nonNegNum(entry.actual_cost)
    const durationMs = nonNegInt(entry.duration_ms)
    const hasTtft =
      entry.first_token_ms != null && Number.isFinite(Number(entry.first_token_ms)) && Number(entry.first_token_ms) >= 0
    const ttftMs = hasTtft ? Math.floor(Number(entry.first_token_ms)) : 0
    const ttftCount = hasTtft ? 1 : 0

    // Update live in-memory snapshot immediately.
    row.requests = nonNegInt(row.requests) + 1
    if (isSuccess) row.success_requests = nonNegInt(row.success_requests) + 1
    else row.error_requests = nonNegInt(row.error_requests) + 1
    row.status_429_count = nonNegInt(row.status_429_count) + buckets.s429
    row.status_401_count = nonNegInt(row.status_401_count) + buckets.s401
    row.status_403_count = nonNegInt(row.status_403_count) + buckets.s403
    row.status_5xx_count = nonNegInt(row.status_5xx_count) + buckets.s5xx
    row.status_529_count = nonNegInt(row.status_529_count) + buckets.s529
    row.input_tokens = nonNegInt(row.input_tokens) + inputTokens
    row.output_tokens = nonNegInt(row.output_tokens) + outputTokens
    row.cache_read_tokens = nonNegInt(row.cache_read_tokens) + cacheReadTokens
    row.cache_creation_tokens = nonNegInt(row.cache_creation_tokens) + cacheCreationTokens
    row.total_cost = nonNegNum(row.total_cost) + totalCost
    row.actual_cost = nonNegNum(row.actual_cost) + actualCost
    row.duration_ms_sum = nonNegInt(row.duration_ms_sum) + durationMs
    row.ttft_ms_sum = nonNegInt(row.ttft_ms_sum) + ttftMs
    row.ttft_count = nonNegInt(row.ttft_count) + ttftCount
    if (!row.first_used_at || tsIso < row.first_used_at) row.first_used_at = tsIso
    if (!row.last_used_at || tsIso > row.last_used_at) row.last_used_at = tsIso
    row.updated_at = tsIso

    queueDelta(
      row.lifecycle_id,
      {
        first_used_at: tsIso,
        last_used_at: tsIso,
        requests: 1,
        success_requests: isSuccess ? 1 : 0,
        error_requests: isSuccess ? 0 : 1,
        status_429_count: buckets.s429,
        status_401_count: buckets.s401,
        status_403_count: buckets.s403,
        status_5xx_count: buckets.s5xx,
        status_529_count: buckets.s529,
        input_tokens: inputTokens,
        output_tokens: outputTokens,
        cache_read_tokens: cacheReadTokens,
        cache_creation_tokens: cacheCreationTokens,
        total_cost: totalCost,
        actual_cost: actualCost,
        duration_ms_sum: durationMs,
        ttft_ms_sum: ttftMs,
        ttft_count: ttftCount,
      },
      tsIso,
    )
    return true
  }

  function recordAttemptError({ slotId, provider = null, statusCode = 0, at = new Date().toISOString() } = {}) {
    const canonical = resolveCanonicalSlotId(slotId, provider)
    if (!canonical) return false
    const row = activeBySlot.get(canonical)
    if (!row) return false
    const atIso = toIso(at)
    const buckets = classifyStatusBuckets(statusCode)

    row.attempt_errors = nonNegInt(row.attempt_errors) + 1
    row.status_429_count = nonNegInt(row.status_429_count) + buckets.s429
    row.status_401_count = nonNegInt(row.status_401_count) + buckets.s401
    row.status_403_count = nonNegInt(row.status_403_count) + buckets.s403
    row.status_5xx_count = nonNegInt(row.status_5xx_count) + buckets.s5xx
    row.status_529_count = nonNegInt(row.status_529_count) + buckets.s529
    row.updated_at = atIso

    queueDelta(
      row.lifecycle_id,
      {
        attempt_errors: 1,
        status_429_count: buckets.s429,
        status_401_count: buckets.s401,
        status_403_count: buckets.s403,
        status_5xx_count: buckets.s5xx,
        status_529_count: buckets.s529,
      },
      atIso,
    )
    return true
  }

  function backfillExistingSlots({ vms = [], geminiEnvs = [] } = {}) {
    let seeded = 0
    let skipped = 0
    const nowIso = new Date().toISOString()

    for (const vm of vms || []) {
      if (!isVmBackfillEligible(vm)) {
        skipped += 1
        continue
      }
      const p = normalizeSlotProvider(vm)
      const slotId = canonicalSlotId(vm.id, p)
      if (activeBySlot.has(slotId) || (!resolvedPgPool && repo.getActiveBySlot(slotId))) {
        skipped += 1
        continue
      }
      const isOpenAi = p === 'openai'
      const email = cleanStr(vm.email || (isOpenAi ? vm.codex?.email : vm.claude?.email))
      const accountUuid = isOpenAi ? null : cleanStr(vm.account_uuid || vm.claude?.account_uuid)
      const chatgptAccountId = isOpenAi ? cleanStr(vm.codex?.chatgpt_account_id || vm.org_uuid) : null
      const authMethod = isOpenAi ? 'oauth' : cleanStr(vm.credential_mode || vm.claude?.mode) || 'oauth'
      const credKey =
        deriveCredentialKey({
          provider: p,
          accountUuid,
          chatgptAccountId,
          email,
          authMethod,
        }) || `${p}:slot:${vm.id}`
      const loadedAt = isOpenAi
        ? vm.codex?.loaded_at || vm.codex?.updated_at || vm.created_at || nowIso
        : vm.claude?.loaded_at || vm.claude?.refreshed_at || vm.created_at || nowIso

      onCredentialLoaded({
        slotId,
        provider: p,
        credentialKey: credKey,
        authMethod,
        externalAccountId: isOpenAi ? chatgptAccountId : accountUuid,
        email,
        ownerUserId: cleanStr(vm.owner_user_id),
        loadSource: 'backfill',
        loadedAt,
        state: isOpenAi ? 'normal' : 'ok',
        isHealthy: vm.schedulable !== false,
        suppressEvents: true,
      })
      seeded += 1
    }

    for (const env of geminiEnvs || []) {
      if (!isGeminiBackfillEligible(env)) {
        skipped += 1
        continue
      }
      const slotId = canonicalSlotId(env.id, 'gemini')
      if (activeBySlot.has(slotId) || (!resolvedPgPool && repo.getActiveBySlot(slotId))) {
        skipped += 1
        continue
      }
      const email = cleanStr(
        env.email ||
          env.account?.email ||
          env.account?.principal_email ||
          env.computer_profile?.account?.principal_email,
      )
      const authMethod = cleanStr(env.auth_mode || env.auth_method) || 'oauth'
      const credKey =
        deriveCredentialKey({
          provider: 'gemini',
          googleSub: env.account?.sub || env.account?.id || null,
          email,
          authMethod,
        }) || `gemini:slot:${env.id}`
      const loadedAt = env.loaded_at || env.created_at || nowIso
      onCredentialLoaded({
        slotId,
        provider: 'gemini',
        credentialKey: credKey,
        authMethod,
        externalAccountId: cleanStr(env.account?.project_id),
        email,
        ownerUserId: cleanStr(env.owner_user_id),
        loadSource: 'backfill',
        loadedAt,
        state: 'authorized',
        isHealthy: env.schedulable !== false,
        suppressEvents: true,
      })
      seeded += 1
    }

    return { seeded, skipped }
  }

  function snapshotPendingBatch() {
    if (!pendingStructural.size && !pendingDeltas.size && !pendingEvents.length) return null
    const rawStructural = [...pendingStructural.values()]
    const deltas = [...pendingDeltas.values()]
    const events = pendingEvents.splice(0, pendingEvents.length)
    pendingEventIdemKeys.clear()
    const newIds = [...pendingStructural.keys()].filter((id) => unpersistedIds.has(id))
    const newIdSet = new Set(newIds)
    const deltasById = new Map(deltas.map((d) => [d.lifecycle_id, d]))
    const snapshots = new Map(persistedSnapshots)

    const structuralForDb = rawStructural.map((row) => {
      if (!newIdSet.has(row.lifecycle_id)) return row
      const d = deltasById.get(row.lifecycle_id)
      if (!d) return row
      // Zero-out the pending delta portion on first insert so the subsequent
      // additive applyDeltas() produces the exact live total without double-counting.
      return {
        ...row,
        active_ms: Math.max(0, nonNegInt(row.active_ms) - nonNegInt(d.active_ms_delta)),
        refresh_count: Math.max(0, nonNegInt(row.refresh_count) - nonNegInt(d.refresh_count)),
        refresh_fail_count: Math.max(0, nonNegInt(row.refresh_fail_count) - nonNegInt(d.refresh_fail_count)),
        requests: Math.max(0, nonNegInt(row.requests) - nonNegInt(d.requests)),
        success_requests: Math.max(0, nonNegInt(row.success_requests) - nonNegInt(d.success_requests)),
        error_requests: Math.max(0, nonNegInt(row.error_requests) - nonNegInt(d.error_requests)),
        status_429_count: Math.max(0, nonNegInt(row.status_429_count) - nonNegInt(d.status_429_count)),
        status_401_count: Math.max(0, nonNegInt(row.status_401_count) - nonNegInt(d.status_401_count)),
        status_403_count: Math.max(0, nonNegInt(row.status_403_count) - nonNegInt(d.status_403_count)),
        status_5xx_count: Math.max(0, nonNegInt(row.status_5xx_count) - nonNegInt(d.status_5xx_count)),
        status_529_count: Math.max(0, nonNegInt(row.status_529_count) - nonNegInt(d.status_529_count)),
        attempt_errors: Math.max(0, nonNegInt(row.attempt_errors) - nonNegInt(d.attempt_errors)),
        input_tokens: Math.max(0, nonNegInt(row.input_tokens) - nonNegInt(d.input_tokens)),
        output_tokens: Math.max(0, nonNegInt(row.output_tokens) - nonNegInt(d.output_tokens)),
        cache_read_tokens: Math.max(0, nonNegInt(row.cache_read_tokens) - nonNegInt(d.cache_read_tokens)),
        cache_creation_tokens: Math.max(0, nonNegInt(row.cache_creation_tokens) - nonNegInt(d.cache_creation_tokens)),
        total_cost: Math.max(0, nonNegNum(row.total_cost) - nonNegNum(d.total_cost)),
        actual_cost: Math.max(0, nonNegNum(row.actual_cost) - nonNegNum(d.actual_cost)),
        duration_ms_sum: Math.max(0, nonNegInt(row.duration_ms_sum) - nonNegInt(d.duration_ms_sum)),
        ttft_ms_sum: Math.max(0, nonNegInt(row.ttft_ms_sum) - nonNegInt(d.ttft_ms_sum)),
        ttft_count: Math.max(0, nonNegInt(row.ttft_count) - nonNegInt(d.ttft_count)),
        first_used_at: null,
        last_used_at: null,
        last_refreshed_at: null,
      }
    })

    pendingStructural.clear()
    pendingDeltas.clear()
    persistedSnapshots.clear()
    for (const id of newIds) unpersistedIds.delete(id)
    return { rawStructural, structural: structuralForDb, deltas, events, newIds, snapshots }
  }

  function restoreFailedBatch(batch) {
    if (!batch) return
    for (const id of batch.newIds || []) unpersistedIds.add(id)
    for (const [id, snap] of batch.snapshots || []) {
      if (!persistedSnapshots.has(id)) persistedSnapshots.set(id, snap)
    }
    for (const row of batch.rawStructural || []) {
      if (!pendingStructural.has(row.lifecycle_id)) {
        pendingStructural.set(row.lifecycle_id, row)
      }
    }
    for (const d of batch.deltas || []) {
      const existing = pendingDeltas.get(d.lifecycle_id)
      if (!existing) {
        pendingDeltas.set(d.lifecycle_id, d)
      } else {
        addIntoDelta(existing, d)
      }
    }
    if (batch.events?.length) {
      // Prepend failed events while preserving newer queued events and idempotency keys.
      const restored = []
      for (const ev of batch.events) {
        if (ev.idempotency_key) {
          if (pendingEventIdemKeys.has(ev.idempotency_key)) continue
          pendingEventIdemKeys.add(ev.idempotency_key)
        }
        restored.push(ev)
      }
      pendingEvents.unshift(...restored)
    }
  }

  async function flush({ background = false } = {}) {
    if (flushInFlight) {
      await flushInFlight
      if (!pendingStructural.size && !pendingDeltas.size && !pendingEvents.length) {
        return { structural: 0, deltas: 0, events: 0 }
      }
    }
    const batch = snapshotPendingBatch()
    if (!batch) return { structural: 0, deltas: 0, events: 0 }

    const run = async () => {
      try {
        if (resolvedPgPool) {
          if (batch.structural.length) {
            await upsertCredentialLifecyclesBatchPgAsync(resolvedPgPool, batch.structural)
          }
          if (batch.deltas.length) {
            await applyCredentialLifecycleDeltasPgAsync(resolvedPgPool, batch.deltas)
          }
          if (batch.events.length) {
            await insertCredentialLifecycleEventsBatchPgAsync(resolvedPgPool, batch.events)
          }
        } else if (background && useWriteBehind && writeBehindArmed() && isDbOpen() && db === getDb()) {
          enqueueWrite(() => {
            if (batch.structural.length) repo.upsertStructuralBatch(batch.structural)
            if (batch.deltas.length) repo.applyDeltas(batch.deltas)
            if (batch.events.length) repo.insertEventsBatch(batch.events)
          })
        } else {
          withTransaction(db, () => {
            if (batch.structural.length) repo.upsertStructuralBatch(batch.structural)
            if (batch.deltas.length) repo.applyDeltas(batch.deltas)
            if (batch.events.length) repo.insertEventsBatch(batch.events)
          })
        }
        return {
          structural: batch.structural.length,
          deltas: batch.deltas.length,
          events: batch.events.length,
        }
      } catch (err) {
        restoreFailedBatch(batch)
        throw err
      }
    }

    const batchEndedIds = new Set()
    const batchEndedSlots = new Set()
    for (const row of batch.structural) {
      if (row?.lifecycle_id && row.status !== 'active') {
        batchEndedIds.add(row.lifecycle_id)
        if (row.slot_id) batchEndedSlots.add(row.slot_id)
      }
      const prevSnap = batch.snapshots?.get(row?.lifecycle_id)
      if (prevSnap?.slot_id && prevSnap.slot_id !== row?.slot_id) {
        batchEndedSlots.add(prevSnap.slot_id)
      }
    }
    flushingEndedIds = batchEndedIds.size ? batchEndedIds : null
    flushInFlight = run()
    try {
      return await flushInFlight
    } finally {
      for (const slotId of batchEndedSlots) bumpSlotEndGen(slotId)
      flushInFlight = null
      flushingEndedIds = null
    }
  }

  function overlayAggregateWithPending(credentialKey, dbAgg, nowMs) {
    let agg = dbAgg
      ? { ...dbAgg }
      : {
          credential_key: credentialKey,
          lifecycles_count: 0,
          first_loaded_at: null,
          last_loaded_at: null,
          first_used_at: null,
          last_used_at: null,
          active_ms: 0,
          refresh_count: 0,
          refresh_fail_count: 0,
          requests: 0,
          success_requests: 0,
          error_requests: 0,
          status_429_count: 0,
          status_401_count: 0,
          status_403_count: 0,
          status_5xx_count: 0,
          status_529_count: 0,
          attempt_errors: 0,
          input_tokens: 0,
          output_tokens: 0,
          cache_read_tokens: 0,
          cache_creation_tokens: 0,
          total_tokens: 0,
          total_cost: 0,
          actual_cost: 0,
          duration_ms_sum: 0,
          ttft_ms_sum: 0,
          ttft_count: 0,
          avg_duration_ms: 0,
          avg_ttft_ms: 0,
        }

    // Track unpersisted lifecycles and unflushed deltas for this credential_key.
    const seenIds = new Set()
    const matchingRows = []
    for (const row of activeBySlot.values()) {
      if (row.credential_key === credentialKey) {
        seenIds.add(row.lifecycle_id)
        matchingRows.push(row)
      }
    }
    for (const row of pendingStructural.values()) {
      if (row.credential_key === credentialKey && !seenIds.has(row.lifecycle_id)) {
        seenIds.add(row.lifecycle_id)
        matchingRows.push(row)
      }
    }

    for (const row of matchingRows) {
      if (unpersistedIds.has(row.lifecycle_id)) {
        agg.lifecycles_count += 1
        if (!agg.first_loaded_at || row.loaded_at < agg.first_loaded_at) agg.first_loaded_at = row.loaded_at
        if (!agg.last_loaded_at || row.loaded_at > agg.last_loaded_at) agg.last_loaded_at = row.loaded_at
      }
      const d = pendingDeltas.get(row.lifecycle_id)
      if (d) {
        agg.active_ms += d.active_ms_delta
        agg.refresh_count += d.refresh_count
        agg.refresh_fail_count += d.refresh_fail_count
        if (d.first_used_at && (!agg.first_used_at || d.first_used_at < agg.first_used_at)) {
          agg.first_used_at = d.first_used_at
        }
        if (d.last_used_at && (!agg.last_used_at || d.last_used_at > agg.last_used_at)) {
          agg.last_used_at = d.last_used_at
        }
        agg.requests += d.requests
        agg.success_requests += d.success_requests
        agg.error_requests += d.error_requests
        agg.status_429_count += d.status_429_count
        agg.status_401_count += d.status_401_count
        agg.status_403_count += d.status_403_count
        agg.status_5xx_count += d.status_5xx_count
        agg.status_529_count += d.status_529_count
        agg.attempt_errors += d.attempt_errors
        agg.input_tokens += d.input_tokens
        agg.output_tokens += d.output_tokens
        agg.cache_read_tokens += d.cache_read_tokens
        agg.cache_creation_tokens += d.cache_creation_tokens
        agg.total_cost += d.total_cost
        agg.actual_cost += d.actual_cost
        agg.duration_ms_sum += d.duration_ms_sum
        agg.ttft_ms_sum += d.ttft_ms_sum
        agg.ttft_count += d.ttft_count
      }
      if (row.status === 'active' && row.active_since) {
        const sinceMs = parseMs(row.active_since)
        if (sinceMs != null && nowMs > sinceMs) {
          agg.active_ms += Math.floor(nowMs - sinceMs)
        }
      }
    }

    if (!agg.lifecycles_count) return null
    agg.total_tokens = agg.input_tokens + agg.output_tokens + agg.cache_read_tokens + agg.cache_creation_tokens
    agg.avg_duration_ms = agg.requests > 0 ? Math.round(agg.duration_ms_sum / agg.requests) : 0
    agg.avg_ttft_ms = agg.ttft_count > 0 ? Math.round(agg.ttft_ms_sum / agg.ttft_count) : 0
    return agg
  }

  function overlayRowWithLive(row) {
    if (!row) return null
    const live = activeBySlot.get(row.slot_id)
    if (live && live.lifecycle_id === row.lifecycle_id) return live
    const pending = pendingStructural.get(row.lifecycle_id)
    if (pending) return pending
    return row
  }

  function collectLiveInMemoryRows() {
    const byId = new Map()
    for (const row of activeBySlot.values()) {
      byId.set(row.lifecycle_id, row)
    }
    for (const row of pendingStructural.values()) {
      if (!byId.has(row.lifecycle_id)) {
        byId.set(row.lifecycle_id, row)
      }
    }
    return byId
  }

  function overlayLifecyclesList(dbResult, filters, nowMs) {
    const liveById = collectLiveInMemoryRows()
    const limit = clampLimit(filters.limit, 100, 500)
    const offset = clampOffset(filters.offset)

    // Adjust total for unpersisted rows and persisted rows whose filter membership changed in memory.
    let totalDelta = 0
    const extraMatchingRows = []
    const excludedPersistedIds = new Set()

    for (const row of liveById.values()) {
      const matchesNow = matchesLifecycleFilters(row, filters, { ignoreStatus: false })
      if (unpersistedIds.has(row.lifecycle_id)) {
        if (matchesNow) {
          totalDelta += 1
          extraMatchingRows.push(row)
        }
        continue
      }
      const prevSnap = persistedSnapshots.get(row.lifecycle_id)
      if (prevSnap) {
        const matchedBefore = matchesLifecycleFilters(prevSnap, filters, { ignoreStatus: false })
        if (!matchedBefore && matchesNow) {
          totalDelta += 1
          extraMatchingRows.push(row)
        } else if (matchedBefore && !matchesNow) {
          totalDelta -= 1
          excludedPersistedIds.add(row.lifecycle_id)
        }
      }
    }

    const byId = new Map()
    for (const dbRow of dbResult?.items || []) {
      if (excludedPersistedIds.has(dbRow.lifecycle_id)) continue
      const overlaid = overlayRowWithLive(dbRow)
      if (matchesLifecycleFilters(overlaid, filters, { ignoreStatus: false })) {
        byId.set(overlaid.lifecycle_id, overlaid)
      }
    }
    if (offset === 0) {
      for (const extra of extraMatchingRows) {
        byId.set(extra.lifecycle_id, extra)
      }
    }

    const sorted = [...byId.values()].sort((a, b) => compareLifecycleRows(a, b, filters.sort))
    const pageRows = sorted.slice(0, limit)
    const total = Math.max(pageRows.length, Number(dbResult?.total || 0) + totalDelta)

    return {
      items: pageRows.map((r) => formatLifecycleSummary(r, nowMs)),
      total,
    }
  }

  function overlaySummaryWithPending(dbSummary, filters, nowMs) {
    const base = dbSummary || createEmptyLifecycleSummary()
    const summary = {
      total_imported: nonNegInt(base.total_imported),
      distinct_accounts: nonNegInt(base.distinct_accounts),
      by_status: { ...base.by_status },
      dead_total: nonNegInt(base.dead_total),
      by_provider: Object.fromEntries(Object.entries(base.by_provider || {}).map(([k, v]) => [k, { ...v }])),
      totals: { ...base.totals },
    }

    const liveById = collectLiveInMemoryRows()
    const unpersistedKeys = new Set()

    for (const row of liveById.values()) {
      const matchesNow = matchesLifecycleFilters(row, filters, { ignoreStatus: true })
      if (unpersistedIds.has(row.lifecycle_id)) {
        if (matchesNow) {
          adjustSummaryStatusBucket(summary, row.provider, row.status, 1)
          if (row.credential_key) unpersistedKeys.add(row.credential_key)
          const inTok = nonNegInt(row.input_tokens)
          const outTok = nonNegInt(row.output_tokens)
          const crTok = nonNegInt(row.cache_read_tokens)
          const ccTok = nonNegInt(row.cache_creation_tokens)
          summary.totals.requests += nonNegInt(row.requests)
          summary.totals.success_requests += nonNegInt(row.success_requests)
          summary.totals.error_requests += nonNegInt(row.error_requests)
          summary.totals.input_tokens += inTok
          summary.totals.output_tokens += outTok
          summary.totals.cache_read_tokens += crTok
          summary.totals.cache_creation_tokens += ccTok
          summary.totals.total_tokens += inTok + outTok + crTok + ccTok
          summary.totals.total_cost += nonNegNum(row.total_cost)
          summary.totals.actual_cost += nonNegNum(row.actual_cost)
          summary.totals.active_ms += nonNegInt(row.active_ms)
          if (row.status === 'active' && row.active_since) {
            const sinceMs = parseMs(row.active_since)
            if (sinceMs != null && nowMs > sinceMs) {
              summary.totals.active_ms += Math.floor(nowMs - sinceMs)
            }
          }
        }
        continue
      }

      // Persisted row: adjust status transition if dirty, and add pending deltas + open active_since.
      const prevSnap = persistedSnapshots.get(row.lifecycle_id)
      if (prevSnap) {
        const matchedBefore = matchesLifecycleFilters(prevSnap, filters, { ignoreStatus: true })
        if (matchedBefore && !matchesNow) {
          adjustSummaryStatusBucket(summary, prevSnap.provider, prevSnap.status, -1)
        } else if (!matchedBefore && matchesNow) {
          adjustSummaryStatusBucket(summary, row.provider, row.status, 1)
        } else if (matchedBefore && matchesNow && prevSnap.status !== row.status) {
          adjustSummaryStatusBucket(summary, prevSnap.provider, prevSnap.status, -1)
          adjustSummaryStatusBucket(summary, row.provider, row.status, 1)
        }
      }

      if (matchesNow) {
        const d = pendingDeltas.get(row.lifecycle_id)
        if (d) {
          const inTok = nonNegInt(d.input_tokens)
          const outTok = nonNegInt(d.output_tokens)
          const crTok = nonNegInt(d.cache_read_tokens)
          const ccTok = nonNegInt(d.cache_creation_tokens)
          summary.totals.requests += nonNegInt(d.requests)
          summary.totals.success_requests += nonNegInt(d.success_requests)
          summary.totals.error_requests += nonNegInt(d.error_requests)
          summary.totals.input_tokens += inTok
          summary.totals.output_tokens += outTok
          summary.totals.cache_read_tokens += crTok
          summary.totals.cache_creation_tokens += ccTok
          summary.totals.total_tokens += inTok + outTok + crTok + ccTok
          summary.totals.total_cost += nonNegNum(d.total_cost)
          summary.totals.actual_cost += nonNegNum(d.actual_cost)
          summary.totals.active_ms += nonNegInt(d.active_ms_delta)
        }
        if (row.status === 'active' && row.active_since) {
          const sinceMs = parseMs(row.active_since)
          if (sinceMs != null && nowMs > sinceMs) {
            summary.totals.active_ms += Math.floor(nowMs - sinceMs)
          }
        }
      }
    }

    if (unpersistedKeys.size) {
      // Best-effort distinct bump: only add keys not already present in any persisted active row.
      const knownPersistedKeys = new Set()
      for (const row of liveById.values()) {
        if (!unpersistedIds.has(row.lifecycle_id) && row.credential_key) {
          knownPersistedKeys.add(row.credential_key)
        }
      }
      for (const k of unpersistedKeys) {
        if (!knownPersistedKeys.has(k)) {
          summary.distinct_accounts += 1
        }
      }
      if (summary.distinct_accounts > summary.total_imported) {
        summary.distinct_accounts = summary.total_imported
      }
    }

    return summary
  }

  function overlayEventsWithPending(dbRes, filters = {}) {
    const limit = clampLimit(filters.limit, 50, 500)
    const offset = clampOffset(filters.offset)
    const byEventType = { ...(dbRes?.by_event_type || {}) }
    if (!pendingEvents.length) {
      return {
        items: dbRes?.items || [],
        total: Number(dbRes?.total || 0),
        by_event_type: byEventType,
      }
    }

    const dbEventIds = new Set((dbRes?.items || []).map((e) => e.event_id))
    const dbIdemKeys = new Set((dbRes?.items || []).map((e) => e.idempotency_key).filter(Boolean))

    const matchingPending = []
    for (const ev of pendingEvents) {
      if (dbEventIds.has(ev.event_id)) continue
      if (ev.idempotency_key && dbIdemKeys.has(ev.idempotency_key)) continue
      if (matchesEventFilters(ev, filters, { ignoreEventType: true })) {
        byEventType[ev.event_type] = (byEventType[ev.event_type] || 0) + 1
      }
      if (matchesEventFilters(ev, filters, { ignoreEventType: false })) {
        matchingPending.push({ ...ev })
      }
    }

    const total = Number(dbRes?.total || 0) + matchingPending.length
    if (!matchingPending.length || offset > 0) {
      return { items: dbRes?.items || [], total, by_event_type: byEventType }
    }

    const combined = [...matchingPending, ...(dbRes?.items || [])]
    combined.sort((a, b) => {
      if (a.created_at !== b.created_at) return a.created_at < b.created_at ? 1 : -1
      return String(b.event_id || '').localeCompare(String(a.event_id || ''))
    })
    return { items: combined.slice(0, limit), total, by_event_type: byEventType }
  }

  function isUnflushedEndedLifecycle(lifecycleId) {
    if (!lifecycleId) return false
    const pending = pendingStructural.get(lifecycleId)
    if (pending && pending.status !== 'active') return true
    return Boolean(flushingEndedIds?.has(lifecycleId))
  }

  function snapshotUnflushedEndedIds() {
    let ids = null
    for (const [id, row] of pendingStructural) {
      if (row && row.status !== 'active') {
        if (!ids) ids = new Set()
        ids.add(id)
      }
    }
    if (flushingEndedIds) {
      for (const id of flushingEndedIds) {
        if (!ids) ids = new Set()
        ids.add(id)
      }
    }
    return ids
  }

  function getSlotLifecycleSummary(slotId, nowMs = Date.now()) {
    const canonical = resolveCanonicalSlotId(slotId)
    if (!canonical) return null
    const active = activeBySlot.get(canonical)
    if (active) return formatLifecycleSummary(active, nowMs)
    if (!resolvedPgPool) {
      const fromDb = repo.getActiveBySlot(canonical)
      if (fromDb && !isUnflushedEndedLifecycle(fromDb.lifecycle_id)) return formatLifecycleSummary(fromDb, nowMs)
    }
    return null
  }

  /**
   * Batch-prefetch active lifecycle summaries for a list of VM objects or slot IDs
   * in 1 async PG18 query (`ANY($1::text[])`, `0 Atomics.wait`), respecting
   * `canonicalSlotId` semantics and skipping unflushed ended lifecycles so local
   * terminations are never resurrected before flush completes.
   * @param {Array<string|object>} items
   * @param {{ nowMs?: number, pgPool?: import('pg').Pool|null }} [opts]
   * @returns {Promise<Map<string, object|null>>}
   */
  async function prefetchSlotLifecycleSummariesAsync(
    items = [],
    { nowMs = Date.now(), pgPool: overridePool = null } = {},
  ) {
    const result = new Map()
    const missing = []
    const seenKeys = new Set()
    const missingCanonicals = new Set()

    for (const item of items || []) {
      const isObj = item && typeof item === 'object'
      const rawKey = isObj
        ? cleanStr(item.id ?? item.slot_id ?? item.slotId ?? item.raw_id ?? item.rawId)
        : cleanStr(item)
      if (!rawKey || seenKeys.has(rawKey)) continue
      seenKeys.add(rawKey)
      const provider = isObj ? normalizeSlotProvider(item) : null
      const canonical = resolveCanonicalSlotId(rawKey, provider || null)
      if (!canonical) {
        result.set(rawKey, null)
        continue
      }
      const active = activeBySlot.get(canonical)
      if (active) {
        result.set(rawKey, formatLifecycleSummary(active, nowMs))
        continue
      }
      missing.push({ rawKey, canonical, startSlotGen: slotEndGen.get(canonical) ?? 0 })
      missingCanonicals.add(canonical)
    }

    if (!missing.length) return result

    const pool = overridePool && typeof overridePool.query === 'function' ? overridePool : resolvedPgPool
    if (pool) {
      const endedBeforeAwait = snapshotUnflushedEndedIds()
      const fetched = await listActiveCredentialLifecyclesBySlotsPgAsync(pool, [...missingCanonicals])
      for (const { rawKey, canonical, startSlotGen } of missing) {
        const liveNow = activeBySlot.get(canonical)
        if (liveNow) {
          result.set(rawKey, formatLifecycleSummary(liveNow, nowMs))
          continue
        }
        const row = fetched.get(canonical) || null
        const slotGenChanged = (slotEndGen.get(canonical) ?? 0) !== startSlotGen
        if (
          row &&
          !slotGenChanged &&
          !endedBeforeAwait?.has(row.lifecycle_id) &&
          !isUnflushedEndedLifecycle(row.lifecycle_id)
        ) {
          activeBySlot.set(canonical, row)
          result.set(rawKey, formatLifecycleSummary(row, nowMs))
        } else {
          result.set(rawKey, null)
        }
      }
      return result
    }

    for (const { rawKey, canonical } of missing) {
      const fromDb = repo.getActiveBySlot(canonical)
      if (fromDb && !isUnflushedEndedLifecycle(fromDb.lifecycle_id)) {
        result.set(rawKey, formatLifecycleSummary(fromDb, nowMs))
      } else {
        result.set(rawKey, null)
      }
    }
    return result
  }

  function getActiveLifecycleMap(nowMs = Date.now()) {
    const map = new Map()
    for (const [slotId, row] of activeBySlot.entries()) {
      map.set(slotId, formatLifecycleSummary(row, nowMs))
    }
    return map
  }

  function getSlotLifecycleDetail(slotId, { historyLimit = 50, nowMs = Date.now() } = {}) {
    const canonical = resolveCanonicalSlotId(slotId)
    if (!canonical) {
      return { credential_lifecycle: null, credential_aggregate: null, credential_history: [] }
    }
    const activeRow = activeBySlot.get(canonical) || repo.getActiveBySlot(canonical)
    const credential_lifecycle = formatLifecycleSummary(activeRow, nowMs)
    const dbHistory = repo.listBySlot(canonical, { includeActive: false, limit: historyLimit })
    const historyById = new Map(dbHistory.map((r) => [r.lifecycle_id, overlayRowWithLive(r)]))
    // Include any recently ended lifecycles not yet flushed to DB.
    for (const row of pendingStructural.values()) {
      if (row.slot_id === canonical && row.status !== 'active') {
        historyById.set(row.lifecycle_id, row)
      }
    }
    const credential_history = [...historyById.values()]
      .sort((a, b) => (a.loaded_at < b.loaded_at ? 1 : a.loaded_at > b.loaded_at ? -1 : 0))
      .slice(0, historyLimit)
      .map((r) => formatLifecycleSummary(r, nowMs))

    const aggKey = activeRow?.credential_key || credential_history[0]?.credential_key || null
    const dbAgg = aggKey ? repo.aggregateByCredentialKey(aggKey) : null
    const credential_aggregate = aggKey ? overlayAggregateWithPending(aggKey, dbAgg, nowMs) : null

    return { credential_lifecycle, credential_aggregate, credential_history }
  }

  async function getSlotLifecycleDetailAsync(slotId, { historyLimit = 50, nowMs = Date.now() } = {}) {
    if (!resolvedPgPool) {
      return getSlotLifecycleDetail(slotId, { historyLimit, nowMs })
    }
    const canonical = resolveCanonicalSlotId(slotId)
    if (!canonical) {
      return { credential_lifecycle: null, credential_aggregate: null, credential_history: [] }
    }
    const activeRow = activeBySlot.get(canonical) || null
    const credential_lifecycle = formatLifecycleSummary(activeRow, nowMs)
    const dbHistory = await listSlotCredentialLifecyclesPgAsync(resolvedPgPool, canonical, {
      includeActive: false,
      limit: historyLimit,
    })
    const historyById = new Map(dbHistory.map((r) => [r.lifecycle_id, overlayRowWithLive(r)]))
    for (const row of pendingStructural.values()) {
      if (row.slot_id === canonical && row.status !== 'active') {
        historyById.set(row.lifecycle_id, row)
      }
    }
    const credential_history = [...historyById.values()]
      .sort((a, b) => (a.loaded_at < b.loaded_at ? 1 : a.loaded_at > b.loaded_at ? -1 : 0))
      .slice(0, historyLimit)
      .map((r) => formatLifecycleSummary(r, nowMs))

    const aggKey = activeRow?.credential_key || credential_history[0]?.credential_key || null
    const dbAgg = aggKey ? await aggregateCredentialKeyPgAsync(resolvedPgPool, aggKey) : null
    const credential_aggregate = aggKey ? overlayAggregateWithPending(aggKey, dbAgg, nowMs) : null

    return { credential_lifecycle, credential_aggregate, credential_history }
  }

  function listLifecycles(filters = {}, nowMs = Date.now()) {
    const dbRes = repo.queryLifecycles(filters)
    return overlayLifecyclesList(dbRes, filters, nowMs)
  }

  async function listLifecyclesAsync(filters = {}, nowMs = Date.now()) {
    if (!resolvedPgPool) return listLifecycles(filters, nowMs)
    const dbRes = await listCredentialLifecyclesPgAsync(resolvedPgPool, filters)
    return overlayLifecyclesList(dbRes, filters, nowMs)
  }

  function queryLifecyclesWithSummary(filters = {}, nowMs = Date.now()) {
    const dbRes = repo.queryLifecycles(filters)
    const dbSummary = repo.summarizeLifecycles(filters)
    const listed = overlayLifecyclesList(dbRes, filters, nowMs)
    const summary = overlaySummaryWithPending(dbSummary, filters, nowMs)
    return { ...listed, summary }
  }

  async function queryLifecyclesWithSummaryAsync(filters = {}, nowMs = Date.now()) {
    if (!resolvedPgPool) return queryLifecyclesWithSummary(filters, nowMs)
    const [dbRes, dbSummary] = await Promise.all([
      listCredentialLifecyclesPgAsync(resolvedPgPool, filters),
      summarizeCredentialLifecyclesPgAsync(resolvedPgPool, filters),
    ])
    const listed = overlayLifecyclesList(dbRes, filters, nowMs)
    const summary = overlaySummaryWithPending(dbSummary, filters, nowMs)
    return { ...listed, summary }
  }

  function queryEvents(filters = {}) {
    const dbRes = repo.queryEvents(filters)
    return overlayEventsWithPending(dbRes, filters)
  }

  async function queryEventsAsync(filters = {}) {
    if (!resolvedPgPool) return queryEvents(filters)
    const dbRes = await queryCredentialLifecycleEventsPgAsync(resolvedPgPool, filters)
    return overlayEventsWithPending(dbRes, filters)
  }

  if (Number.isFinite(flushIntervalMs) && flushIntervalMs > 0) {
    timer = setInterval(
      () => {
        if (stopped) return
        flush({ background: true }).catch((err) => {
          console.warn('[credential-lifecycle-tracker] flush failed:', err?.message || err)
        })
      },
      Math.max(250, Math.floor(flushIntervalMs)),
    )
    timer.unref?.()
  }

  async function stop() {
    stopped = true
    if (timer) {
      clearInterval(timer)
      timer = null
    }
    return flush({ background: false })
  }

  return {
    repo,
    hydrateAsync,
    onCredentialLoaded,
    onCredentialStateChange,
    onCredentialRefresh,
    onCredentialEnded,
    addEndedListener,
    setEndedListener,
    onGeminiMigrated,
    recordEvent,
    recordRequest,
    recordAttemptError,
    backfillExistingSlots,
    getSlotLifecycleSummary,
    prefetchSlotLifecycleSummariesAsync,
    getSlotLifecycleDetail,
    getSlotLifecycleDetailAsync,
    getActiveLifecycleMap,
    listLifecycles,
    listLifecyclesAsync,
    queryLifecyclesWithSummary,
    queryLifecyclesWithSummaryAsync,
    queryEvents,
    queryEventsAsync,
    flush: () => flush({ background: false }),
    stop,
    pendingCounts: () => ({
      activeSlots: activeBySlot.size,
      pendingStructural: pendingStructural.size,
      pendingDeltas: pendingDeltas.size,
      pendingEvents: pendingEvents.length,
    }),
  }
}
