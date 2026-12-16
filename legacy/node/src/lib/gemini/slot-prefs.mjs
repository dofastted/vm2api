/**
 * Control-plane SSOT for Gemini slot scheduling preferences:
 *   - schedulable: operator toggle (default true)
 *   - schedule_level: manual priority 1..10, or null for auto (resolves to 5)
 *   - display_name: optional panel display-name override (<= 80 chars)
 *   - unschedulable: persisted deterministic fault state (aligned with Codex four-state model),
 *     distinct from operator `schedulable: false` (`off`) so toggling or recovering stays clean.
 *
 * Persisted under SettingsRepo key `gemini_slot_prefs` (works on SQLite & PostgreSQL
 * without schema migrations). Falls back to an in-memory store when no repo is supplied.
 */

import { normalizeSubscriptionAccountKey, parseSubscriptionExpiresAt } from '../vm/subscription-expiry.mjs'
import { sanitizeAutoStop } from '../vm/dead-slot-reaper.mjs'

export const GEMINI_SLOT_PREFS_KEY = 'gemini_slot_prefs'
export const GEMINI_CONFIG_KEY = 'gemini_config'
export const DEFAULT_GEMINI_SCHEDULE_LEVEL = 5
export const DEFAULT_GEMINI_WEIGHT = 10
export const GEMINI_DEFAULT_PLATFORM = 'windows'
export const GEMINI_FALLBACK_GEOS = Object.freeze(['New York', 'Los Angeles', 'Oregon'])
export const DEFAULT_GEMINI_CONFIG = Object.freeze({
  telemetry_enabled: true,
  default_platform: GEMINI_DEFAULT_PLATFORM,
  fallback_geos: GEMINI_FALLBACK_GEOS,
})

const UNSCHEDULABLE_REASON_RE = /^[a-z0-9][a-z0-9._-]{0,63}$/
const SLOT_CODE_RE = /^g-\d{2,}$/i
const SAFE_UPSTREAM_REASON_RE = /^[A-Z][A-Z0-9_]{1,63}$/
const SAFE_FORMS_PATH_RE = /^\/[A-Za-z0-9_-]{6,64}$/

export function normalizeGoogleUpstreamReason(value) {
  if (typeof value !== 'string') return null
  const token = value.trim().toUpperCase()
  return SAFE_UPSTREAM_REASON_RE.test(token) ? token : null
}

export function safeGoogleValidationUrl(value) {
  if (typeof value !== 'string' || value.length === 0 || value.length > 2048) return null
  try {
    const url = new URL(value.trim())
    if (url.origin !== 'https://accounts.google.com' || url.username || url.password || url.hash) return null
    return url.href
  } catch {
    return null
  }
}

export function safeGoogleAppealUrl(value) {
  if (typeof value !== 'string' || value.length === 0 || value.length > 2048) return null
  try {
    const url = new URL(value.trim())
    if (url.username || url.password || url.hash) return null
    if (url.origin === 'https://forms.gle' && SAFE_FORMS_PATH_RE.test(url.pathname) && !url.search) {
      return url.href
    }
    if (url.origin === 'https://support.google.com') {
      return url.href
    }
    return null
  } catch {
    return null
  }
}

export function parseGeminiSlotCode(value) {
  if (value === null || value === undefined || value === '') return { ok: true, value: null }
  if (typeof value !== 'string') return { ok: false, value: null }
  const trimmed = value.trim().toLowerCase()
  if (!trimmed) return { ok: true, value: null }
  if (!SLOT_CODE_RE.test(trimmed)) return { ok: false, value: null }
  return { ok: true, value: trimmed }
}

export function parseGeminiSlotSeq(value) {
  if (value === null || value === undefined || value === '') return { ok: true, value: null }
  const n = typeof value === 'string' && /^\d+$/.test(value.trim()) ? Number(value.trim()) : value
  if (Number.isSafeInteger(n) && n >= 1) return { ok: true, value: n }
  return { ok: false, value: null }
}

export function parseGeminiTelemetryEnabled(value) {
  if (value === null || value === undefined) return { ok: true, value: null }
  if (typeof value === 'boolean') return { ok: true, value }
  return { ok: false, value: null }
}

export function sanitizeGeminiConfig(raw) {
  const telemetryEnabled = typeof raw?.telemetry_enabled === 'boolean' ? raw.telemetry_enabled : true
  return {
    telemetry_enabled: telemetryEnabled,
    default_platform: GEMINI_DEFAULT_PLATFORM,
    fallback_geos: [...GEMINI_FALLBACK_GEOS],
  }
}

export function resolveEffectiveTelemetryEnabled(envTelemetryEnabled, globalConfig = null) {
  if (typeof envTelemetryEnabled === 'boolean') return envTelemetryEnabled
  if (typeof globalConfig?.telemetry_enabled === 'boolean') return globalConfig.telemetry_enabled
  return true
}

/**
 * Transient upstream faults / quota pauses live ONLY in Rust `kin-scheduler`
 * (cooldowns & `model_group_quotas` telemetry) and MUST NEVER be persisted into
 * `settings.gemini_slot_prefs.unschedulable`. Legacy entries from older versions
 * are pruned automatically on read so upgrading instances self-heal.
 */
export const TRANSIENT_UNSCHEDULABLE_REASONS = new Set(['upstream_502', 'proxy_502', 'quota_exhausted_paused'])
export const TRANSIENT_UNSCHEDULABLE_TTL_MS = 10 * 60 * 1000
export const QUOTA_PAUSED_DEFAULT_TTL_MS = 5 * 60 * 1000

export function isTransientUnschedulableReason(reason) {
  return TRANSIENT_UNSCHEDULABLE_REASONS.has(
    String(reason || '')
      .trim()
      .toLowerCase(),
  )
}

export const GEMINI_BLOCKING_ACCOUNT_ERROR_CODES = new Set([
  'gemini_oauth_client_mismatch',
  'gemini_oauth_required',
  'gemini_auth_failed',
])

/**
 * Resolve deterministic credential-level blocking reason from `environment.account`.
 * Keeps transient transport/timeout errors (`gemini_proxy_error`, `gemini_inference_timeout`)
 * schedulable while blocking broken OAuth credentials (`reauth_required`, `oauth_client_mismatch`).
 */
export function geminiAccountBlockingErrorReason(account) {
  if (!account || typeof account !== 'object') return null
  if (account.state === 'reauth_required') return 'reauth_required'
  if (account.state === 'error') {
    const code = typeof account.error_code === 'string' ? account.error_code.trim().toLowerCase() : ''
    if (GEMINI_BLOCKING_ACCOUNT_ERROR_CODES.has(code)) {
      return code === 'gemini_oauth_client_mismatch' ? 'oauth_client_mismatch' : 'reauth_required'
    }
  }
  return null
}

function transientMarkExpired(unsched) {
  if (!unsched) return false
  return isTransientUnschedulableReason(unsched.reason)
}

export function parseGeminiScheduleLevel(value) {
  if (value === null || value === '' || value === 'auto') return { ok: true, value: null }
  const n = typeof value === 'string' && /^\d+$/.test(value.trim()) ? Number(value.trim()) : value
  if (Number.isSafeInteger(n) && n >= 1 && n <= 10) return { ok: true, value: n }
  return { ok: false, value: null }
}

export function parseGeminiWeight(value) {
  if (value === null || value === undefined || value === '') return { ok: true, value: null }
  const n = typeof value === 'string' && /^\d+$/.test(value.trim()) ? Number(value.trim()) : value
  if (Number.isSafeInteger(n) && n >= 1 && n <= 100) return { ok: true, value: n }
  return { ok: false, value: null }
}

export function parseGeminiDisplayName(value) {
  if (value === null) return { ok: true, value: null }
  if (typeof value !== 'string') return { ok: false, value: null }
  const trimmed = value.trim()
  if (!trimmed) return { ok: true, value: null }
  if (trimmed.length > 80) return { ok: false, value: null }
  return { ok: true, value: trimmed }
}

function sanitizeUnschedulable(raw) {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null
  const reason = typeof raw.reason === 'string' ? raw.reason.trim().toLowerCase() : ''
  if (!UNSCHEDULABLE_REASON_RE.test(reason)) return null
  if (isTransientUnschedulableReason(reason)) return null
  const detail = typeof raw.detail === 'string' && raw.detail.trim() ? raw.detail.trim().slice(0, 240) : ''
  const at = typeof raw.at === 'string' && raw.at.trim() ? raw.at.trim().slice(0, 64) : new Date().toISOString()
  const out = { reason, at }
  if (detail) out.detail = detail
  if (Number.isSafeInteger(raw.upstream_status) && raw.upstream_status >= 100 && raw.upstream_status <= 599) {
    out.upstream_status = raw.upstream_status
  }
  if (typeof raw.error_code === 'string' && UNSCHEDULABLE_REASON_RE.test(raw.error_code.trim().toLowerCase())) {
    out.error_code = raw.error_code.trim().toLowerCase()
  }
  const upstreamReason = normalizeGoogleUpstreamReason(raw.upstream_reason)
  if (upstreamReason) out.upstream_reason = upstreamReason
  const validationUrl = safeGoogleValidationUrl(raw.validation_url)
  if (validationUrl) out.validation_url = validationUrl
  const appealUrl = safeGoogleAppealUrl(raw.appeal_url || raw.validation_url)
  if (appealUrl) out.appeal_url = appealUrl
  if (typeof raw.pause_until === 'string' && Number.isFinite(Date.parse(raw.pause_until.trim()))) {
    out.pause_until = raw.pause_until.trim().slice(0, 64)
  }
  return out
}

const TRANSPORT_MODES = new Set(['craggemini', 'google_ai_plan', 'auto_fallback'])

function normalizeTransportMode(raw) {
  if (typeof raw !== 'string') return null
  const token = raw.trim().toLowerCase()
  return TRANSPORT_MODES.has(token) ? token : null
}

function sanitizeEntry(raw) {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return {}
  const out = {}
  if (raw.schedulable === false) out.schedulable = false
  const transportMode = normalizeTransportMode(raw.transport_mode)
  if (transportMode) out.transport_mode = transportMode
  const lvl = parseGeminiScheduleLevel(raw.schedule_level)
  if (lvl.ok && lvl.value != null) out.schedule_level = lvl.value
  const weight = parseGeminiWeight(raw.weight)
  if (weight.ok && weight.value != null) out.weight = weight.value
  const name = parseGeminiDisplayName(raw.display_name)
  if (name.ok && name.value != null) out.display_name = name.value
  const slotCode = parseGeminiSlotCode(raw.slot_code)
  if (slotCode.ok && slotCode.value != null) out.slot_code = slotCode.value
  const slotSeq = parseGeminiSlotSeq(raw.slot_seq)
  if (slotSeq.ok && slotSeq.value != null) out.slot_seq = slotSeq.value
  if (typeof raw.telemetry_enabled === 'boolean') out.telemetry_enabled = raw.telemetry_enabled
  const unsched = sanitizeUnschedulable(raw.unschedulable)
  if (unsched) out.unschedulable = unsched
  const autoStop = sanitizeAutoStop(raw.auto_stop)
  if (autoStop) out.auto_stop = autoStop
  const subExpiry = parseSubscriptionExpiresAt(raw.subscription_expires_at)
  if (subExpiry.ok && subExpiry.value != null) {
    out.subscription_expires_at = subExpiry.value
    const subAcct = normalizeSubscriptionAccountKey(raw.subscription_expires_account)
    if (subAcct) out.subscription_expires_account = subAcct
  }
  return out
}

export function createGeminiSlotPrefs({ settingsRepo = null, now = () => Date.now() } = {}) {
  let memoryStore = {}
  let memoryConfig = { telemetry_enabled: true }

  function getConfig() {
    if (!settingsRepo?.get) return sanitizeGeminiConfig(memoryConfig)
    try {
      const raw = settingsRepo.get(GEMINI_CONFIG_KEY, null)
      if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return sanitizeGeminiConfig(memoryConfig)
      return sanitizeGeminiConfig(raw)
    } catch {
      return sanitizeGeminiConfig(memoryConfig)
    }
  }

  function patchConfig(update = {}) {
    if (!update || typeof update !== 'object' || Array.isArray(update)) {
      const err = new Error('无效的 Gemini 配置')
      err.code = 'invalid_request'
      err.status = 400
      throw err
    }
    const current = getConfig()
    const nextStored = { telemetry_enabled: current.telemetry_enabled }
    if (Object.hasOwn(update, 'telemetry_enabled')) {
      if (typeof update.telemetry_enabled !== 'boolean') {
        const err = new Error('telemetry_enabled 必须为布尔值')
        err.code = 'invalid_request'
        err.status = 400
        throw err
      }
      nextStored.telemetry_enabled = update.telemetry_enabled
    }
    memoryConfig = { ...nextStored }
    if (settingsRepo?.set) {
      settingsRepo.set(GEMINI_CONFIG_KEY, nextStored)
    }
    return sanitizeGeminiConfig(nextStored)
  }

  function readAll() {
    if (!settingsRepo?.get) return { ...memoryStore }
    try {
      const raw = settingsRepo.get(GEMINI_SLOT_PREFS_KEY, {})
      if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return {}
      return { ...raw }
    } catch {
      return { ...memoryStore }
    }
  }

  function writeAll(next) {
    memoryStore = { ...next }
    if (settingsRepo?.set) {
      settingsRepo.set(GEMINI_SLOT_PREFS_KEY, next)
    }
  }

  /** Drop any legacy persisted transient mark so upgrading instances self-heal. */
  function pruneExpired(envId) {
    const store = readAll()
    const rawEntry = store[envId]
    const hadTransient = rawEntry && typeof rawEntry === 'object' && transientMarkExpired(rawEntry.unschedulable)
    const entry = sanitizeEntry(rawEntry)
    if (!hadTransient) return entry
    delete entry.unschedulable
    if (Object.keys(entry).length > 0) store[envId] = entry
    else delete store[envId]
    writeAll(store)
    return entry
  }

  function formatRawEntry(raw) {
    return {
      schedulable: raw.schedulable !== false,
      schedule_level: raw.schedule_level ?? null,
      weight: raw.weight ?? null,
      display_name: raw.display_name ?? null,
      slot_code: raw.slot_code ?? null,
      slot_seq: raw.slot_seq ?? null,
      telemetry_enabled: typeof raw.telemetry_enabled === 'boolean' ? raw.telemetry_enabled : null,
      transport_mode: raw.transport_mode ?? 'inherit',
      unschedulable: raw.unschedulable ?? null,
      auto_stop: raw.auto_stop ?? null,
      subscription_expires_at: raw.subscription_expires_at ?? null,
      subscription_expires_account: raw.subscription_expires_account ?? null,
    }
  }

  function formatResolvedEntry(raw, globalConfig) {
    return {
      schedulable: raw.schedulable,
      schedule_level: raw.schedule_level ?? DEFAULT_GEMINI_SCHEDULE_LEVEL,
      schedule_level_mode: raw.schedule_level != null ? 'manual' : 'auto',
      weight: raw.weight ?? DEFAULT_GEMINI_WEIGHT,
      display_name: raw.display_name,
      slot_code: raw.slot_code,
      slot_seq: raw.slot_seq,
      telemetry_enabled: raw.telemetry_enabled,
      effective_telemetry_enabled: resolveEffectiveTelemetryEnabled(raw.telemetry_enabled, globalConfig),
      transport_mode: raw.transport_mode ?? 'inherit',
      unschedulable: raw.unschedulable,
      unschedulable_reason: raw.unschedulable?.reason ?? null,
      unschedulable_detail: raw.unschedulable?.detail ?? null,
      unschedulable_at: raw.unschedulable?.at ?? null,
      unschedulable_pause_until: raw.unschedulable?.pause_until ?? null,
      unschedulable_upstream_reason: raw.unschedulable?.upstream_reason ?? null,
      unschedulable_validation_url: raw.unschedulable?.validation_url ?? null,
      unschedulable_appeal_url: raw.unschedulable?.appeal_url ?? null,
      auto_stop: raw.auto_stop ?? null,
      subscription_expires_at: raw.subscription_expires_at,
    }
  }

  function get(envId) {
    if (!envId) {
      return formatRawEntry({})
    }
    const raw = pruneExpired(envId)
    return formatRawEntry(raw)
  }

  function resolved(envId) {
    const raw = get(envId)
    const globalConfig = getConfig()
    return formatResolvedEntry(raw, globalConfig)
  }

  /**
   * Read the prefs map and global config once for batch inventory projection,
   * avoiding O(N) `SettingsRepo.get()` / `structuredClone` calls per panel poll.
   */
  function snapshot() {
    const store = readAll()
    const globalConfig = getConfig()
    let mutated = false
    for (const [envId, rawEntry] of Object.entries(store)) {
      if (rawEntry && typeof rawEntry === 'object' && transientMarkExpired(rawEntry.unschedulable)) {
        const entry = sanitizeEntry(rawEntry)
        delete entry.unschedulable
        if (Object.keys(entry).length > 0) store[envId] = entry
        else delete store[envId]
        mutated = true
      }
    }
    if (mutated) writeAll(store)
    const getFromSnap = (envId) => {
      if (!envId) return formatRawEntry({})
      return formatRawEntry(sanitizeEntry(store[envId]))
    }
    const resolvedFromSnap = (envId) => formatResolvedEntry(getFromSnap(envId), globalConfig)
    return {
      globalConfig,
      getConfig: () => globalConfig,
      get: getFromSnap,
      resolved: resolvedFromSnap,
    }
  }

  function patch(envId, update = {}) {
    if (!envId) return resolved(envId)
    const store = readAll()
    const current = sanitizeEntry(store[envId])
    if (Object.hasOwn(update, 'schedulable')) {
      if (update.schedulable === false) {
        current.schedulable = false
      } else {
        delete current.schedulable
        // Explicit operator re-enable clears system unschedulable state (mirrors Codex schedule-state).
        delete current.unschedulable
        if (current.auto_stop?.state === 'pending') delete current.auto_stop
      }
    }
    if (Object.hasOwn(update, 'unschedulable')) {
      if (update.unschedulable == null) {
        delete current.unschedulable
        if (current.auto_stop?.state === 'pending') delete current.auto_stop
      } else if (isTransientUnschedulableReason(update.unschedulable?.reason)) {
        // Transient faults (502 / quota pause) stay in Rust cooldown/quota telemetry; never persist as unschedulable.
        if (transientMarkExpired(current.unschedulable)) delete current.unschedulable
      } else {
        const sanitized = sanitizeUnschedulable({
          at: new Date(now()).toISOString(),
          ...update.unschedulable,
        })
        if (sanitized) current.unschedulable = sanitized
        else delete current.unschedulable
      }
    }
    if (Object.hasOwn(update, 'auto_stop')) {
      if (update.auto_stop == null) {
        delete current.auto_stop
      } else {
        const sanitized = sanitizeAutoStop(update.auto_stop)
        if (sanitized) current.auto_stop = sanitized
        else delete current.auto_stop
      }
    }
    if (Object.hasOwn(update, 'schedule_level')) {
      const parsed = parseGeminiScheduleLevel(update.schedule_level)
      if (!parsed.ok) {
        const err = new Error('调度优先级必须为 1–10 的整数或自动')
        err.code = 'gemini_invalid_schedule_level'
        err.status = 400
        throw err
      }
      if (parsed.value != null) current.schedule_level = parsed.value
      else delete current.schedule_level
    }
    if (Object.hasOwn(update, 'weight')) {
      const parsed = parseGeminiWeight(update.weight)
      if (!parsed.ok) {
        const err = new Error('权重必须为 1–100 的整数或 null')
        err.code = 'gemini_invalid_weight'
        err.status = 400
        throw err
      }
      if (parsed.value != null) current.weight = parsed.value
      else delete current.weight
    }
    if (Object.hasOwn(update, 'display_name')) {
      const parsed = parseGeminiDisplayName(update.display_name)
      if (!parsed.ok) {
        const err = new Error('环境名称长度不能超过 80 个字符')
        err.code = 'gemini_invalid_name'
        err.status = 400
        throw err
      }
      if (parsed.value != null) current.display_name = parsed.value
      else delete current.display_name
    }
    if (Object.hasOwn(update, 'slot_code')) {
      const parsed = parseGeminiSlotCode(update.slot_code)
      if (parsed.ok && parsed.value != null) current.slot_code = parsed.value
      else delete current.slot_code
    }
    if (Object.hasOwn(update, 'slot_seq')) {
      const parsed = parseGeminiSlotSeq(update.slot_seq)
      if (parsed.ok && parsed.value != null) current.slot_seq = parsed.value
      else delete current.slot_seq
    }
    if (Object.hasOwn(update, 'telemetry_enabled')) {
      const parsed = parseGeminiTelemetryEnabled(update.telemetry_enabled)
      if (!parsed.ok) {
        const err = new Error('telemetry_enabled 必须为布尔值或 null')
        err.code = 'invalid_request'
        err.status = 400
        throw err
      }
      if (typeof parsed.value === 'boolean') current.telemetry_enabled = parsed.value
      else delete current.telemetry_enabled
    }
    if (Object.hasOwn(update, 'subscription_expires_at')) {
      const parsed = parseSubscriptionExpiresAt(update.subscription_expires_at)
      if (!parsed.ok) {
        const err = new Error(parsed.error)
        err.code = 'invalid_subscription_expires_at'
        err.status = 400
        throw err
      }
      if (parsed.value != null) {
        current.subscription_expires_at = parsed.value
        if (Object.hasOwn(update, 'subscription_expires_account')) {
          const acct = normalizeSubscriptionAccountKey(update.subscription_expires_account)
          if (acct) current.subscription_expires_account = acct
          else delete current.subscription_expires_account
        }
      } else {
        delete current.subscription_expires_at
        delete current.subscription_expires_account
      }
    }
    if (Object.keys(current).length > 0) store[envId] = current
    else delete store[envId]
    writeAll(store)
    return resolved(envId)
  }

  function markUnschedulable(envId, reason, detail = '', extra = {}) {
    if (!envId) return resolved(envId)
    const normalized = String(reason || '')
      .trim()
      .toLowerCase()
    if (!normalized || isTransientUnschedulableReason(normalized)) {
      return resolved(envId)
    }
    return patch(envId, {
      unschedulable: {
        reason: normalized,
        detail: typeof detail === 'string' ? detail : '',
        at: new Date(now()).toISOString(),
        ...extra,
      },
    })
  }

  function clearUnschedulable(envId) {
    if (!envId) return resolved(envId)
    const store = readAll()
    const current = sanitizeEntry(store[envId])
    const hadPendingAutoStop = current.auto_stop?.state === 'pending'
    if (!current.unschedulable && !hadPendingAutoStop) return resolved(envId)
    delete current.unschedulable
    if (hadPendingAutoStop) delete current.auto_stop
    if (Object.keys(current).length > 0) store[envId] = current
    else delete store[envId]
    writeAll(store)
    return resolved(envId)
  }

  function setAutoStop(envId, autoStop) {
    if (!envId) return resolved(envId)
    return patch(envId, { auto_stop: autoStop })
  }

  function clearAutoStop(envId) {
    if (!envId) return resolved(envId)
    return patch(envId, { auto_stop: null })
  }

  function remove(envId) {
    if (!envId) return
    const store = readAll()
    if (!Object.hasOwn(store, envId)) return
    delete store[envId]
    writeAll(store)
  }

  return {
    get,
    resolved,
    snapshot,
    getConfig,
    patchConfig,
    all() {
      const store = readAll()
      for (const envId of Object.keys(store)) pruneExpired(envId)
      return readAll()
    },
    patch,
    markUnschedulable,
    clearUnschedulable,
    setAutoStop,
    clearAutoStop,
    remove,
  }
}

/**
 * Merge persisted `slot_code` / `slot_seq` from `gemini_slot_prefs` onto Gemini
 * environment snapshots before running `slotRegistry.backfillSlots(...)` so
 * Pass 1 preserves deterministic `g-XX` numbers even if `slot_identities` is rebuilt.
 */
export function mergeGeminiSlotPrefsIntoEnvs(environments, slotPrefs) {
  if (!Array.isArray(environments) || !environments.length || !slotPrefs) return environments || []
  const allPrefs = typeof slotPrefs.all === 'function' ? slotPrefs.all() : null
  return environments.map((env) => {
    if (!env?.id) return env
    const pref = allPrefs ? allPrefs[env.id] : slotPrefs.get?.(env.id)
    const code = parseGeminiSlotCode(pref?.slot_code)
    const seq = parseGeminiSlotSeq(pref?.slot_seq)
    const slotCode = env.slot_code || (code.ok ? code.value : null)
    const slotSeq = Number.isSafeInteger(env.slot_seq) && env.slot_seq >= 1 ? env.slot_seq : seq.ok ? seq.value : null
    if (!slotCode && slotSeq == null) return env
    return {
      ...env,
      ...(slotCode ? { slot_code: slotCode } : {}),
      ...(slotSeq != null ? { slot_seq: slotSeq } : {}),
    }
  })
}

/**
 * Idempotently persist missing or updated `slot_code` / `slot_seq` from
 * `slotRegistry` back into `gemini_slot_prefs` (0 writes when already synced).
 */
export function syncGeminiSlotPrefsFromRegistry(environments, slotRegistry, slotPrefs) {
  if (!Array.isArray(environments) || !slotRegistry || !slotPrefs?.patch) {
    return { checked: 0, updated: 0 }
  }
  const allPrefs = typeof slotPrefs.all === 'function' ? slotPrefs.all() : null
  let checked = 0
  let updated = 0
  for (const env of environments) {
    if (!env?.id) continue
    checked += 1
    const ident = slotRegistry.resolveSlotIdentity?.(env.id) || slotRegistry.getByRawId?.(env.id) || null
    const nextCode = typeof ident?.slot_code === 'string' && ident.slot_code.trim() ? ident.slot_code.trim() : null
    const nextSeq = Number.isSafeInteger(ident?.slot_seq) && ident.slot_seq >= 1 ? ident.slot_seq : null
    if (!nextCode && nextSeq == null) continue
    const cur = allPrefs ? allPrefs[env.id] || {} : slotPrefs.get?.(env.id) || {}
    const codeChanged = Boolean(nextCode) && cur.slot_code !== nextCode
    const seqChanged = nextSeq != null && cur.slot_seq !== nextSeq
    if (!codeChanged && !seqChanged) continue
    const update = {}
    if (codeChanged) update.slot_code = nextCode
    if (seqChanged) update.slot_seq = nextSeq
    slotPrefs.patch(env.id, update)
    updated += 1
  }
  return { checked, updated }
}
