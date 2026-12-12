/**
 * Unified dead-account delayed auto-stop coordinator (`dead_slot_reap`).
 *
 * When a slot's account hits a confirmed official terminal death error
 * (Anthropic / Codex / Gemini), it is immediately unscheduled and armed with a
 * persisted `auto_stop` countdown (default 3600s). If the operator does not
 * recover or re-import a healthy account before `due_at`, the leader-only
 * reaper safely drains and stops the slot (Docker / KVM / remote node /
 * macOS native / host Codex / Gemini host `disable`) without letting
 * `kernelWatchdog` or any self-healing loop revive it.
 *
 * Persistence SSOT (SQLite + PG18 compatible, zero schema migrations):
 * - Anthropic / Codex: `vm.auto_stop` in `vms/<id>.json` (mirrored to `vms.vm_json`
 *   by `vm-db-sync.mjs`).
 * - Gemini: `auto_stop` in `gemini_slot_prefs` (`settings` table).
 */
import { randomUUID } from 'node:crypto'
import path from 'node:path'
import { callGeminiHostOp } from '../gemini/host-client.mjs'
import { deriveScheduleFields, migrateScheduleRecord } from '../pool/schedule-state.mjs'
import { normalizeVmKind } from './vm-kind.mjs'
import { atomicWriteJson, listVmRecordFiles, readJsonCached, withVmLock as defaultWithVmLock } from './vm-file.mjs'

const VALID_PROVIDERS = new Set(['anthropic', 'openai', 'gemini'])

function normalizeSlotProvider(input) {
  if (input && typeof input === 'object') {
    const raw = String(input.provider || input.platform || input.family || input.kind || '')
      .trim()
      .toLowerCase()
    if (raw === 'gemini' || raw === 'google' || raw === 'antigravity') return 'gemini'
    if (String(input.id || '').startsWith('gemini-') || String(input.id || '').startsWith('gemini:')) return 'gemini'
    return normalizeVmKind(input).platform
  }
  const s = String(input || '')
    .trim()
    .toLowerCase()
  if (VALID_PROVIDERS.has(s)) return s
  if (s === 'claude') return 'anthropic'
  if (s === 'codex' || s === 'chatgpt' || s === 'gpt') return 'openai'
  if (s === 'google' || s === 'antigravity') return 'gemini'
  return ''
}

function canonicalSlotId(rawId, provider) {
  const s = String(rawId || '').trim()
  if (!s) return ''
  if (normalizeSlotProvider(provider) === 'gemini') {
    return s.startsWith('gemini:') ? s : `gemini:${s}`
  }
  return s
}

async function lazyStopSlot(vm, opts) {
  const mod = await import('./slot-runtime.mjs')
  return mod.stopSlot(vm, opts)
}

async function lazyWaitForSlotDrain(poolScheduler, ids, opts) {
  const mod = await import('./vm-registry.mjs')
  return mod.waitForSlotDrain(poolScheduler, ids, opts)
}

export const DEFAULT_DEAD_SLOT_REAP_CONFIG = Object.freeze({
  enabled: true,
  delay_sec: 3600,
  scan_interval_sec: 30,
})

export const DEAD_SLOT_RETRY_BACKOFF_SEC = Object.freeze([60, 300, 900, 1800])

const AUTO_STOP_STATES = new Set(['pending', 'completed', 'cancelled'])
const REASON_CODE_RE = /^[a-z0-9][a-z0-9._-]{0,63}$/
const HARD_DOWN_VM_STATUSES = new Set(['stopped', 'dead', 'error', 'disabled'])

/**
 * Confirmed official terminal death reasons per provider (A2 contract).
 * Strictly excludes transient/recoverable faults:
 *   account_verification, VALIDATION_REQUIRED, location_unsupported,
 *   429 / quota_exhausted*, 502 / bridge_disconnected, transient refresh errors,
 *   bare/single 401, generic unconfirmed ineligible.
 */
export const TERMINAL_DEATH_REASONS = Object.freeze({
  anthropic: Object.freeze(
    new Set(['oauth_revoked', 'oauth_invalid_grant', 'organization_disabled', 'oauth_no_refresh']),
  ),
  openai: Object.freeze(new Set(['oauth_revoked', 'organization_disabled'])),
  gemini: Object.freeze(new Set(['reauth_required', 'account_suspended', 'account_tos_disabled', 'permanent_ban'])),
})

const BANNED_REASONS = new Set([
  'organization_disabled',
  'account_disabled',
  'account_banned',
  'account_suspended',
  'account_tos_disabled',
  'permanent_ban',
  'gemini_account_suspended',
  'tos_violation',
  'account_deactivated',
  'workspace_deactivated',
])

const EXCLUDED_NON_TERMINAL_REASONS = new Set([
  'account_verification',
  'account_verification_required',
  'verification_required',
  'validation_required',
  'gemini_account_verification_required',
  'location_unsupported',
  'gemini_location_unsupported',
  'unsupported_region',
  'ineligible',
  'account_ineligible',
  'gemini_account_ineligible',
  'quota_exhausted',
  'quota_exhausted_paused',
  'quota_exhausted_cooldown',
  'account_quota_exhausted',
  'gemini_quota_exhausted',
  'rate_limited',
  'upstream_502',
  'proxy_502',
  'bridge_disconnected',
  'proxy_transport_failure',
  'proxy_or_edge_forbidden',
  'credential_refresh_failed',
  'refresh_rejected',
  'refresh_empty',
  'worker_upgrade_required',
  'oauth_refresh_required',
  'oauth_unconfirmed',
  'authentication_failed_after_refresh',
  'gemini_auth_failed',
  'gemini_oauth_required',
  'permission_denied',
  'no_credential',
  'oauth_cleared',
])

function cleanStr(val, maxLen = 128) {
  if (val == null) return null
  const s = String(val).trim()
  return s ? s.slice(0, maxLen) : null
}

function cleanDetail(val) {
  if (val == null) return null
  const raw =
    typeof val === 'string'
      ? val
      : typeof val === 'object'
        ? val.message || val.detail || val.error || val.description || val.code || ''
        : String(val)
  const s = String(raw || '').trim()
  return s ? s.slice(0, 300) : null
}

function toIsoOrNull(val) {
  if (typeof val === 'string' && val.trim()) {
    const ms = Date.parse(val.trim())
    if (Number.isFinite(ms)) return new Date(ms).toISOString()
  }
  if (typeof val === 'number' && Number.isFinite(val) && val > 0) {
    return new Date(Math.floor(val)).toISOString()
  }
  return null
}

function asBool(value, fallback) {
  if (value == null) return fallback
  if (typeof value === 'boolean') return value
  const s = String(value).trim().toLowerCase()
  if (s === 'true' || s === '1' || s === 'yes' || s === 'on') return true
  if (s === 'false' || s === '0' || s === 'no' || s === 'off') return false
  return fallback
}

function clampSeconds(value, min, max, fallback) {
  const n = Number(value)
  if (!Number.isFinite(n) || n <= 0) return fallback
  const clamped = Math.min(max, Math.max(min, n))
  return clamped >= 1 ? Math.round(clamped) : clamped
}

/**
 * Normalize `routing.dead_slot_reap` config.
 * Supports sub-second positive floats (down to 0.01s) so real-clock tests can
 * exercise the full schedule -> wait -> reap lifecycle without fake timers.
 */
export function normalizeDeadSlotReapConfig(raw = {}) {
  const src = raw && typeof raw === 'object' ? raw : {}
  return {
    enabled: asBool(src.enabled, DEFAULT_DEAD_SLOT_REAP_CONFIG.enabled),
    delay_sec: clampSeconds(src.delay_sec, 0.01, 30 * 86_400, DEFAULT_DEAD_SLOT_REAP_CONFIG.delay_sec),
    scan_interval_sec: clampSeconds(src.scan_interval_sec, 0.01, 3600, DEFAULT_DEAD_SLOT_REAP_CONFIG.scan_interval_sec),
  }
}

/**
 * Normalize raw provider error/unschedulable reasons into canonical death codes.
 * Note: `invalid_grant` on OpenAI/Codex is a rotation race, NOT grant death, so
 * it is intentionally NOT mapped to `oauth_revoked` for `openai`.
 */
export function normalizeDeathReason(provider, reason) {
  const p = normalizeSlotProvider(provider)
  const raw = String(reason || '')
    .trim()
    .toLowerCase()
  if (!raw || EXCLUDED_NON_TERMINAL_REASONS.has(raw)) return ''

  if (p === 'anthropic') {
    if (raw === 'oauth_revoked' || raw === 'token_revoked') return 'oauth_revoked'
    if (
      raw === 'oauth_invalid_grant' ||
      raw === 'invalid_grant' ||
      raw === 'invalid_refresh_token' ||
      raw === 'refresh_token_missing'
    ) {
      return 'oauth_invalid_grant'
    }
    if (raw === 'organization_disabled' || raw === 'account_deactivated' || raw === 'workspace_deactivated') {
      return 'organization_disabled'
    }
    if (raw === 'oauth_no_refresh') return 'oauth_no_refresh'
    return raw
  }

  if (p === 'openai') {
    if (raw === 'oauth_revoked' || raw === 'token_revoked') return 'oauth_revoked'
    if (raw === 'organization_disabled' || raw === 'account_deactivated' || raw === 'workspace_deactivated') {
      return 'organization_disabled'
    }
    return raw
  }

  if (p === 'gemini') {
    if (raw === 'reauth_required') return 'reauth_required'
    if (raw === 'account_suspended' || raw === 'gemini_account_suspended') return 'account_suspended'
    if (raw === 'account_tos_disabled' || raw === 'tos_violation') return 'account_tos_disabled'
    if (raw === 'permanent_ban') return 'permanent_ban'
    return raw
  }

  return raw
}

/**
 * True ONLY for confirmed official terminal account death reasons under the A2 contract.
 */
export function isTerminalAccountDeathReason(provider, reason) {
  const p = normalizeSlotProvider(provider)
  if (!p || !TERMINAL_DEATH_REASONS[p]) return false
  const normalized = normalizeDeathReason(p, reason)
  if (!normalized) return false
  return TERMINAL_DEATH_REASONS[p].has(normalized)
}

/**
 * Distinguish official ban/suspension/org-disable (`banned`) from OAuth grant revocation (`revoked`).
 */
export function isAccountBannedReason(reason) {
  const raw = String(reason || '')
    .trim()
    .toLowerCase()
  if (!raw) return false
  return BANNED_REASONS.has(raw)
}

/**
 * Map a terminal death reason to the credential lifecycle end status (`'banned' | 'revoked' | null`).
 */
export function deathLifecycleStatusOf(provider, reason) {
  if (!isTerminalAccountDeathReason(provider, reason)) return null
  const normalized = normalizeDeathReason(provider, reason)
  return isAccountBannedReason(normalized) ? 'banned' : 'revoked'
}

/**
 * Validate and sanitize a persisted `auto_stop` record (safe for both `vm.json` and `gemini_slot_prefs`).
 */
export function sanitizeAutoStop(raw) {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null
  const state = typeof raw.state === 'string' ? raw.state.trim().toLowerCase() : ''
  if (!AUTO_STOP_STATES.has(state)) return null
  const reason = typeof raw.reason === 'string' ? raw.reason.trim().toLowerCase() : ''
  if (!REASON_CODE_RE.test(reason)) return null
  const detectedAt = toIsoOrNull(raw.detected_at)
  const dueAt = toIsoOrNull(raw.due_at)
  if (!detectedAt || !dueAt) return null

  const out = {
    state,
    reason,
    detected_at: detectedAt,
    due_at: dueAt,
    delay_sec: clampSeconds(raw.delay_sec, 0.01, 30 * 86_400, DEFAULT_DEAD_SLOT_REAP_CONFIG.delay_sec),
    attempts: Number.isSafeInteger(raw.attempts) && raw.attempts >= 0 ? raw.attempts : 0,
    last_attempt_at: toIsoOrNull(raw.last_attempt_at),
    last_error: cleanDetail(raw.last_error),
    stopped_at: toIsoOrNull(raw.stopped_at),
    cancelled_at: toIsoOrNull(raw.cancelled_at),
  }
  const detail = cleanDetail(raw.detail)
  if (detail) out.detail = detail
  const unschedAt = toIsoOrNull(raw.unschedulable_at)
  if (unschedAt) out.unschedulable_at = unschedAt
  const cancelledBy = cleanStr(raw.cancelled_by, 64)
  if (cancelledBy) out.cancelled_by = cancelledBy
  const cancelReason = cleanStr(raw.cancel_reason, 64)
  if (cancelReason) out.cancel_reason = cancelReason
  return out
}

/**
 * Arm a pending auto-stop countdown.
 * Idempotent & non-extending: if an active `pending` countdown already exists,
 * its original `detected_at` and `due_at` are preserved unchanged so repeated
 * failures cannot push the 1-hour deadline out indefinitely.
 */
export function applyAutoStopPending(
  existingAutoStop,
  {
    reason,
    detail = null,
    detectedAt = null,
    delaySec = DEFAULT_DEAD_SLOT_REAP_CONFIG.delay_sec,
    unschedulableAt = null,
    force = false,
    now = Date.now(),
  } = {},
) {
  const existing = sanitizeAutoStop(existingAutoStop)
  if (!force && existing?.state === 'pending') {
    return { ...existing }
  }
  const cleanUnschedAt = toIsoOrNull(unschedulableAt)
  if (
    !force &&
    existing?.state === 'cancelled' &&
    existing.cancel_reason === 'operator_cancel' &&
    cleanUnschedAt &&
    existing.unschedulable_at === cleanUnschedAt
  ) {
    return { ...existing }
  }

  const normalizedReason = String(reason || '')
    .trim()
    .toLowerCase()
  if (!REASON_CODE_RE.test(normalizedReason)) {
    throw new Error(`invalid auto_stop reason: ${reason}`)
  }
  const safeDelaySec = clampSeconds(delaySec, 0.01, 30 * 86_400, DEFAULT_DEAD_SLOT_REAP_CONFIG.delay_sec)
  const detectedIso = toIsoOrNull(detectedAt) || new Date(now).toISOString()
  const detectedMs = Date.parse(detectedIso)
  const dueIso = new Date(detectedMs + Math.round(safeDelaySec * 1000)).toISOString()
  const cleanMsg = cleanDetail(detail)

  return {
    state: 'pending',
    reason: normalizedReason,
    ...(cleanMsg ? { detail: cleanMsg } : {}),
    detected_at: detectedIso,
    due_at: dueIso,
    delay_sec: safeDelaySec,
    ...(cleanUnschedAt ? { unschedulable_at: cleanUnschedAt } : {}),
    attempts: 0,
    last_attempt_at: null,
    last_error: null,
    stopped_at: null,
    cancelled_at: null,
  }
}

/**
 * Transition a `pending` auto_stop record into `cancelled`.
 * Returns `null` if `existingAutoStop` is not currently `pending`.
 */
export function buildAutoStopCancelled(
  existingAutoStop,
  { actor = 'operator', reason = 'operator_cancel', now = Date.now() } = {},
) {
  const existing = sanitizeAutoStop(existingAutoStop)
  if (!existing || existing.state !== 'pending') return null
  const cancelledAt = new Date(now).toISOString()
  return {
    ...existing,
    state: 'cancelled',
    cancelled_at: cancelledAt,
    cancelled_by: cleanStr(actor, 64) || 'operator',
    cancel_reason: cleanStr(reason, 64) || 'operator_cancel',
  }
}

/**
 * Remove a `pending` auto_stop from a mutable VM or Gemini slot pref record.
 * Returns `true` if a pending entry was cleared.
 */
export function clearPendingAutoStop(record) {
  if (!record || typeof record !== 'object') return false
  if (record.auto_stop?.state !== 'pending') return false
  delete record.auto_stop
  return true
}

/**
 * Remove any `auto_stop` field from a mutable record (used on full recovery / re-import).
 */
export function clearAutoStop(record) {
  if (!record || typeof record !== 'object' || !record.auto_stop) return false
  delete record.auto_stop
  return true
}

/**
 * Project a persisted `auto_stop` record into the unified panel view contract
 * shared by `summarizeVm` and Gemini `toEnvView`.
 */
export function summarizeAutoStop(autoStop, nowMs = Date.now()) {
  const clean = sanitizeAutoStop(autoStop)
  if (!clean) return null
  let remainingSec = null
  if (clean.state === 'pending') {
    const dueMs = Date.parse(clean.due_at)
    remainingSec = Number.isFinite(dueMs) ? Math.max(0, Math.ceil((dueMs - nowMs) / 1000)) : 0
  }
  return {
    state: clean.state,
    reason: clean.reason,
    detected_at: clean.detected_at,
    due_at: clean.due_at,
    remaining_sec: remainingSec,
    stopped_at: clean.stopped_at ?? null,
    cancelled_at: clean.cancelled_at ?? null,
    attempts: clean.attempts ?? 0,
    last_error: clean.last_error ?? null,
  }
}

function retryBackoffMsFor(attempts, backoffSec = DEAD_SLOT_RETRY_BACKOFF_SEC) {
  if (!Number.isFinite(attempts) || attempts <= 0) return 0
  const list = Array.isArray(backoffSec) && backoffSec.length ? backoffSec : DEAD_SLOT_RETRY_BACKOFF_SEC
  const idx = Math.min(list.length - 1, Math.max(0, Math.floor(attempts) - 1))
  const sec = Number(list[idx])
  return Number.isFinite(sec) && sec > 0 ? sec * 1000 : 0
}

function inRetryBackoff(autoStop, nowMs, backoffSec) {
  if (!autoStop || !(autoStop.attempts > 0) || !autoStop.last_attempt_at) return false
  const lastMs = Date.parse(autoStop.last_attempt_at)
  if (!Number.isFinite(lastMs)) return false
  return nowMs < lastMs + retryBackoffMsFor(autoStop.attempts, backoffSec)
}

function mapPool(items, concurrency, fn) {
  if (!items.length) return Promise.resolve([])
  const out = new Array(items.length)
  let cursor = 0
  const workers = Math.max(1, Math.min(Number(concurrency) || 1, items.length))
  async function work() {
    while (cursor < items.length) {
      const idx = cursor++
      out[idx] = await fn(items[idx], idx)
    }
  }
  return Promise.all(Array.from({ length: workers }, () => work())).then(() => out)
}

function defaultListVmsFromProject(projectRoot, readVmFn) {
  if (!projectRoot) return []
  const dir = path.join(projectRoot, 'vms')
  const out = []
  for (const name of listVmRecordFiles(dir)) {
    const file = path.join(dir, name)
    try {
      const vm = readVmFn(file)
      if (vm?.id) out.push(vm)
    } catch {}
  }
  return out
}

function vmEmailOf(vm) {
  return cleanStr(vm?.codex?.email || vm?.claude?.email || vm?.email, 254)
}

/**
 * Create the leader-only Dead Slot Reaper coordinator.
 * All external I/O dependencies carry safe production defaults so un-injected
 * production wiring never throws on missing callbacks.
 */
export function createDeadSlotReaper({
  projectRoot = null,
  getConfig = null,
  config: initialConfig = null,
  listVms = null,
  readVm = null,
  writeVm = null,
  withVmLock = null,
  stopSlot = null,
  kernelWatchdog = null,
  poolScheduler = null,
  waitForSlotDrain = null,
  pushSchedulerTelemetry = null,
  slotPrefs = null,
  callGeminiHost = null,
  geminiInflightOf = null,
  releaseGeminiSeat = null,
  getGeminiOwner = null,
  syncSchedulerConfig = null,
  onLifecycleEvent = null,
  /** The lifecycle breaker (docs/slot-lifecycle-design.zh.md §10-11) pauses automatic stops. */
  paused = () => false,
  concurrency = 2,
  drainTimeoutMs = 15_000,
  retryBackoffSec = DEAD_SLOT_RETRY_BACKOFF_SEC,
  logger = console,
  now = () => Date.now(),
} = {}) {
  let staticConfig = normalizeDeadSlotReapConfig(initialConfig || {})
  let timer = null
  let running = false
  let inflight = null

  const resolveConfig = () => {
    const raw = typeof getConfig === 'function' ? getConfig() : staticConfig
    return normalizeDeadSlotReapConfig(raw || staticConfig)
  }

  const readVmFn = typeof readVm === 'function' ? readVm : (vmPath) => readJsonCached(vmPath)
  const writeVmFn =
    typeof writeVm === 'function' ? writeVm : (vmPath, vm) => atomicWriteJson(vmPath, vm, { mode: 0o600 })
  const listVmsFn = typeof listVms === 'function' ? listVms : () => defaultListVmsFromProject(projectRoot, readVmFn)
  const lockFn = typeof withVmLock === 'function' ? withVmLock : defaultWithVmLock
  const stopSlotFn = typeof stopSlot === 'function' ? stopSlot : lazyStopSlot
  const drainFn =
    typeof waitForSlotDrain === 'function'
      ? waitForSlotDrain
      : poolScheduler
        ? lazyWaitForSlotDrain
        : async () => ({ ok: true, inflight: 0 })
  const geminiHostFn =
    typeof callGeminiHost === 'function'
      ? callGeminiHost
      : (operation, payload, options) => callGeminiHostOp(operation, payload, options)
  const geminiInflightFn = typeof geminiInflightOf === 'function' ? geminiInflightOf : () => 0

  const vmPathFor = (id, explicitPath = null) => {
    if (explicitPath) return explicitPath
    if (projectRoot && id) return path.join(projectRoot, 'vms', `${id}.json`)
    return id ? `${id}.json` : null
  }

  function emitEvent(ev) {
    if (typeof onLifecycleEvent !== 'function') return
    try {
      onLifecycleEvent(ev)
    } catch (err) {
      logger?.warn?.(`[dead-slot-reaper] lifecycle event callback failed: ${err?.message || err}`)
    }
  }

  function scheduleVmAutoStop({
    vm = null,
    vmPath = null,
    slotId = null,
    provider = null,
    reason,
    detail = null,
    detectedAt = null,
    actor = 'system',
    force = false,
  } = {}) {
    const cfg = resolveConfig()
    if (!cfg.enabled) return { ok: false, skipped: true, reason: 'disabled' }

    const id = cleanStr(slotId || vm?.id, 128)
    const resolvedPath = vmPathFor(id, vmPath)
    let target = vm
    if (!target && resolvedPath) {
      try {
        target = readVmFn(resolvedPath)
      } catch {
        target = null
      }
    }
    if (!target || typeof target !== 'object') {
      return { ok: false, skipped: true, reason: 'vm_not_found' }
    }
    const effectiveId = id || cleanStr(target.id, 128)
    if (!effectiveId) return { ok: false, skipped: true, reason: 'vm_not_found' }

    const resolvedProvider = normalizeSlotProvider(provider || target) || 'anthropic'
    const normalizedReason = normalizeDeathReason(resolvedProvider, reason)
    if (!isTerminalAccountDeathReason(resolvedProvider, normalizedReason)) {
      return { ok: false, skipped: true, reason: 'non_terminal_reason' }
    }
    if (HARD_DOWN_VM_STATUSES.has(String(target.status || '').toLowerCase())) {
      return { ok: false, skipped: true, reason: 'already_stopped' }
    }

    const existing = sanitizeAutoStop(target.auto_stop)
    const nextAutoStop = applyAutoStopPending(existing, {
      reason: normalizedReason,
      detail,
      detectedAt,
      delaySec: cfg.delay_sec,
      unschedulableAt: target.unschedulable?.at || null,
      force,
      now: now(),
    })

    // Preserved existing pending countdown or explicit operator cancellation for the same incident.
    const unchanged =
      nextAutoStop.state !== 'pending' ||
      (existing?.state === 'pending' &&
        existing.detected_at === nextAutoStop.detected_at &&
        existing.due_at === nextAutoStop.due_at)
    if (unchanged) {
      return { ok: true, scheduled: false, preserved: true, auto_stop: nextAutoStop }
    }

    target.auto_stop = nextAutoStop
    if (resolvedPath && (vmPath || projectRoot || typeof writeVm === 'function')) {
      writeVmFn(resolvedPath, target)
    }

    const slotCanonical = canonicalSlotId(effectiveId, resolvedProvider)
    emitEvent({
      slotId: slotCanonical,
      provider: resolvedProvider,
      slotCode: cleanStr(target.slot_code, 32),
      email: vmEmailOf(target),
      ownerUserId: cleanStr(target.owner_user_id, 128),
      eventType: 'auto_close_scheduled',
      reason: normalizedReason,
      detail: cleanDetail(detail),
      actor: cleanStr(actor, 64) || 'system',
      meta: {
        detected_at: nextAutoStop.detected_at,
        due_at: nextAutoStop.due_at,
        delay_sec: nextAutoStop.delay_sec,
      },
      idempotencyKey: `auto_close_scheduled:${slotCanonical}:${nextAutoStop.detected_at}:${normalizedReason}`,
      createdAt: new Date(now()).toISOString(),
    })

    return { ok: true, scheduled: true, auto_stop: nextAutoStop }
  }

  async function cancelVmAutoStop({
    vmPath = null,
    slotId = null,
    provider = null,
    actor = 'operator',
    reason = 'operator_cancel',
    clear = false,
  } = {}) {
    const id = cleanStr(slotId, 128)
    const resolvedPath = vmPathFor(id, vmPath)
    if (!resolvedPath) return { ok: true, cancelled: false, auto_stop: null }

    return await lockFn(resolvedPath, async () => {
      let current
      try {
        current = readVmFn(resolvedPath)
      } catch {
        current = null
      }
      if (!current || typeof current !== 'object') {
        return { ok: true, cancelled: false, auto_stop: null }
      }
      const cancelledRecord = buildAutoStopCancelled(current.auto_stop, { actor, reason, now: now() })
      if (!cancelledRecord) {
        if (clear && current.auto_stop) {
          delete current.auto_stop
          writeVmFn(resolvedPath, current)
        }
        return { ok: true, cancelled: false, auto_stop: clear ? null : sanitizeAutoStop(current.auto_stop) }
      }

      const effectiveId = id || cleanStr(current.id, 128)
      const resolvedProvider = normalizeSlotProvider(provider || current) || 'anthropic'
      if (clear) delete current.auto_stop
      else current.auto_stop = cancelledRecord
      current.updated_at = cancelledRecord.cancelled_at
      writeVmFn(resolvedPath, current)

      const slotCanonical = canonicalSlotId(effectiveId, resolvedProvider)
      emitEvent({
        slotId: slotCanonical,
        provider: resolvedProvider,
        slotCode: cleanStr(current.slot_code, 32),
        email: vmEmailOf(current),
        ownerUserId: cleanStr(current.owner_user_id, 128),
        eventType: 'auto_close_cancelled',
        reason: cancelledRecord.cancel_reason,
        detail: cancelledRecord.reason,
        actor: cancelledRecord.cancelled_by,
        meta: {
          death_reason: cancelledRecord.reason,
          detected_at: cancelledRecord.detected_at,
          previous_due_at: cancelledRecord.due_at,
        },
        idempotencyKey: `auto_close_cancelled:${slotCanonical}:${cancelledRecord.detected_at}:${cancelledRecord.cancelled_at}`,
        createdAt: cancelledRecord.cancelled_at,
      })

      return { ok: true, cancelled: true, auto_stop: clear ? null : cancelledRecord }
    })
  }

  function scheduleGeminiAutoStop({
    envId,
    reason,
    detail = null,
    authState = null,
    detectedAt = null,
    actor = 'system',
    email = null,
    ownerUserId = null,
    slotCode = null,
    force = false,
  } = {}) {
    const cfg = resolveConfig()
    if (!cfg.enabled) return { ok: false, skipped: true, reason: 'disabled' }
    const id = cleanStr(envId, 128)
    if (!id || !slotPrefs) return { ok: false, skipped: true, reason: 'slot_prefs_unavailable' }

    const normalizedReason = normalizeDeathReason('gemini', reason)
    if (!isTerminalAccountDeathReason('gemini', normalizedReason)) {
      return { ok: false, skipped: true, reason: 'non_terminal_reason' }
    }
    if (String(authState || '').toLowerCase() === 'disabled') {
      return { ok: false, skipped: true, reason: 'already_disabled' }
    }

    const pref = slotPrefs.get(id)
    const existing = sanitizeAutoStop(pref?.auto_stop)
    const nextAutoStop = applyAutoStopPending(existing, {
      reason: normalizedReason,
      detail,
      detectedAt,
      delaySec: cfg.delay_sec,
      unschedulableAt: pref?.unschedulable?.at || null,
      force,
      now: now(),
    })

    const unchanged =
      nextAutoStop.state !== 'pending' ||
      (existing?.state === 'pending' &&
        existing.detected_at === nextAutoStop.detected_at &&
        existing.due_at === nextAutoStop.due_at)
    if (unchanged) {
      return { ok: true, scheduled: false, preserved: true, auto_stop: nextAutoStop }
    }

    if (typeof slotPrefs.setAutoStop === 'function') slotPrefs.setAutoStop(id, nextAutoStop)
    else slotPrefs.patch(id, { auto_stop: nextAutoStop })

    const slotCanonical = canonicalSlotId(id, 'gemini')
    emitEvent({
      slotId: slotCanonical,
      provider: 'gemini',
      slotCode: cleanStr(slotCode || pref?.slot_code, 32),
      email: cleanStr(email, 254),
      ownerUserId: cleanStr(ownerUserId, 128),
      eventType: 'auto_close_scheduled',
      reason: normalizedReason,
      detail: cleanDetail(detail),
      actor: cleanStr(actor, 64) || 'system',
      meta: {
        detected_at: nextAutoStop.detected_at,
        due_at: nextAutoStop.due_at,
        delay_sec: nextAutoStop.delay_sec,
      },
      idempotencyKey: `auto_close_scheduled:${slotCanonical}:${nextAutoStop.detected_at}:${normalizedReason}`,
      createdAt: new Date(now()).toISOString(),
    })

    return { ok: true, scheduled: true, auto_stop: nextAutoStop }
  }

  function cancelGeminiAutoStop({
    envId,
    actor = 'operator',
    reason = 'operator_cancel',
    email = null,
    ownerUserId = null,
    slotCode = null,
    clear = false,
  } = {}) {
    const id = cleanStr(envId, 128)
    if (!id || !slotPrefs) return { ok: true, cancelled: false, auto_stop: null }

    const pref = slotPrefs.get(id)
    const cancelledRecord = buildAutoStopCancelled(pref?.auto_stop, { actor, reason, now: now() })
    if (!cancelledRecord) {
      if (clear && pref?.auto_stop) {
        if (typeof slotPrefs.clearAutoStop === 'function') slotPrefs.clearAutoStop(id)
        else slotPrefs.patch(id, { auto_stop: null })
      }
      return { ok: true, cancelled: false, auto_stop: clear ? null : sanitizeAutoStop(pref?.auto_stop) }
    }

    if (clear) {
      if (typeof slotPrefs.clearAutoStop === 'function') slotPrefs.clearAutoStop(id)
      else slotPrefs.patch(id, { auto_stop: null })
    } else if (typeof slotPrefs.setAutoStop === 'function') {
      slotPrefs.setAutoStop(id, cancelledRecord)
    } else {
      slotPrefs.patch(id, { auto_stop: cancelledRecord })
    }

    const slotCanonical = canonicalSlotId(id, 'gemini')
    emitEvent({
      slotId: slotCanonical,
      provider: 'gemini',
      slotCode: cleanStr(slotCode || pref?.slot_code, 32),
      email: cleanStr(email, 254),
      ownerUserId: cleanStr(ownerUserId, 128),
      eventType: 'auto_close_cancelled',
      reason: cancelledRecord.cancel_reason,
      detail: cancelledRecord.reason,
      actor: cancelledRecord.cancelled_by,
      meta: {
        death_reason: cancelledRecord.reason,
        detected_at: cancelledRecord.detected_at,
        previous_due_at: cancelledRecord.due_at,
      },
      idempotencyKey: `auto_close_cancelled:${slotCanonical}:${cancelledRecord.detected_at}:${cancelledRecord.cancelled_at}`,
      createdAt: cancelledRecord.cancelled_at,
    })

    return { ok: true, cancelled: true, auto_stop: clear ? null : cancelledRecord }
  }

  async function reapVm(vmStub) {
    const id = cleanStr(vmStub?.id, 128)
    const vmPath = vmPathFor(id, vmStub?._vmPath || null)
    if (!id || !vmPath) return { id, status: 'skipped', reason: 'invalid_vm' }

    const stubStop = sanitizeAutoStop(vmStub.auto_stop)
    if (!stubStop || stubStop.state !== 'pending') return { id, status: 'skipped', reason: 'not_pending' }
    if (inRetryBackoff(stubStop, now(), retryBackoffSec)) return { id, status: 'deferred', reason: 'retry_backoff' }

    return await lockFn(vmPath, async () => {
      let vm
      try {
        vm = readVmFn(vmPath)
      } catch {
        vm = null
      }
      if (!vm || typeof vm !== 'object') return { id, status: 'skipped', reason: 'vm_not_found' }

      const autoStop = sanitizeAutoStop(vm.auto_stop)
      if (!autoStop || autoStop.state !== 'pending') return { id, status: 'skipped', reason: 'not_pending' }

      const ts = now()
      const dueMs = Date.parse(autoStop.due_at)
      if (!Number.isFinite(dueMs) || ts < dueMs) return { id, status: 'skipped', reason: 'not_due' }
      if (inRetryBackoff(autoStop, ts, retryBackoffSec)) return { id, status: 'deferred', reason: 'retry_backoff' }

      const provider = normalizeSlotProvider(vm) || 'anthropic'

      // Already stopped / hard-down: finalize record cleanly without re-stopping.
      if (HARD_DOWN_VM_STATUSES.has(String(vm.status || '').toLowerCase())) {
        const atIso = new Date(ts).toISOString()
        vm.auto_stop = {
          ...autoStop,
          state: 'completed',
          stopped_at: atIso,
          last_error: null,
        }
        vm.updated_at = atIso
        writeVmFn(vmPath, vm)
        return { id, status: 'completed', already_stopped: true }
      }

      // Secondary check: verify the slot is still unschedulable for a terminal death reason.
      const unschedReason = vm.unschedulable?.reason || null
      if (!unschedReason || !isTerminalAccountDeathReason(provider, unschedReason)) {
        const atIso = new Date(ts).toISOString()
        delete vm.auto_stop
        vm.updated_at = atIso
        writeVmFn(vmPath, vm)
        const slotCanonical = canonicalSlotId(id, provider)
        emitEvent({
          slotId: slotCanonical,
          provider,
          slotCode: cleanStr(vm.slot_code, 32),
          email: vmEmailOf(vm),
          ownerUserId: cleanStr(vm.owner_user_id, 128),
          eventType: 'auto_close_cancelled',
          reason: 'recovered_before_due',
          detail: autoStop.reason,
          actor: 'system',
          meta: { death_reason: autoStop.reason, detected_at: autoStop.detected_at, previous_due_at: autoStop.due_at },
          idempotencyKey: `auto_close_cancelled:${slotCanonical}:${autoStop.detected_at}:recovered`,
          createdAt: atIso,
        })
        return { id, status: 'cancelled', reason: 'recovered_before_due' }
      }

      // Do not fight active migrations or maintenance holds.
      if (
        vm.migration_pending === true ||
        ['running', 'needs_attention'].includes(vm.slot_migration?.status) ||
        vm.schedule_hold?.reason === 'maintenance'
      ) {
        return { id, status: 'deferred', reason: 'maintenance_or_migration' }
      }

      const holdOwner = `dead-slot-reaper:${randomUUID()}`
      let held = false
      try {
        if (typeof kernelWatchdog?.hold === 'function') {
          await kernelWatchdog.hold(id, holdOwner)
          held = true
        }
        const drained = await drainFn(poolScheduler, [id], { timeoutMs: drainTimeoutMs })
        if (drained && drained.ok === false) {
          return { id, status: 'deferred', reason: 'drain_timeout' }
        }

        let halt
        try {
          halt = await stopSlotFn(vm)
        } catch (err) {
          halt = { ok: false, error: String(err?.message || err) }
        }

        if (!halt?.ok) {
          const latest = (() => {
            try {
              return readVmFn(vmPath) || vm
            } catch {
              return vm
            }
          })()
          const latestStop = sanitizeAutoStop(latest.auto_stop) || autoStop
          const errMsg = cleanDetail(halt?.error || halt?.code || 'stop_failed') || 'stop_failed'
          if (latestStop.state === 'pending') {
            const failIso = new Date(now()).toISOString()
            latest.auto_stop = {
              ...latestStop,
              attempts: (latestStop.attempts || 0) + 1,
              last_attempt_at: failIso,
              last_error: errMsg,
            }
            latest.updated_at = failIso
            // NEVER flip status to 'stopped' when stopSlot failed.
            writeVmFn(vmPath, latest)
          }
          logger?.warn?.(`[dead-slot-reaper] ${id} stop failed (attempt ${(latestStop.attempts || 0) + 1}): ${errMsg}`)
          return { id, status: 'failed', error: errMsg }
        }

        // Re-read latest vm.json after async stopSlot so concurrent metadata writes are preserved.
        const latest = (() => {
          try {
            return readVmFn(vmPath) || vm
          } catch {
            return vm
          }
        })()
        const stoppedAt = new Date(now()).toISOString()
        const latestStop = sanitizeAutoStop(latest.auto_stop) || autoStop

        latest.status = 'stopped'
        latest.runtime = {
          ...(latest.runtime && typeof latest.runtime === 'object' ? latest.runtime : {}),
          ...(halt.runtime && typeof halt.runtime === 'object' ? halt.runtime : {}),
          stopped: true,
          pid: null,
          ip: null,
        }
        // Preserve latest.unschedulable so the panel keeps showing the real death reason
        // and Codex slots remain unschedulable in Rust scheduler-runtime.
        migrateScheduleRecord(latest)
        deriveScheduleFields(latest, { preserveStatus: true })
        latest.auto_stop = {
          ...latestStop,
          state: 'completed',
          stopped_at: stoppedAt,
          last_attempt_at: stoppedAt,
          last_error: null,
        }
        latest.updated_at = stoppedAt
        writeVmFn(vmPath, latest)

        try {
          const nodeType = provider === 'openai' ? 'codex_vm' : 'claude_vm'
          await pushSchedulerTelemetry?.([
            {
              node_key: `${nodeType}:${id}`,
              schedulable: false,
              unschedulable_reason: latest.unschedulable?.reason || latestStop.reason,
            },
          ])
        } catch {}

        try {
          kernelWatchdog?.reset?.(id)
        } catch {}

        const slotCanonical = canonicalSlotId(id, provider)
        emitEvent({
          slotId: slotCanonical,
          provider,
          slotCode: cleanStr(latest.slot_code, 32),
          email: vmEmailOf(latest),
          ownerUserId: cleanStr(latest.owner_user_id, 128),
          eventType: 'auto_closed',
          reason: latestStop.reason,
          detail: latestStop.detail || null,
          actor: 'system',
          meta: {
            detected_at: latestStop.detected_at,
            due_at: latestStop.due_at,
            stopped_at: stoppedAt,
            halt_action: halt.action || 'stopped',
          },
          idempotencyKey: `auto_closed:${slotCanonical}:${latestStop.detected_at}`,
          createdAt: stoppedAt,
        })

        return { id, status: 'completed', stopped_at: stoppedAt }
      } finally {
        if (held) {
          try {
            kernelWatchdog?.release?.(id, holdOwner)
          } catch {}
        }
      }
    })
  }

  async function reapGemini(envId, prefStub) {
    const id = cleanStr(envId, 128)
    if (!id || !slotPrefs) return { id, status: 'skipped', reason: 'slot_prefs_unavailable' }

    const stubStop = sanitizeAutoStop(prefStub?.auto_stop)
    if (!stubStop || stubStop.state !== 'pending') return { id, status: 'skipped', reason: 'not_pending' }
    if (inRetryBackoff(stubStop, now(), retryBackoffSec)) return { id, status: 'deferred', reason: 'retry_backoff' }

    return await lockFn(`gemini-auto-stop:${id}`, async () => {
      const pref = slotPrefs.get(id)
      const autoStop = sanitizeAutoStop(pref?.auto_stop)
      if (!autoStop || autoStop.state !== 'pending') return { id, status: 'skipped', reason: 'not_pending' }

      const ts = now()
      const dueMs = Date.parse(autoStop.due_at)
      if (!Number.isFinite(dueMs) || ts < dueMs) return { id, status: 'skipped', reason: 'not_due' }
      if (inRetryBackoff(autoStop, ts, retryBackoffSec)) return { id, status: 'deferred', reason: 'retry_backoff' }

      const saveAutoStop = (nextVal) => {
        if (nextVal == null) {
          if (typeof slotPrefs.clearAutoStop === 'function') slotPrefs.clearAutoStop(id)
          else slotPrefs.patch(id, { auto_stop: null })
        } else if (typeof slotPrefs.setAutoStop === 'function') {
          slotPrefs.setAutoStop(id, nextVal)
        } else {
          slotPrefs.patch(id, { auto_stop: nextVal })
        }
      }

      const ownerUserId = cleanStr(typeof getGeminiOwner === 'function' ? getGeminiOwner(id) : null, 128)

      // Secondary check: still unschedulable for a terminal Gemini death reason.
      const unschedReason = pref?.unschedulable?.reason || null
      if (!unschedReason || !isTerminalAccountDeathReason('gemini', unschedReason)) {
        const atIso = new Date(ts).toISOString()
        saveAutoStop(null)
        const slotCanonical = canonicalSlotId(id, 'gemini')
        emitEvent({
          slotId: slotCanonical,
          provider: 'gemini',
          slotCode: cleanStr(pref?.slot_code, 32),
          email: null,
          ownerUserId,
          eventType: 'auto_close_cancelled',
          reason: 'recovered_before_due',
          detail: autoStop.reason,
          actor: 'system',
          meta: { death_reason: autoStop.reason, detected_at: autoStop.detected_at, previous_due_at: autoStop.due_at },
          idempotencyKey: `auto_close_cancelled:${slotCanonical}:${autoStop.detected_at}:recovered`,
          createdAt: atIso,
        })
        return { id, status: 'cancelled', reason: 'recovered_before_due' }
      }

      let env
      try {
        env = await geminiHostFn('get', { id })
      } catch (err) {
        if (err?.code === 'gemini_environment_not_found' || err?.status === 404) {
          saveAutoStop(null)
          return { id, status: 'skipped', reason: 'env_not_found' }
        }
        const failIso = new Date(now()).toISOString()
        const errMsg = cleanDetail(err?.message || err?.code || 'host_get_failed') || 'host_get_failed'
        saveAutoStop({
          ...autoStop,
          attempts: (autoStop.attempts || 0) + 1,
          last_attempt_at: failIso,
          last_error: errMsg,
        })
        return { id, status: 'failed', error: errMsg }
      }

      const authState = String(env?.auth_state || '').toLowerCase()
      if (authState === 'disabled') {
        const atIso = new Date(now()).toISOString()
        saveAutoStop({
          ...autoStop,
          state: 'completed',
          stopped_at: atIso,
          last_error: null,
        })
        return { id, status: 'completed', already_disabled: true }
      }
      if (authState === 'authorizing') {
        return { id, status: 'deferred', reason: 'authorizing' }
      }
      if (Number(geminiInflightFn(id)) > 0) {
        return { id, status: 'deferred', reason: 'inflight' }
      }

      try {
        await geminiHostFn('disable', { id })
      } catch (err) {
        const failIso = new Date(now()).toISOString()
        const errMsg = cleanDetail(err?.message || err?.code || 'gemini_disable_failed') || 'gemini_disable_failed'
        saveAutoStop({
          ...autoStop,
          attempts: (autoStop.attempts || 0) + 1,
          last_attempt_at: failIso,
          last_error: errMsg,
        })
        logger?.warn?.(
          `[dead-slot-reaper] gemini ${id} disable failed (attempt ${(autoStop.attempts || 0) + 1}): ${errMsg}`,
        )
        return { id, status: 'failed', error: errMsg }
      }

      let seatReleased = false
      if (typeof releaseGeminiSeat === 'function') {
        try {
          const seatRes = await releaseGeminiSeat(id)
          seatReleased = seatRes?.released === true
        } catch (err) {
          logger?.warn?.(`[dead-slot-reaper] gemini ${id} releaseGeminiSeat failed: ${err?.message || err}`)
        }
      }

      const stoppedAt = new Date(now()).toISOString()
      saveAutoStop({
        ...autoStop,
        state: 'completed',
        stopped_at: stoppedAt,
        last_attempt_at: stoppedAt,
        last_error: null,
      })

      try {
        await pushSchedulerTelemetry?.([
          {
            node_key: `gemini_env:${id}`,
            schedulable: false,
            unschedulable_reason: pref.unschedulable?.reason || autoStop.reason,
          },
        ])
      } catch {}

      if (typeof syncSchedulerConfig === 'function') {
        try {
          await syncSchedulerConfig('dead_slot_reap_gemini')
        } catch (err) {
          logger?.warn?.(`[dead-slot-reaper] gemini ${id} syncSchedulerConfig failed: ${err?.message || err}`)
        }
      }

      const slotCanonical = canonicalSlotId(id, 'gemini')
      emitEvent({
        slotId: slotCanonical,
        provider: 'gemini',
        slotCode: cleanStr(pref?.slot_code, 32),
        email: cleanStr(env?.account?.email || env?.email, 254),
        ownerUserId,
        eventType: 'auto_closed',
        reason: autoStop.reason,
        detail: autoStop.detail || null,
        actor: 'system',
        meta: {
          detected_at: autoStop.detected_at,
          due_at: autoStop.due_at,
          stopped_at: stoppedAt,
          action: 'disable',
          ...(seatReleased ? { seat_released: true } : {}),
        },
        idempotencyKey: `auto_closed:${slotCanonical}:${autoStop.detected_at}`,
        createdAt: stoppedAt,
      })

      return { id, status: 'completed', stopped_at: stoppedAt, ...(seatReleased ? { seat_released: true } : {}) }
    })
  }

  function runOnce() {
    if (inflight) return inflight
    inflight = (async () => {
      const startedMs = now()
      const cfg = resolveConfig()
      const halted = !cfg.enabled ? 'disabled' : paused() ? 'lifecycle_breaker' : null
      if (halted) {
        return {
          at: new Date(startedMs).toISOString(),
          duration_ms: 0,
          skipped: true,
          reason: halted,
          vms: [],
          gemini: [],
        }
      }

      const vms = Array.isArray(listVmsFn()) ? listVmsFn() : []
      const dueVms = vms.filter((vm) => {
        const st = sanitizeAutoStop(vm?.auto_stop)
        if (!st || st.state !== 'pending') return false
        const dueMs = Date.parse(st.due_at)
        return Number.isFinite(dueMs) && startedMs >= dueMs
      })

      const dueGemini = []
      if (slotPrefs && typeof slotPrefs.all === 'function') {
        const allPrefs = slotPrefs.all() || {}
        for (const [envId, entry] of Object.entries(allPrefs)) {
          const st = sanitizeAutoStop(entry?.auto_stop)
          if (!st || st.state !== 'pending') continue
          const dueMs = Date.parse(st.due_at)
          if (Number.isFinite(dueMs) && startedMs >= dueMs) {
            dueGemini.push({ envId, entry })
          }
        }
      }

      const vmResults = await mapPool(dueVms, concurrency, (vm) =>
        reapVm(vm).catch((err) => ({ id: vm?.id || null, status: 'failed', error: String(err?.message || err) })),
      )
      const geminiResults = await mapPool(dueGemini, concurrency, ({ envId, entry }) =>
        reapGemini(envId, entry).catch((err) => ({ id: envId, status: 'failed', error: String(err?.message || err) })),
      )

      return {
        at: new Date(startedMs).toISOString(),
        duration_ms: Math.max(0, now() - startedMs),
        skipped: false,
        vms: vmResults,
        gemini: geminiResults,
      }
    })().finally(() => {
      inflight = null
    })
    return inflight
  }

  function armTimer() {
    if (timer) {
      clearInterval(timer)
      timer = null
    }
    if (!running) return
    const cfg = resolveConfig()
    const intervalMs = Math.max(10, Math.round(cfg.scan_interval_sec * 1000))
    timer = setInterval(() => {
      void runOnce().catch((err) => {
        logger?.warn?.(`[dead-slot-reaper] tick failed: ${err?.message || err}`)
      })
    }, intervalMs)
    timer.unref?.()
  }

  return {
    getConfig: resolveConfig,
    setConfig(next = {}) {
      staticConfig = normalizeDeadSlotReapConfig(next)
      if (running) armTimer()
    },
    scheduleVmAutoStop,
    cancelVmAutoStop,
    scheduleGeminiAutoStop,
    cancelGeminiAutoStop,
    runOnce,
    start({ immediate = false } = {}) {
      if (running) return
      running = true
      if (immediate) {
        void runOnce().catch((err) => {
          logger?.warn?.(`[dead-slot-reaper] initial tick failed: ${err?.message || err}`)
        })
      }
      armTimer()
    },
    stop() {
      running = false
      if (timer) {
        clearInterval(timer)
        timer = null
      }
    },
    isRunning: () => running,
  }
}
