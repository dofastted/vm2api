/**
 * Credential Full-Lifecycle Statistics Tracker (`credential_lifecycles`).
 *
 * Tracks every credential across Anthropic (Claude), OpenAI (Codex), and Gemini
 * starting from its first "normal loading" timestamp (`loaded_at`) until swap,
 * revocation, unload, disable, migration, or slot deletion.
 *
 * Hot-path performance & PG18 design:
 * - Zero main-thread DB I/O per request: `recordRequest()` and `recordAttemptError()`
 *   update the in-memory `activeBySlot` snapshot and accumulate into `pendingDeltas`.
 * - Periodic flushes (`flushIntervalMs = 2500`) persist structural rows and additive
 *   deltas asynchronously:
 *     - PostgreSQL 18: fixed-parameter `UNNEST` batches on `pgPool` (`0 Atomics.wait`).
 *     - SQLite: write-behind queue (`enqueueWrite`) on periodic ticks, direct
 *       transaction on explicit `flush()` / `stop()`.
 * - All raw tokens/API keys passed to `deriveCredentialKey()` are one-way hashed
 *   (SHA-256 16-hex) and NEVER stored in memory or DB.
 */
import crypto from 'node:crypto'
import { getDb, getPgPool, isDbOpen, withTransaction } from '../db/database.mjs'
import {
  CredentialLifecyclesRepo,
  aggregateCredentialKeyPgAsync,
  applyCredentialLifecycleDeltasPgAsync,
  listActiveCredentialLifecyclesPgAsync,
  listCredentialLifecyclesPgAsync,
  listSlotCredentialLifecyclesPgAsync,
  upsertCredentialLifecyclesBatchPgAsync,
} from '../db/repos/credential-lifecycles-repo.mjs'
import { enqueueWrite, writeBehindArmed } from '../db/write-behind.mjs'
import { canonicalSlotId, normalizeSlotProvider, rawIdFromSlotId } from '../vm/slot-code.mjs'

const TERMINAL_STATUSES = new Set(['swapped', 'revoked', 'unloaded', 'disabled', 'deleted', 'migrated'])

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
    status: cleanStr(row.status) || 'active',
    loaded_at: String(row.loaded_at),
    first_used_at: cleanStr(row.first_used_at),
    last_used_at: cleanStr(row.last_used_at),
    ended_at: cleanStr(row.ended_at),
    end_reason: cleanStr(row.end_reason),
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
    if (unsched === 'oauth_revoked' || unsched === 'no_credential') return false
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

/**
 * Create the non-blocking Credential Lifecycle Tracker.
 *
 * @param {{
 *   db?: object,
 *   pgPool?: import('pg').Pool|null,
 *   slotRegistry?: object|null,
 *   flushIntervalMs?: number,
 *   useWriteBehind?: boolean,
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

  let flushInFlight = null
  let timer = null
  let stopped = false
  /** Notified after a lifecycle ends (e.g. evidence pinning on revocation). Never throws into callers. */
  let endedListener = typeof onEnded === 'function' ? onEnded : null

  // Synchronous startup hydration for SQLite / PgSyncDb (when not using async PG pool).
  if (!resolvedPgPool) {
    try {
      for (const row of repo.listActive()) {
        if (!activeBySlot.has(row.slot_id)) {
          activeBySlot.set(row.slot_id, row)
        }
      }
    } catch {}
  }

  async function hydrateAsync() {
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
      const gem = canonicalSlotId(raw, 'gemini')
      if (activeBySlot.has(gem)) return gem
      return gem
    }
    return raw
  }

  function lookupSlotCode(slotId, explicitCode = null) {
    const explicit = cleanStr(explicitCode)
    if (explicit) return explicit
    if (!slotRegistry) return null
    const ident = slotRegistry.resolveSlotIdentity?.(slotId) || slotRegistry.getBySlotId?.(slotId) || null
    return cleanStr(ident?.slot_code)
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

  function onCredentialLoaded({
    slotId,
    rawId = null,
    provider,
    credentialKey,
    authMethod = 'oauth',
    externalAccountId = null,
    email = null,
    loadedAt = new Date().toISOString(),
    state = 'ok',
    isHealthy = true,
    slotCode = null,
  } = {}) {
    const p = normalizeSlotProvider(provider)
    const key = cleanStr(credentialKey)
    const canonical = canonicalSlotId(slotId || rawId, p)
    if (!p || !key || !canonical) return null

    const loadedIso = toIso(loadedAt)
    const resolvedCode = lookupSlotCode(canonical, slotCode)
    const cleanEmail = cleanStr(email)
    const cleanExtId = cleanStr(externalAccountId)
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
      if (resolvedCode && resolvedCode !== existing.slot_code) {
        existing.slot_code = resolvedCode
        changed = true
      }
      if (cleanEmail && cleanEmail !== existing.email) {
        existing.email = cleanEmail
        changed = true
      }
      if (cleanExtId && cleanExtId !== existing.external_account_id) {
        existing.external_account_id = cleanExtId
        changed = true
      }
      if (cleanMethod && cleanMethod !== existing.auth_method) {
        existing.auth_method = cleanMethod
        changed = true
      }
      if (cleanState && cleanState !== existing.last_state) {
        existing.last_state = cleanState
        changed = true
      }
      if (isHealthy && !existing.active_since) {
        existing.active_since = loadedIso
        changed = true
      }
      if (changed) {
        existing.updated_at = loadedIso
        markStructuralDirty(existing)
      }
      return formatLifecycleSummary(existing, parseMs(loadedIso) ?? Date.now())
    }

    if (existing) {
      settleActiveWindow(existing, loadedIso)
      existing.status = 'swapped'
      existing.ended_at = loadedIso
      existing.end_reason = 'account_swapped'
      existing.last_state = 'swapped'
      existing.updated_at = loadedIso
      markStructuralDirty(existing)
      activeBySlot.delete(canonical)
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
      status: 'active',
      loaded_at: loadedIso,
      first_used_at: null,
      last_used_at: null,
      ended_at: null,
      end_reason: null,
      active_since: isHealthy ? loadedIso : null,
      active_ms: 0,
      last_state: cleanState,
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
    return formatLifecycleSummary(row, parseMs(loadedIso) ?? Date.now())
  }

  function onCredentialStateChange({
    slotId,
    provider = null,
    isHealthy,
    state = null,
    at = new Date().toISOString(),
  } = {}) {
    const canonical = resolveCanonicalSlotId(slotId, provider)
    if (!canonical) return null
    const row = activeBySlot.get(canonical)
    if (!row) return null
    const atIso = toIso(at)
    const nextState = cleanStr(state)

    if (isHealthy) {
      if (!row.active_since) {
        row.active_since = atIso
      }
      if (nextState) row.last_state = nextState
    } else {
      settleActiveWindow(row, atIso)
      if (nextState) row.last_state = nextState
    }

    row.updated_at = atIso
    markStructuralDirty(row)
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
    at = new Date().toISOString(),
  } = {}) {
    const canonical = resolveCanonicalSlotId(slotId, provider)
    if (!canonical) return null
    const row = activeBySlot.get(canonical)
    if (!row) return null
    const atIso = toIso(at)
    const normalizedStatus = TERMINAL_STATUSES.has(String(status || '').toLowerCase())
      ? String(status).toLowerCase()
      : 'unloaded'

    settleActiveWindow(row, atIso)
    row.status = normalizedStatus
    row.ended_at = atIso
    row.end_reason = cleanStr(reason) || normalizedStatus
    row.last_state = normalizedStatus
    row.updated_at = atIso
    activeBySlot.delete(canonical)
    markStructuralDirty(row)
    if (endedListener) {
      try {
        endedListener({
          slotId: canonical,
          provider: row.provider,
          status: normalizedStatus,
          reason: row.end_reason,
          email: row.email || null,
          externalAccountId: row.external_account_id || null,
          loadedAt: row.loaded_at || null,
          at: atIso,
        })
      } catch {}
    }
    return formatLifecycleSummary(row, parseMs(atIso) ?? Date.now())
  }

  function setEndedListener(fn) {
    endedListener = typeof fn === 'function' ? fn : null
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
    at = new Date().toISOString(),
  } = {}) {
    const oldId = canonicalSlotId(oldSlotId || oldRawId, 'gemini')
    const newId = canonicalSlotId(newSlotId || newRawId, 'gemini')
    if (!newId) return null
    const atIso = toIso(at)
    const prev = oldId ? activeBySlot.get(oldId) : null
    const nextEmail = cleanStr(email)
    const nextKey =
      cleanStr(credentialKey) ||
      (nextEmail ? deriveCredentialKey({ provider: 'gemini', email: nextEmail, authMethod }) : null) ||
      prev?.credential_key ||
      null
    const resolvedCode = lookupSlotCode(newId, slotCode || prev?.slot_code)

    if (prev) {
      if (nextKey && prev.credential_key === nextKey) {
        if (oldId !== newId) {
          activeBySlot.delete(oldId)
          prev.slot_id = newId
          activeBySlot.set(newId, prev)
        }
        if (resolvedCode) prev.slot_code = resolvedCode
        if (nextEmail) prev.email = nextEmail
        if (cleanStr(externalAccountId)) prev.external_account_id = cleanStr(externalAccountId)
        if (cleanStr(authMethod)) prev.auth_method = cleanStr(authMethod)
        prev.updated_at = atIso
        markStructuralDirty(prev)
        return formatLifecycleSummary(prev, parseMs(atIso) ?? Date.now())
      }

      // Different credential loaded during Gemini re-import: close old and open new.
      onCredentialEnded({
        slotId: oldId,
        provider: 'gemini',
        status: 'migrated',
        reason: 'gemini_reimport_account_changed',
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
        loadedAt: tsIso,
        state: 'ok',
        isHealthy: true,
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
        loadedAt,
        state: isOpenAi ? 'normal' : 'ok',
        isHealthy: vm.schedulable !== false,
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
        loadedAt,
        state: 'authorized',
        isHealthy: env.schedulable !== false,
      })
      seeded += 1
    }

    return { seeded, skipped }
  }

  function snapshotPendingBatch() {
    if (!pendingStructural.size && !pendingDeltas.size) return null
    const rawStructural = [...pendingStructural.values()]
    const deltas = [...pendingDeltas.values()]
    const newIds = [...pendingStructural.keys()].filter((id) => unpersistedIds.has(id))
    const newIdSet = new Set(newIds)
    const deltasById = new Map(deltas.map((d) => [d.lifecycle_id, d]))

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
    for (const id of newIds) unpersistedIds.delete(id)
    return { rawStructural, structural: structuralForDb, deltas, newIds }
  }

  function restoreFailedBatch(batch) {
    if (!batch) return
    for (const id of batch.newIds || []) unpersistedIds.add(id)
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
  }

  async function flush({ background = false } = {}) {
    if (flushInFlight) {
      await flushInFlight
      if (!pendingStructural.size && !pendingDeltas.size) return { structural: 0, deltas: 0 }
    }
    const batch = snapshotPendingBatch()
    if (!batch) return { structural: 0, deltas: 0 }

    const run = async () => {
      try {
        if (resolvedPgPool) {
          if (batch.structural.length) {
            await upsertCredentialLifecyclesBatchPgAsync(resolvedPgPool, batch.structural)
          }
          if (batch.deltas.length) {
            await applyCredentialLifecycleDeltasPgAsync(resolvedPgPool, batch.deltas)
          }
        } else if (background && useWriteBehind && writeBehindArmed() && isDbOpen() && db === getDb()) {
          enqueueWrite(() => {
            if (batch.structural.length) repo.upsertStructuralBatch(batch.structural)
            if (batch.deltas.length) repo.applyDeltas(batch.deltas)
          })
        } else {
          withTransaction(db, () => {
            if (batch.structural.length) repo.upsertStructuralBatch(batch.structural)
            if (batch.deltas.length) repo.applyDeltas(batch.deltas)
          })
        }
        return { structural: batch.structural.length, deltas: batch.deltas.length }
      } catch (err) {
        restoreFailedBatch(batch)
        throw err
      }
    }

    flushInFlight = run()
    try {
      return await flushInFlight
    } finally {
      flushInFlight = null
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

  function getSlotLifecycleSummary(slotId, nowMs = Date.now()) {
    const canonical = resolveCanonicalSlotId(slotId)
    if (!canonical) return null
    const active = activeBySlot.get(canonical)
    if (active) return formatLifecycleSummary(active, nowMs)
    if (!resolvedPgPool) {
      const fromDb = repo.getActiveBySlot(canonical)
      if (fromDb) return formatLifecycleSummary(fromDb, nowMs)
    }
    return null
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
    const res = repo.list(filters)
    return {
      items: res.items.map((r) => formatLifecycleSummary(overlayRowWithLive(r), nowMs)),
      total: res.total,
    }
  }

  async function listLifecyclesAsync(filters = {}, nowMs = Date.now()) {
    if (!resolvedPgPool) return listLifecycles(filters, nowMs)
    const res = await listCredentialLifecyclesPgAsync(resolvedPgPool, filters)
    return {
      items: res.items.map((r) => formatLifecycleSummary(overlayRowWithLive(r), nowMs)),
      total: res.total,
    }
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
    setEndedListener,
    onGeminiMigrated,
    recordRequest,
    recordAttemptError,
    backfillExistingSlots,
    getSlotLifecycleSummary,
    getSlotLifecycleDetail,
    getSlotLifecycleDetailAsync,
    getActiveLifecycleMap,
    listLifecycles,
    listLifecyclesAsync,
    flush: () => flush({ background: false }),
    stop,
    pendingCounts: () => ({
      activeSlots: activeBySlot.size,
      pendingStructural: pendingStructural.size,
      pendingDeltas: pendingDeltas.size,
    }),
  }
}
