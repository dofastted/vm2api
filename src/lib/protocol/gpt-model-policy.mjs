/**
 * GPT catalog. Separate settings key from Claude model_policy.
 * Live ids from ChatGPT sync; seed is empty-catalog fallback.
 */
import { SettingsRepo } from '../db/repos/settings-repo.mjs'
import { isGptSeriesId, isSyncableGptCatalogId } from './gpt-ids.mjs'
import { IMAGE_TOOL_MODELS, canonicalImageToolModel } from './image-tool-models.mjs'

const SETTINGS_KEY = 'gpt_model_policy'

export const GPT_REASONING_EFFORT_ORDER = Object.freeze(['none', 'low', 'medium', 'high', 'xhigh', 'max', 'ultra'])
const GPT_REASONING_EFFORT_RANK = new Map(GPT_REASONING_EFFORT_ORDER.map((value, index) => [value, index]))

/** Generation of the static fallback catalog below. Stored policies without the field are gen 1. */
export const GPT_SEED_VERSION = 2

/**
 * Ids each seed generation added over the previous one. The load-time migration touches only
 * these, instead of merging the whole seed: a blanket merge would resurrect older seed models
 * that an upstream sync legitimately dropped from the account catalog.
 */
const SEED_ADDITIONS = Object.freeze({
  2: Object.freeze(['gpt-6.2-astra', 'gpt-6.2-sol']),
})

const CAP_GPT = {
  context_window: 272000,
  supports_1m: false,
  thinking_mode: 'enabled_only',
  supports_adaptive: false,
  requires_adaptive: false,
  supports_interleaved: false,
  supports_effort: false,
  supports_context_management: false,
}

function entry(id, extra = {}) {
  return {
    id,
    display_name: extra.display_name || extra.label || id,
    family: 'codex',
    enabled: extra.enabled !== false,
    sort: extra.sort || 80,
    capabilities: extra.capabilities || { ...CAP_GPT },
    params: extra.params || { max_tokens_default: 16384, max_tokens_cap: 128000 },
    aliases: extra.aliases || [],
    expose_fast: extra.expose_fast === true,
  }
}

function bareModelId(model) {
  const raw = String(model || '').trim()
  if (!raw) return ''
  return raw.split('/').filter(Boolean).pop() || raw
}

function exactPolicyRow(model) {
  if (!loaded) loadGptModelPolicy()
  const id = bareModelId(model).toLowerCase()
  if (!id) return null
  const entry = Object.entries(policy.models || {}).find(([candidate]) => candidate.toLowerCase() === id)
  return entry ? entry[1] : null
}

/** Return upstream-declared GPT effort levels, or null when the catalog has no facts. */
export function gptReasoningLevels(model) {
  const levels = exactPolicyRow(model)?.catalog?.supported_reasoning_levels
  if (!Array.isArray(levels)) return null
  const out = []
  for (const raw of levels) {
    const value = String(raw || '')
      .trim()
      .toLowerCase()
    if (GPT_REASONING_EFFORT_RANK.has(value) && !out.includes(value)) out.push(value)
  }
  return out.length ? out.sort((a, b) => GPT_REASONING_EFFORT_RANK.get(a) - GPT_REASONING_EFFORT_RANK.get(b)) : null
}

/**
 * Map a requested GPT effort to the closest level declared by the upstream
 * catalog. Unknown catalogs keep the caller's value for compatibility.
 */
export function resolveGptReasoningEffort(model, raw, { useDefault = false } = {}) {
  const requested = String(raw || '')
    .trim()
    .toLowerCase()
  const row = exactPolicyRow(model)
  const catalog = row?.catalog
  const levels = gptReasoningLevels(model)
  const fallback = String(catalog?.default_reasoning_level || '')
    .trim()
    .toLowerCase()
  const input = requested || (useDefault ? fallback : '')
  if (!input || input === 'off')
    return { requested: input || null, actual: input === 'off' ? 'none' : null, mapped: false }
  if (!GPT_REASONING_EFFORT_RANK.has(input) || !levels) {
    return { requested: input, actual: input, mapped: false }
  }
  if (levels.includes(input)) return { requested: input, actual: input, mapped: false }
  const rank = GPT_REASONING_EFFORT_RANK.get(input)
  let actual = levels[0]
  let bestDistance = Infinity
  for (const level of levels) {
    const distance = Math.abs(GPT_REASONING_EFFORT_RANK.get(level) - rank)
    if (
      distance < bestDistance ||
      (distance === bestDistance && GPT_REASONING_EFFORT_RANK.get(level) > GPT_REASONING_EFFORT_RANK.get(actual))
    ) {
      actual = level
      bestDistance = distance
    }
  }
  return { requested: input, actual, mapped: true }
}

function exactPolicyModelId(id) {
  const lower = String(id || '')
    .trim()
    .toLowerCase()
  if (!lower) return null
  return Object.keys(policy.models || {}).find((candidate) => candidate.toLowerCase() === lower) || null
}

function hasPriorityTier(row) {
  return (
    Array.isArray(row?.catalog?.service_tiers) &&
    row.catalog.service_tiers.some((tier) => tier && typeof tier === 'object' && tier.id === 'priority')
  )
}

/** Resolve the generated `<model>-fast` alias without treating it as a catalog id. */
export function resolveGptFastAlias(model) {
  if (!loaded) loadGptModelPolicy()
  const alias = bareModelId(model)
  if (!/^gpt-/i.test(alias) || !/-fast$/i.test(alias)) return { kind: 'normal', model: alias }

  const actualId = exactPolicyModelId(alias)
  if (actualId) return { kind: 'actual', model: actualId }

  const baseId = alias.replace(/-fast$/i, '')
  const baseIdExact = exactPolicyModelId(baseId)
  const base = baseIdExact ? policy.models?.[baseIdExact] : null
  if (!baseIdExact || !base) {
    return { kind: 'unavailable', alias, reason: 'base_missing' }
  }
  if (base.enabled === false) return { kind: 'unavailable', alias, reason: 'base_disabled', base: baseIdExact }
  if (base.expose_fast !== true) return { kind: 'unavailable', alias, reason: 'not_exposed', base: baseIdExact }
  if (!hasPriorityTier(base)) return { kind: 'unavailable', alias, reason: 'priority_missing', base: baseIdExact }
  return { kind: 'fast', alias, base: baseIdExact, service_tier: 'priority' }
}

export function isGptFastAliasAvailable(model) {
  return resolveGptFastAlias(model).kind === 'fast'
}

export function listGptFastAliases({ mappingKeys = [] } = {}) {
  if (!loaded) loadGptModelPolicy()
  const actualIds = new Set(Object.keys(policy.models || {}).map((id) => id.toLowerCase()))
  const mapped = new Set(
    (Array.isArray(mappingKeys) ? mappingKeys : []).map((id) => bareModelId(id).toLowerCase()).filter(Boolean),
  )
  return Object.entries(policy.models || {})
    .filter(([id, row]) => {
      const alias = `${id}-fast`.toLowerCase()
      return (
        /^gpt-/i.test(id) &&
        row?.enabled !== false &&
        row?.expose_fast === true &&
        hasPriorityTier(row) &&
        !actualIds.has(alias) &&
        !mapped.has(alias)
      )
    })
    .map(([id, row]) => ({
      id: `${id}-fast`,
      display_name: `${row.display_name || id} Fast`,
      family: 'codex',
      enabled: true,
      source: 'gpt-model-policy',
      alias_of: id,
      service_tier: 'priority',
    }))
}

/** Known image model ids only; `enabled` must be a boolean. Unlisted ids keep `base`. */
function normalizeImageTools(raw, base = null) {
  const out = {}
  for (const model of IMAGE_TOOL_MODELS) {
    out[model.id] = { enabled: base?.[model.id]?.enabled !== false }
  }
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return out
  for (const [id, row] of Object.entries(raw)) {
    const canonical = canonicalImageToolModel(id)
    if (canonical && typeof row?.enabled === 'boolean') out[canonical] = { enabled: row.enabled }
  }
  return out
}

export function seedGptPolicy() {
  const models = {}
  for (const [id, extra] of [
    ['gpt-6.2-astra', { display_name: 'GPT-6.2 Astra', sort: 62 }],
    ['gpt-6.2-sol', { display_name: 'GPT-6.2 Sol', sort: 63 }],
    ['gpt-6-astra', { display_name: 'GPT-6 Astra', sort: 66 }],
    ['gpt-6.1-sol', { display_name: 'GPT-6.1 Sol', sort: 67 }],
    [
      'gpt-6.1-terra',
      { display_name: 'GPT-6.1 Terra', sort: 68, capabilities: { ...CAP_GPT, context_window: 500000 } },
    ],
    ['gpt-6-sol', { display_name: 'GPT-6 Sol', sort: 70 }],
    ['gpt-6-luna', { display_name: 'GPT-6 Luna', sort: 71 }],
    ['gpt-5.6-sol', { display_name: 'GPT-5.6 Sol', sort: 73 }],
    ['gpt-5.6-terra', { display_name: 'GPT-5.6 Terra', sort: 74 }],
    ['gpt-5.6-luna', { display_name: 'GPT-5.6 Luna', sort: 75 }],
    ['gpt-5.5', { display_name: 'GPT-5.5', sort: 77 }],
    ['gpt-5.4', { display_name: 'GPT-5.4', sort: 80, aliases: ['codex'] }],
    ['gpt-5.4-mini', { display_name: 'GPT-5.4 Mini', sort: 81 }],
    ['gpt-5.3-codex', { display_name: 'GPT-5.3 Codex', sort: 82 }],
  ]) {
    models[id] = entry(id, extra)
  }
  return {
    version: 1,
    seed_version: GPT_SEED_VERSION,
    updated_at: new Date().toISOString(),
    source: 'seed',
    platform: 'openai',
    models,
    image_tools: normalizeImageTools(null),
  }
}

/** Seed ids that ship enabled. Computed from the seed so the two never drift apart. */
function seedDefaultEnabledIds() {
  const out = new Set()
  for (const [id, row] of Object.entries(seedGptPolicy().models || {})) {
    if (row?.enabled !== false) out.add(id.toLowerCase())
  }
  return out
}

let policy = seedGptPolicy()
let loaded = false

function persist() {
  try {
    new SettingsRepo().set(SETTINGS_KEY, policy)
  } catch (e) {
    console.warn('[gpt-model-policy] persist failed', e?.message || e)
  }
}

/**
 * One-shot backfill of the ids a newer seed generation introduced, guarded by `seed_version`.
 * A policy already synced from the account catalog (`source: 'codex'`) never merges the seed,
 * so without this a shipped seed addition would stay invisible on every live instance.
 * An id the stored policy already carries keeps its upstream `catalog` facts and only has its
 * `enabled` corrected: before this generation that `false` was the system default for a freshly
 * synced id, not an admin decision, and the two are indistinguishable in the stored data.
 * @returns {boolean} true when the policy changed and must be persisted
 */
function applySeedAdditions(stored) {
  const storedVersion = Number.isSafeInteger(stored?.seed_version) ? stored.seed_version : 1
  // Only reachable with an explicit marker at or past this generation, which the policy spread
  // already carried over. Leave it alone so a rollback/forward cycle cannot re-run the backfill.
  if (storedVersion >= GPT_SEED_VERSION) return false
  const seed = seedGptPolicy()
  for (let version = storedVersion + 1; version <= GPT_SEED_VERSION; version++) {
    for (const id of SEED_ADDITIONS[version] || []) {
      const seedRow = seed.models[id]
      if (!seedRow) continue
      if (policy.models[id]) policy.models[id].enabled = seedRow.enabled !== false
      else policy.models[id] = { ...seedRow }
    }
  }
  policy.seed_version = GPT_SEED_VERSION
  return true
}

export function loadGptModelPolicy({ force = false } = {}) {
  if (loaded && !force) return policy
  try {
    const stored = new SettingsRepo().get(SETTINGS_KEY, null)
    if (stored && typeof stored === 'object' && stored.models && typeof stored.models === 'object') {
      const live = stored.source === 'codex' && Object.keys(stored.models).length
      policy = {
        ...(live ? stored : { ...seedGptPolicy(), ...stored, models: { ...seedGptPolicy().models, ...stored.models } }),
        platform: 'openai',
      }
      policy.models = Object.fromEntries(
        Object.entries(policy.models || {}).map(([id, row]) => [
          id,
          {
            ...(row && typeof row === 'object' ? row : {}),
            id,
            family: 'codex',
            expose_fast: row?.expose_fast === true,
          },
        ]),
      )
      policy.image_tools = normalizeImageTools(stored.image_tools)
      policy.source = policy.source || 'settings'
      if (applySeedAdditions(stored)) persist()
    } else {
      policy = seedGptPolicy()
      persist()
    }
  } catch {
    policy = seedGptPolicy()
  }
  loaded = true
  return policy
}

export function getGptModelPolicy() {
  if (!loaded) loadGptModelPolicy()
  return policy
}

export function saveGptModelPolicy(next) {
  const seed = seedGptPolicy()
  const models = { ...(seed.models || {}) }
  if (next?.models && typeof next.models === 'object') {
    for (const [id, row] of Object.entries(next.models)) {
      if (!isGptSeriesId(id) || !row || typeof row !== 'object') continue
      // Catalog facts come from the upstream sync only; a stale panel draft must not overwrite them.
      const { catalog: _drop, ...edits } = row
      const catalog = policy.models?.[id]?.catalog
      models[id] = {
        ...models[id],
        ...edits,
        id,
        family: 'codex',
        expose_fast: typeof edits.expose_fast === 'boolean' ? edits.expose_fast : models[id]?.expose_fast === true,
      }
      if (catalog) models[id].catalog = catalog
    }
  }
  const currentImageTools = policy.image_tools
  policy = {
    ...seed,
    ...next,
    models,
    image_tools: normalizeImageTools(next?.image_tools, currentImageTools),
    platform: 'openai',
    // The panel body may carry a stale marker; a save never un-applies a seed generation.
    seed_version: GPT_SEED_VERSION,
    updated_at: new Date().toISOString(),
    source: 'panel',
  }
  persist()
  return policy
}
export function listGptPolicyModels() {
  if (!loaded) loadGptModelPolicy()
  return Object.entries(policy.models || {})
    .filter(([id, cfg]) => isGptSeriesId(id) && cfg?.enabled !== false)
    .map(([id, cfg]) => ({ id, ...cfg, family: 'codex' }))
    .sort((a, b) => (a.sort || 80) - (b.sort || 80) || String(a.id).localeCompare(String(b.id)))
}

export function getGptPolicyCatalogIds({ enabledOnly = false } = {}) {
  if (!loaded) loadGptModelPolicy()
  return Object.entries(policy.models || {})
    .filter(([id, cfg]) => isGptSeriesId(id) && (!enabledOnly || cfg?.enabled !== false))
    .map(([id]) => id)
}

export function isGptModelEnabled(id) {
  if (!isGptSeriesId(id)) return false
  if (!loaded) loadGptModelPolicy()
  const row = policy.models?.[id]
  if (row) return row.enabled !== false
  if (policy.source === 'codex' && Object.keys(policy.models || {}).length) return false
  return true
}

/** false = known and disabled; null = not a gateway image model (the upstream decides). */
export function isImageToolModelEnabled(id) {
  const canonical = canonicalImageToolModel(id)
  if (!canonical) return null
  if (!loaded) loadGptModelPolicy()
  return policy.image_tools?.[canonical]?.enabled !== false
}

export function listImageToolModels() {
  if (!loaded) loadGptModelPolicy()
  return IMAGE_TOOL_MODELS.map((model) => ({
    id: model.id,
    display_name: model.display_name,
    snapshots: [...model.snapshots],
    upstream_default: model.upstream_default,
    sort: model.sort,
    enabled: policy.image_tools?.[model.id]?.enabled !== false,
  }))
}

export function resetGptModelPolicy() {
  policy = seedGptPolicy()
  loaded = true
  persist()
  return policy
}

/**
 * Replace the GPT catalog with the live Codex list. Existing rows keep their edits;
 * a GPT id the policy has never seen starts disabled until the admin enables it
 * (GPT has no worker_only mode).
 */
export function syncGptIdsIntoPolicy(ids = [], { displayNameOf = null } = {}) {
  if (!loaded) loadGptModelPolicy()
  const live = []
  const seen = new Set()
  for (const item of ids || []) {
    const id = String(typeof item === 'string' ? item : item?.id || '').trim()
    if (!isSyncableGptCatalogId(id) || seen.has(id.toLowerCase())) continue
    seen.add(id.toLowerCase())
    live.push({
      id,
      display_name: String((typeof item === 'object' && item?.display_name) || '').trim(),
      catalog: typeof item === 'object' && item?.catalog && typeof item.catalog === 'object' ? item.catalog : null,
    })
  }
  if (!live.length) {
    return { ok: true, synced: 0, added: [], ids: listGptPolicyModels().map((m) => m.id) }
  }
  const next = {}
  const added = []
  const seedEnabled = seedDefaultEnabledIds()
  for (const row of live) {
    const prev = policy.models[row.id]
    if (!prev) added.push(row.id)
    next[row.id] = entry(row.id, {
      ...prev,
      // A new catalog ID has no local capability or token-limit evidence yet.
      capabilities: prev?.capabilities || {},
      params: prev?.params || {},
      display_name: row.display_name || prev?.display_name || displayNameOf?.(row.id) || row.id,
      // An id the static fallback catalog ships enabled stays schedulable the moment the
      // account catalog confirms it. An id outside that catalog waits for the admin.
      enabled: prev ? prev.enabled !== false : seedEnabled.has(row.id.toLowerCase()),
      source: 'codex',
    })
    // Upstream catalog facts replace the previous snapshot; a sync without them keeps it.
    const catalog = row.catalog ? { ...row.catalog, synced_at: new Date().toISOString() } : prev?.catalog
    if (catalog) next[row.id].catalog = catalog
  }
  policy = {
    ...policy,
    models: next,
    platform: 'openai',
    updated_at: new Date().toISOString(),
    source: 'codex',
  }
  persist()
  return {
    ok: true,
    synced: live.length,
    added,
    ids: listGptPolicyModels().map((m) => m.id),
  }
}
