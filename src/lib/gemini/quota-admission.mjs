import {
  classifyAntigravityModel,
  indexAccountModelCatalog,
  resolveUpstreamModel,
  parseAntigravityModelSpec,
  quotaGroupForModel,
  stripAntigravityPrefix,
} from './model-catalog.mjs'

const list = (value) => (Array.isArray(value) ? value : [])
const modelSpec = (id) =>
  parseAntigravityModelSpec(stripAntigravityPrefix(String(id || '').replace(/^models\//i, '')).toLowerCase())

function matchesModel(quotaModel, resolved) {
  if (typeof quotaModel !== 'string' || !quotaModel.trim()) return false
  const quota = modelSpec(quotaModel)
  return [resolved.upstreamModel, resolved.publicId].some((id) => {
    if (!id) return false
    const model = modelSpec(id)
    return (
      quota.base === model.base &&
      (!quota.impliedEffort || quota.impliedEffort === (model.impliedEffort || resolved.resolvedEffort))
    )
  })
}

function parseResetMs(resetAt) {
  if (typeof resetAt !== 'string' || !resetAt.trim()) return NaN
  const ms = Date.parse(resetAt)
  // Protobuf zero timestamps (e.g. `1970-01-01T00:00:00Z`) mean "window not started / no reset".
  return Number.isFinite(ms) && ms > 0 ? ms : NaN
}

const DEDICATED_QUOTA_RE = /(?:^|[^a-z0-9])(?:3p|third[ _-]party|anthropic|openai|claude|gpt|argon)(?:[^a-z0-9]|$)/i

const LONG_HORIZON_WINDOW_MS = 6 * 60 * 60 * 1000

function isSharedGeminiWindow(win, period) {
  const id = String(win?.id || '')
  if (id === `gemini-${period}`) return true
  const groupName = String(win?.groupName || win?.group || '')
  return !DEDICATED_QUOTA_RE.test(groupName) && !DEDICATED_QUOTA_RE.test(id)
}

function iterQuotaGroupWindows(quotaGroups) {
  const out = []
  for (const quotaGroup of list(quotaGroups)) {
    if (!quotaGroup || typeof quotaGroup !== 'object') continue
    if (Array.isArray(quotaGroup.windows)) {
      const groupName = typeof quotaGroup.name === 'string' ? quotaGroup.name : ''
      for (const win of quotaGroup.windows) {
        if (!win || typeof win !== 'object') continue
        out.push({
          ...win,
          groupName,
          period: win.period || win.window || null,
        })
      }
      continue
    }
    if (typeof quotaGroup.id === 'string' && quotaGroup.id) {
      out.push({
        ...quotaGroup,
        groupName: typeof quotaGroup.group === 'string' ? quotaGroup.group : '',
        period: quotaGroup.period || quotaGroup.window || null,
      })
    }
  }
  return out
}

function normalizeWindowPeriod(window) {
  const raw = String(window?.period || window?.window || '')
    .trim()
    .toLowerCase()
  if (raw === '5h' || raw === 'weekly') return raw
  const id = String(window?.id || '').toLowerCase()
  if (id.endsWith('-5h')) return '5h'
  if (id.endsWith('-weekly')) return 'weekly'
  return null
}

function isValidFraction(value) {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 && value <= 1
}

function summarizeGroupWindows(account, now) {
  const all = iterQuotaGroupWindows(account?.quota_groups)
  const current = []
  for (const win of all) {
    const period = normalizeWindowPeriod(win)
    if (!period) continue
    if (!isValidFraction(win.remaining_fraction)) continue
    const resetMs = parseResetMs(win.reset_at)
    if (Number.isFinite(resetMs) && resetMs <= now) continue
    current.push({
      id: win.id || null,
      groupName: win.groupName || '',
      period,
      remaining_fraction: win.remaining_fraction,
      reset_at: Number.isFinite(resetMs) ? win.reset_at : null,
      resetMs,
    })
  }
  const pickShared = (period) => {
    const entries = current.filter((entry) => entry.period === period && isSharedGeminiWindow(entry, period))
    if (!entries.length) return null
    const preferred = entries.find((entry) => entry.id === `gemini-${period}`)
    if (preferred) {
      return { remaining_fraction: preferred.remaining_fraction, reset_at: preferred.reset_at }
    }
    let tightest = null
    for (const entry of entries) {
      if (
        !tightest ||
        entry.remaining_fraction < tightest.remaining_fraction ||
        (entry.remaining_fraction === tightest.remaining_fraction && !tightest.reset_at && entry.reset_at)
      ) {
        tightest = entry
      }
    }
    return tightest ? { remaining_fraction: tightest.remaining_fraction, reset_at: tightest.reset_at } : null
  }
  return {
    current,
    five_hour: pickShared('5h'),
    weekly: pickShared('weekly'),
  }
}

/**
 * Shared Gemini 5h / weekly quota windows (never polluted by dedicated 3P or Argon buckets).
 * Mirrors frontend `geminiQuotaWindows` as the backend SSOT for panel summaries and scheduler telemetry.
 */
export function geminiSharedWindowQuotas(account, now = Date.now()) {
  if (!account || typeof account !== 'object') {
    return { five_hour: null, weekly: null }
  }
  const rawGroups = list(account.quota_groups)
  const groupSummary = summarizeGroupWindows(account, now)
  if (groupSummary.five_hour && groupSummary.weekly) {
    return { five_hour: groupSummary.five_hour, weekly: groupSummary.weekly }
  }
  const hasSharedGroupWindows = iterQuotaGroupWindows(rawGroups).some((win) => {
    const period = normalizeWindowPeriod(win)
    return period ? isSharedGeminiWindow(win, period) : false
  })
  const catalogIndex = indexAccountModelCatalog(account)
  const sharedQuotas = list(account.quotas).filter((quota) => {
    if (!quota || !isValidFraction(quota.remaining_fraction)) return false
    const resetMs = parseResetMs(quota.reset_at)
    if (Number.isFinite(resetMs) && resetMs <= now) return false
    if (!rawGroups.length) return true
    if (!hasSharedGroupWindows) return false
    const entry = catalogIndex.get(quota.model)
    if (entry) return entry.quota_group === 'gemini'
    return /^gemini-/i.test(String(quota.model || '')) && !DEDICATED_QUOTA_RE.test(String(quota.model || ''))
  })
  const pickTightest = (entries) => {
    let tightest = null
    for (const entry of entries) {
      const resetMs = parseResetMs(entry.reset_at)
      const resetAt = Number.isFinite(resetMs) ? entry.reset_at : null
      if (
        !tightest ||
        entry.remaining_fraction < tightest.remaining_fraction ||
        (entry.remaining_fraction === tightest.remaining_fraction && !tightest.reset_at && resetAt)
      ) {
        tightest = { remaining_fraction: entry.remaining_fraction, reset_at: resetAt }
      }
    }
    return tightest
  }
  const longHorizon = sharedQuotas.filter((entry) => {
    const resetMs = parseResetMs(entry.reset_at)
    return Number.isFinite(resetMs) && resetMs - now > LONG_HORIZON_WINDOW_MS
  })
  return {
    five_hour: groupSummary.five_hour ?? pickTightest(sharedQuotas),
    weekly: groupSummary.weekly ?? pickTightest(longHorizon),
  }
}

/** Authoritative quota admission only: never mutate account switches or model cooldowns. */
function applicableQuotaWindows(account, resolved) {
  const group =
    resolved.quotaGroup || quotaGroupForModel(resolved.upstreamModel || resolved.publicId, resolved.provider)
  const applicableGroups = new Set([group])
  // The common Gemini bucket also covers Argon; its dedicated bucket is an additional limit.
  if (group === 'gemini-argon-wtu') applicableGroups.add('gemini')
  const windows = list(account?.quotas).filter((q) => q && matchesModel(q.model, resolved))
  for (const window of iterQuotaGroupWindows(account?.quota_groups)) {
    const match = /^(gemini-argon-wtu|gemini|3p)-(5h|weekly)$/.exec(window?.id)
    if (match && applicableGroups.has(match[1])) windows.push(window)
  }
  return windows
}

export function evaluateGeminiQuota(account, resolved, now = Date.now()) {
  const windows = applicableQuotaWindows(account, resolved)
  const exhausted = windows.filter((window) => {
    // Missing/null/strings/invalid fractions are unknown, not evidence of exhaustion.
    if (window.remaining_fraction !== 0) return false
    const reset = parseResetMs(window.reset_at)
    return !Number.isFinite(reset) || reset > now
  })
  const resets = exhausted.map((window) => parseResetMs(window.reset_at))
  // Every exhausted window must recover before this account can serve the model.
  const resetAt = resets.length && resets.every(Number.isFinite) ? Math.max(...resets) : null
  return { exhausted: exhausted.length > 0, resetAt }
}

export function quotaRetryAfter(states, now = Date.now()) {
  const resets = states.map((state) => state.resetAt).filter((reset) => Number.isFinite(reset) && reset > now)
  return resets.length ? Math.max(1, Math.ceil((Math.min(...resets) - now) / 1000)) : null
}

// Keep the scheduler projection minimal; never forward account identity/credentials.
export function projectGeminiQuotaAccount(account) {
  const catalog = Array.isArray(account?.model_catalog)
    ? account.model_catalog
    : account?.catalogIndex instanceof Map
      ? [...account.catalogIndex].map(([id, meta]) => ({ id, ...meta }))
      : []
  return {
    ...(typeof account?.state === 'string' && account.state ? { state: account.state } : {}),
    ...(typeof account?.eligibility === 'string' && account.eligibility ? { eligibility: account.eligibility } : {}),
    ...(typeof account?.ineligible === 'boolean' ? { ineligible: account.ineligible } : {}),
    ...(typeof account?.checked_at === 'string' && account.checked_at ? { checked_at: account.checked_at } : {}),
    quotas: list(account?.quotas)
      .filter(Boolean)
      .map(({ model, remaining_fraction, reset_at }) => ({ model, remaining_fraction, reset_at })),
    quota_groups: list(account?.quota_groups)
      .filter(Boolean)
      .map((group) =>
        Array.isArray(group.windows)
          ? {
              windows: list(group.windows)
                .filter(Boolean)
                .map(({ id, period, window: winPeriod, remaining_fraction, reset_at }) => ({
                  id,
                  period: period || winPeriod,
                  remaining_fraction,
                  reset_at,
                })),
            }
          : {
              windows: [
                {
                  id: group.id,
                  period: group.period || group.window,
                  remaining_fraction: group.remaining_fraction,
                  reset_at: group.reset_at,
                },
              ],
            },
      ),
    model_catalog: catalog.filter(Boolean).map(({ id, provider, quota_group }) => ({ id, provider, quota_group })),
  }
}

// The agy `/usage` probe refreshes only account-wide quota_groups (and stamps
// checked_at), leaving per-model `quotas` from the last model fetch in place. For an
// idle account those leftovers keep a reset time that has already passed, which would
// make every model "unknown" although the fresh group windows cover it. Once a fresh
// group window applies, an expired per-model leftover is superseded, not unknown.
function supersededModelQuotasDropped(windows, isAgyUsage, now) {
  if (!isAgyUsage || !windows.some((window) => !('model' in window))) return windows
  return windows.filter((window) => {
    if (!('model' in window)) return true
    const reset = parseResetMs(window.reset_at)
    return !Number.isFinite(reset) || reset > now
  })
}

const DEFAULT_STALE_AFTER_MS = 3_600_000

/** Account-wide panel view of the same model admission decision; input models are policy-filtered. */
export function summarizeGeminiQuota(account, enabledModels, now = Date.now(), options = {}) {
  const catalogIndex = indexAccountModelCatalog(account)
  const models = [...new Set(list(enabledModels).filter((model) => typeof model === 'string'))]
  const accountModels = list(account?.models).filter((model) => typeof model === 'string')
  const candidatePool = accountModels.length ? [...new Set([...accountModels, ...models])] : models
  const isAgyUsage = account?.usage_source === 'agy_usage'
  const rawTimestamp = account?.usage_probed_at || account?.data_at || account?.checked_at
  const at = typeof rawTimestamp === 'string' ? Date.parse(rawTimestamp) : NaN
  const rawStaleAfter = Number(options?.staleAfterMs)
  const staleAfterMs = Number.isFinite(rawStaleAfter) && rawStaleAfter > 0 ? rawStaleAfter : DEFAULT_STALE_AFTER_MS
  // One hour is the default maximum account-check interval (overridable via `staleAfterMs`).
  // A stale snapshot is not fresh capacity evidence.
  // Existing zero-limit admission remains authoritative until reset/refresh; expose that separately from freshness.
  const snapshotState =
    !Number.isFinite(at) || at > now
      ? 'unknown'
      : now - at > staleAfterMs || ['error', 'reauth_required'].includes(account?.state)
        ? 'stale'
        : 'fresh'
  const states = []
  const seenPublicIds = new Set()
  for (const raw of models) {
    const hint = catalogIndex.get(raw)
    const classified = classifyAntigravityModel(raw, hint?.provider, hint?.quota_group)
    if (seenPublicIds.has(classified.public_id)) continue
    const resolved = resolveUpstreamModel(classified.public_id, candidatePool, { catalogIndex })
    if (!resolved) continue
    if (seenPublicIds.has(resolved.publicId)) continue
    seenPublicIds.add(classified.public_id)
    seenPublicIds.add(resolved.publicId)
    const state = evaluateGeminiQuota(account, resolved, now)
    const windows = supersededModelQuotasDropped(applicableQuotaWindows(account, resolved), isAgyUsage, now)
    // Admission can remain open while quota data is incomplete. Every supplied
    // applicable window must be current and known before the panel claims availability.
    const known =
      windows.length > 0 &&
      windows.every((window) => {
        const fraction = window.remaining_fraction
        const reset = parseResetMs(window.reset_at)
        return isValidFraction(fraction) && (!Number.isFinite(reset) || reset > now)
      })
    states.push({ model: resolved.publicId, ...state, known })
  }
  const exhausted = states.filter((state) => state.exhausted)
  const knownAvailable = states.filter((state) => !state.exhausted && state.known)
  const unknown = states.filter((state) => !state.exhausted && !state.known)
  const resets = exhausted.map((s) => s.resetAt).filter((t) => Number.isFinite(t) && t > now)
  const groupSummary = isAgyUsage ? summarizeGroupWindows(account, now) : null
  const agyWindows = groupSummary?.current || []
  const agyExhausted = agyWindows.filter((w) => w.remaining_fraction === 0)
  const agyAvailable = agyWindows.filter((w) => w.remaining_fraction > 0)
  const agyResets = agyExhausted.map((w) => w.resetMs).filter((t) => Number.isFinite(t) && t > now)

  let state
  if (states.length) {
    state =
      exhausted.length === states.length
        ? 'exhausted'
        : exhausted.length
          ? 'partial'
          : snapshotState !== 'fresh' || !knownAvailable.length
            ? 'unknown'
            : 'available'
  } else if (isAgyUsage && agyWindows.length) {
    state =
      agyExhausted.length === agyWindows.length
        ? 'exhausted'
        : agyExhausted.length
          ? 'partial'
          : snapshotState === 'fresh' && agyAvailable.length > 0
            ? 'available'
            : 'unknown'
  } else {
    state = 'unknown'
  }

  const effectiveResets = resets.length ? resets : agyResets
  const windowReadout =
    isAgyUsage && (groupSummary?.five_hour || groupSummary?.weekly)
      ? {
          ...(groupSummary.five_hour ? { five_hour: groupSummary.five_hour } : {}),
          ...(groupSummary.weekly ? { weekly: groupSummary.weekly } : {}),
        }
      : null

  return {
    state,
    model_count: states.length,
    ...(knownAvailable.length ? { available_count: knownAvailable.length } : {}),
    exhausted_models: exhausted.map((s) => s.model),
    unknown_count: unknown.length,
    ...(unknown.length ? { unknown_models: unknown.map((s) => s.model) } : {}),
    ...(windowReadout ? { windows: windowReadout } : {}),
    // Earliest known opportunity for any candidate; other models may recover later.
    reset_at: effectiveResets.length ? new Date(Math.min(...effectiveResets)).toISOString() : null,
    checked_at: Number.isFinite(at) ? new Date(at).toISOString() : null,
    snapshot_state: snapshotState,
  }
}
