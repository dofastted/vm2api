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

/** Authoritative quota admission only: never mutate account switches or model cooldowns. */
function applicableQuotaWindows(account, resolved) {
  const group =
    resolved.quotaGroup || quotaGroupForModel(resolved.upstreamModel || resolved.publicId, resolved.provider)
  const applicableGroups = new Set([group])
  // The common Gemini bucket also covers Argon; its dedicated bucket is an additional limit.
  if (group === 'gemini-argon-wtu') applicableGroups.add('gemini')
  const windows = list(account?.quotas).filter((q) => q && matchesModel(q.model, resolved))
  for (const quotaGroup of list(account?.quota_groups)) {
    for (const window of list(quotaGroup?.windows)) {
      const match = /^(gemini-argon-wtu|gemini|3p)-(5h|weekly)$/.exec(window?.id)
      if (match && applicableGroups.has(match[1])) windows.push(window)
    }
  }
  return windows
}

export function evaluateGeminiQuota(account, resolved, now = Date.now()) {
  const windows = applicableQuotaWindows(account, resolved)
  const exhausted = windows.filter((window) => {
    // Missing/null/strings/invalid fractions are unknown, not evidence of exhaustion.
    if (window.remaining_fraction !== 0) return false
    const reset = typeof window.reset_at === 'string' ? Date.parse(window.reset_at) : NaN
    return !Number.isFinite(reset) || reset > now
  })
  const resets = exhausted.map((window) => (typeof window.reset_at === 'string' ? Date.parse(window.reset_at) : NaN))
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
    quotas: list(account?.quotas)
      .filter(Boolean)
      .map(({ model, remaining_fraction, reset_at }) => ({ model, remaining_fraction, reset_at })),
    quota_groups: list(account?.quota_groups)
      .filter(Boolean)
      .map(({ windows }) => ({
        windows: list(windows)
          .filter(Boolean)
          .map(({ id, period, remaining_fraction, reset_at }) => ({ id, period, remaining_fraction, reset_at })),
      })),
    model_catalog: catalog.filter(Boolean).map(({ id, provider, quota_group }) => ({ id, provider, quota_group })),
  }
}

/** Account-wide panel view of the same model admission decision; input models are policy-filtered. */
export function summarizeGeminiQuota(account, enabledModels, now = Date.now()) {
  const catalogIndex = indexAccountModelCatalog(account)
  const models = [...new Set(list(enabledModels).filter((model) => typeof model === 'string'))]
  const accountModels = list(account?.models).filter((model) => typeof model === 'string')
  const candidatePool = accountModels.length ? [...new Set([...accountModels, ...models])] : models
  const at =
    typeof (account?.data_at || account?.checked_at) === 'string'
      ? Date.parse(account.data_at || account.checked_at)
      : NaN
  // One hour is the maximum configured account-check interval. A stale snapshot is not fresh capacity evidence.
  // Existing zero-limit admission remains authoritative until reset/refresh; expose that separately from freshness.
  const snapshotState =
    !Number.isFinite(at) || at > now
      ? 'unknown'
      : now - at > 3600000 || ['error', 'reauth_required'].includes(account?.state)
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
    const windows = applicableQuotaWindows(account, resolved)
    // Admission can remain open while quota data is incomplete. Every supplied
    // applicable window must be current and known before the panel claims availability.
    const known =
      windows.length > 0 &&
      windows.every((window) => {
        const fraction = window.remaining_fraction
        const reset = Date.parse(window.reset_at || '')
        return (
          typeof fraction === 'number' &&
          Number.isFinite(fraction) &&
          fraction >= 0 &&
          fraction <= 1 &&
          (!Number.isFinite(reset) || reset > now)
        )
      })
    states.push({ model: resolved.publicId, ...state, known })
  }
  const exhausted = states.filter((state) => state.exhausted)
  const unknown = states.filter((state) => !state.exhausted && !state.known)
  const resets = exhausted.map((s) => s.resetAt).filter((t) => Number.isFinite(t) && t > now)
  return {
    state: !states.length
      ? 'unknown'
      : exhausted.length === states.length
        ? 'exhausted'
        : exhausted.length
          ? 'partial'
          : unknown.length || snapshotState !== 'fresh'
            ? 'unknown'
            : 'available',
    model_count: states.length,
    exhausted_models: exhausted.map((s) => s.model),
    unknown_count: unknown.length,
    // Earliest known opportunity for any candidate; other models may recover later.
    reset_at: resets.length ? new Date(Math.min(...resets)).toISOString() : null,
    checked_at: Number.isFinite(at) ? new Date(at).toISOString() : null,
    snapshot_state: snapshotState,
  }
}
