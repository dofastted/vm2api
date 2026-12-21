/**
 * Model capability matrix + availability control.
 * Persisted in settings key "model_policy"; hot-reloaded on PUT.
 *
 * catalog_mode:
 *   policy_only             — console #/models (model-policy) is the catalog (default)
 *   worker_intersect_policy — cache ids ∩ enabled policy entries
 *   worker_only             — ignore policy enabled flags for listing
 */

import { SettingsRepo } from '../db/repos/settings-repo.mjs'
import {
  CONTEXT_1M_BETA,
  DEFAULT_CONTEXT_1M_WHITELIST,
  ensureContext1mBeta,
  normalizeContext1mWhitelist,
  shouldPassContext1m,
  stripClaudeCode1mSuffix,
} from './context-1m.mjs'
import {
  defaultOfficialBetaHeader,
  ensureOauthBeta,
  fullClaudeCodeMimicryBetas,
  HAIKU_BETA_HEADER,
  joinBetas,
} from './claude-code-betas.mjs'
import { reasoningEffortOf } from './log-fields.mjs'

function isCatalogModelId(id) {
  const s = String(id || '')
  if (s.endsWith('-') || s.endsWith('.')) return false
  if (/\.md$/i.test(s)) return false
  if (/^(gpt-[a-z0-9.-]+|codex-[a-z0-9.-]+)$/i.test(s)) return s.split(/[-.]/).length >= 2
  if (!/^claude-(opus|sonnet|haiku|fable|mythos|3)[a-z0-9.-]*$/i.test(s) && s !== 'auto') return false
  if (s === 'auto') return true
  return s.split('-').length >= 3
}

const SETTINGS_KEY = 'model_policy'
const CONTEXT_1M = CONTEXT_1M_BETA
const FABLE_51_ID = 'claude-fable-5-1'
const FABLE_52_ID = 'claude-fable-5-2'
const MYTHOS_52_ID = 'claude-mythos-5-2'
const FABLE_51_LEGACY_ID = 'claude-fable-5.1'
const OPUS_55_ID = 'claude-opus-5-5'
const OPUS_55_LEGACY_ID = 'claude-opus-5.5'
const SONNET_55_ID = 'claude-sonnet-5-5'
const OPUS_56_ID = 'claude-opus-5-6'
const SONNET_56_ID = 'claude-sonnet-5-6'
const DOTTED_IDS = new Map([
  [FABLE_51_LEGACY_ID, FABLE_51_ID],
  [OPUS_55_LEGACY_ID, OPUS_55_ID],
  ['claude-opus-5.6', OPUS_56_ID],
  ['claude-sonnet-5.6', SONNET_56_ID],
])
const HAIKU_55_ID = 'claude-haiku-5-5'
const OPUS_55_COMPUTER_FROM = 'computer_20251124'
const OPUS_55_COMPUTER_TO = 'computer_toolset_20260801'

const CAP_HAIKU = {
  context_window: 200000,
  supports_1m: false,
  thinking_mode: 'enabled_only',
  supports_adaptive: false,
  requires_adaptive: false,
  supports_interleaved: false,
  supports_effort: false,
  supports_context_management: false,
}

const CAP_HAIKU_55 = {
  context_window: 100000,
  supports_1m: false,
  thinking_mode: 'adaptive_or_enabled',
  supports_adaptive: true,
  requires_adaptive: false,
  supports_interleaved: true,
  supports_effort: true,
  supports_context_management: true,
}

const CAP_SONNET45 = {
  context_window: 200000,
  supports_1m: false,
  thinking_mode: 'enabled_only',
  supports_adaptive: false,
  requires_adaptive: false,
  supports_interleaved: true,
  supports_effort: false,
  supports_context_management: true,
}

const CAP_46 = {
  context_window: 1000000,
  supports_1m: true,
  thinking_mode: 'adaptive_or_enabled',
  supports_adaptive: true,
  requires_adaptive: false,
  supports_interleaved: true,
  supports_effort: true,
  supports_context_management: true,
}

const CAP_ADAPTIVE_ONLY = {
  context_window: 1000000,
  supports_1m: true,
  thinking_mode: 'adaptive_only',
  supports_adaptive: true,
  requires_adaptive: true,
  supports_interleaved: true,
  supports_effort: true,
  supports_context_management: true,
}

// Adaptive is allowed, not required. CRAG rejectsDisabledThinking is false for
// these ids, so a third-party forced tool_choice with thinking omitted is legal.
const ADAPTIVE_OPTIONAL_IDS = new Set(['claude-opus-4-7', 'claude-opus-4-8', 'claude-sonnet-5', 'claude-opus-5'])
const CAP_ADAPTIVE = {
  ...CAP_ADAPTIVE_ONLY,
  thinking_mode: 'adaptive_or_enabled',
  requires_adaptive: false,
}

const CAP_CODEX = {
  context_window: 272000,
  supports_1m: false,
  thinking_mode: 'enabled_only',
  supports_adaptive: false,
  requires_adaptive: false,
  supports_interleaved: false,
  supports_effort: true,
  supports_context_management: false,
}

function entry(partial) {
  return {
    enabled: true,
    display_name: partial.display_name || partial.id || '',
    family: partial.family || 'other',
    sort: partial.sort ?? 100,
    capabilities: { ...partial.capabilities },
    betas: {
      required: partial.betas?.required || ['oauth-2025-04-20', 'interleaved-thinking-2025-05-14'],
      drop: partial.betas?.drop || [CONTEXT_1M],
      allow_client: partial.betas?.allow_client !== false,
      ...(typeof partial.betas?.pass_context_1m === 'boolean'
        ? { pass_context_1m: partial.betas.pass_context_1m }
        : {}),
    },
    params: {
      max_tokens_default: partial.params?.max_tokens_default ?? 16384,
      max_tokens_cap: partial.params?.max_tokens_cap ?? 64000,
      thinking_fallback_budget: partial.params?.thinking_fallback_budget ?? 4096,
      on_adaptive: partial.params?.on_adaptive || 'passthrough',
      on_enabled: partial.params?.on_enabled || 'passthrough',
      ...(partial.params?.default_effort ? { default_effort: partial.params.default_effort } : {}),
    },
    aliases: partial.aliases || [],
  }
}

/** Official seed matrix (Aug 2026). Panel "reset" restores this. */
export function seedDefaultPolicy() {
  const models = {}
  const add = (id, cfg) => {
    models[id] = entry({ id, ...cfg })
  }

  add('claude-haiku-4-5-20251001', {
    display_name: 'Haiku 4.5',
    family: 'haiku',
    sort: 10,
    capabilities: CAP_HAIKU,
    betas: {
      required: ['oauth-2025-04-20', 'interleaved-thinking-2025-05-14'],
      drop: [CONTEXT_1M, 'effort-2025-11-24', 'context-management-2025-06-27'],
      pass_context_1m: false,
    },
    params: {
      max_tokens_default: 8192,
      max_tokens_cap: 64000,
      thinking_fallback_budget: 4096,
      on_adaptive: 'convert_to_enabled',
      on_enabled: 'passthrough',
    },
    aliases: ['haiku', 'claude-haiku-4-5', 'claude-3-5-haiku', 'claude-3-5-haiku-latest'],
  })

  add('claude-haiku-4-5', {
    display_name: 'Haiku 4.5 (alias id)',
    family: 'haiku',
    sort: 11,
    capabilities: CAP_HAIKU,
    betas: {
      required: ['oauth-2025-04-20', 'interleaved-thinking-2025-05-14'],
      drop: [CONTEXT_1M, 'effort-2025-11-24', 'context-management-2025-06-27'],
      pass_context_1m: false,
    },
    params: {
      max_tokens_default: 8192,
      max_tokens_cap: 64000,
      thinking_fallback_budget: 4096,
      on_adaptive: 'convert_to_enabled',
    },
    aliases: [],
  })

  // Claude Code 2.1.293. Native 1M; no context-1m beta and no gateway id.
  // budget_tokens is rejected. disabled thinking stays only at high or below.
  add(HAIKU_55_ID, {
    display_name: 'Haiku 5.5',
    family: 'haiku',
    sort: 12,
    capabilities: CAP_HAIKU_55,
    betas: {
      required: ['claude-code-20250219', 'oauth-2025-04-20', 'interleaved-thinking-2025-05-14'],
      drop: [CONTEXT_1M],
      pass_context_1m: false,
    },
    params: {
      max_tokens_default: 100000,
      max_tokens_cap: 100000,
      on_adaptive: 'passthrough',
      on_enabled: 'passthrough',
      default_effort: 'medium',
    },
    aliases: [],
  })

  add('claude-sonnet-4-5-20250929', {
    display_name: 'Sonnet 4.5',
    family: 'sonnet',
    sort: 15,
    capabilities: CAP_SONNET45,
    betas: { pass_context_1m: false },
    params: { on_adaptive: 'convert_to_enabled', max_tokens_default: 16384 },
    aliases: ['claude-sonnet-4-5'],
  })

  add('claude-sonnet-4-6', {
    display_name: 'Sonnet 4.6',
    family: 'sonnet',
    sort: 20,
    capabilities: CAP_46,
    betas: {
      required: ['claude-code-20250219', 'oauth-2025-04-20', 'interleaved-thinking-2025-05-14'],
      drop: [CONTEXT_1M],
      pass_context_1m: false,
    },
    params: {
      max_tokens_default: 16384,
      max_tokens_cap: 64000,
      on_adaptive: 'passthrough',
    },
    aliases: [],
  })

  add('claude-opus-4-6', {
    display_name: 'Opus 4.6',
    family: 'opus',
    sort: 25,
    capabilities: CAP_46,
    betas: {
      required: ['claude-code-20250219', 'oauth-2025-04-20', 'interleaved-thinking-2025-05-14'],
      drop: [CONTEXT_1M],
      pass_context_1m: false,
    },
    params: {
      max_tokens_default: 32000,
      max_tokens_cap: 128000,
      on_adaptive: 'passthrough',
    },
    aliases: [],
  })

  add('claude-opus-4-7', {
    display_name: 'Opus 4.7',
    family: 'opus',
    sort: 28,
    capabilities: CAP_ADAPTIVE,
    betas: { pass_context_1m: false },
    params: {
      max_tokens_default: 32000,
      max_tokens_cap: 128000,
      on_adaptive: 'passthrough',
      on_enabled: 'passthrough',
    },
  })

  add('claude-opus-4-8', {
    display_name: 'Opus 4.8',
    family: 'opus',
    sort: 29,
    capabilities: CAP_ADAPTIVE,
    betas: { pass_context_1m: false },
    params: {
      max_tokens_default: 32000,
      max_tokens_cap: 128000,
      on_adaptive: 'passthrough',
      on_enabled: 'passthrough',
    },
  })

  add('claude-sonnet-5', {
    display_name: 'Sonnet 5',
    family: 'sonnet',
    sort: 30,
    capabilities: CAP_ADAPTIVE,
    betas: { pass_context_1m: true },
    params: {
      max_tokens_default: 64000,
      max_tokens_cap: 128000,
      on_adaptive: 'passthrough',
      on_enabled: 'passthrough',
    },
    aliases: [],
  })

  // Claude Code 2.1.284 default Sonnet. Same tier_2_10 price as Sonnet 5.
  // disabled thinking 400s; default effort is medium; max output default is the cap.
  add(SONNET_55_ID, {
    display_name: 'Sonnet 5.5',
    family: 'sonnet',
    sort: 31,
    capabilities: { ...CAP_ADAPTIVE_ONLY, supports_between_tools: true },
    betas: { pass_context_1m: true },
    params: {
      max_tokens_default: 128000,
      max_tokens_cap: 128000,
      on_adaptive: 'passthrough',
      on_enabled: 'convert_to_adaptive',
      default_effort: 'medium',
    },
    aliases: ['sonnet'],
  })

  add(SONNET_56_ID, {
    display_name: 'Sonnet 5.6',
    family: 'sonnet',
    sort: 32,
    capabilities: CAP_ADAPTIVE_ONLY,
    betas: { pass_context_1m: true },
    params: {
      max_tokens_default: 128000,
      max_tokens_cap: 128000,
      on_enabled: 'convert_to_adaptive',
      default_effort: 'medium',
    },
    aliases: ['claude-sonnet-5.6'],
  })

  add('claude-opus-5', {
    display_name: 'Opus 5',
    family: 'opus',
    sort: 35,
    capabilities: CAP_ADAPTIVE,
    betas: { pass_context_1m: false },
    params: {
      max_tokens_default: 32000,
      max_tokens_cap: 128000,
      on_adaptive: 'passthrough',
      on_enabled: 'passthrough',
    },
    aliases: ['opus'],
  })

  // Claude Code 2.1.280. ID is hyphenated. Dotted claude-opus-5.5 is only an alias.
  // Thinking cannot be disabled and budget_tokens 400s; default effort is medium, not Opus 5's high.
  add(OPUS_55_ID, {
    display_name: 'Opus 5.5',
    family: 'opus',
    sort: 36,
    capabilities: CAP_ADAPTIVE_ONLY,
    betas: { pass_context_1m: true },
    params: {
      max_tokens_default: 128000,
      max_tokens_cap: 128000,
      on_adaptive: 'passthrough',
      on_enabled: 'convert_to_adaptive',
      default_effort: 'medium',
    },
    aliases: [OPUS_55_LEGACY_ID],
  })

  add(OPUS_56_ID, {
    display_name: 'Opus 5.6',
    family: 'opus',
    sort: 37,
    capabilities: CAP_ADAPTIVE_ONLY,
    betas: { pass_context_1m: true },
    params: {
      max_tokens_default: 128000,
      max_tokens_cap: 128000,
      on_enabled: 'convert_to_adaptive',
      default_effort: 'medium',
    },
    aliases: ['claude-opus-5.6'],
  })

  add('claude-fable-5', {
    display_name: 'Fable 5',
    family: 'fable',
    sort: 40,
    capabilities: CAP_ADAPTIVE_ONLY,
    betas: { pass_context_1m: false },
    params: {
      max_tokens_default: 32000,
      max_tokens_cap: 128000,
      on_adaptive: 'passthrough',
      on_enabled: 'passthrough',
    },
    aliases: ['fable'],
  })

  add(FABLE_51_ID, {
    display_name: 'Fable 5.1',
    family: 'fable',
    sort: 41,
    capabilities: CAP_ADAPTIVE_ONLY,
    betas: { pass_context_1m: false },
    params: {
      max_tokens_default: 32000,
      max_tokens_cap: 128000,
      on_adaptive: 'passthrough',
      on_enabled: 'passthrough',
    },
    aliases: [FABLE_51_LEGACY_ID],
  })

  add(FABLE_52_ID, {
    display_name: 'Fable 5.2',
    family: 'fable',
    sort: 42,
    capabilities: CAP_ADAPTIVE_ONLY,
    betas: { pass_context_1m: false },
    params: {
      max_tokens_default: 128000,
      max_tokens_cap: 128000,
      on_adaptive: 'passthrough',
      on_enabled: 'passthrough',
      default_effort: 'medium',
    },
    aliases: ['claude-fable-5.2'],
  })

  add(MYTHOS_52_ID, {
    ...structuredClone(models[FABLE_52_ID]),
    display_name: 'Mythos 5.2',
    family: 'mythos',
    sort: 43,
    aliases: ['claude-mythos-5.2'],
  })

  add('auto', {
    display_name: 'Auto',
    family: 'auto',
    sort: 1,
    capabilities: CAP_ADAPTIVE_ONLY,
    betas: { pass_context_1m: false },
    params: {
      max_tokens_default: 128000,
      max_tokens_cap: 128000,
      on_adaptive: 'passthrough',
      on_enabled: 'passthrough',
    },
    aliases: [],
  })

  return {
    version: 1,
    updated_at: new Date().toISOString(),
    source: 'seed',
    defaults: {
      enabled: true,
      max_tokens: 16384,
      thinking_fallback_budget: 4096,
      strip_context_1m: true,
      // Fallback only: used when models[id].betas.pass_context_1m is unset.
      context_1m_whitelist: [...DEFAULT_CONTEXT_1M_WHITELIST],
      normalize_thinking: true,
    },
    models,
    aliases: {
      sonnet: 'claude-sonnet-5-5',
      opus: 'claude-opus-5',
      haiku: 'claude-haiku-4-5-20251001',
      'claude-haiku-4-5': 'claude-haiku-4-5-20251001',
      'claude-3-5-haiku': 'claude-haiku-4-5-20251001',
      'claude-3-5-haiku-latest': 'claude-haiku-4-5-20251001',
      fable: 'claude-fable-5',
      'claude-fable-5.2': FABLE_52_ID,
      'claude-mythos-5.2': MYTHOS_52_ID,
      ...Object.fromEntries(DOTTED_IDS),
    },
    catalog_mode: 'policy_only',
  }
}

/** @type {ReturnType<typeof seedDefaultPolicy>} */
let policy = seedDefaultPolicy()
let loaded = false

function deepMergeEntry(base, patch) {
  if (!patch || typeof patch !== 'object') return base
  const out = { ...base, ...patch }
  if (patch.capabilities) out.capabilities = { ...base.capabilities, ...patch.capabilities }
  if (patch.betas) {
    out.betas = {
      ...base.betas,
      ...patch.betas,
      required: patch.betas.required ?? base.betas.required,
      drop: patch.betas.drop ?? base.betas.drop,
    }
  }
  if (patch.params) out.params = { ...base.params, ...patch.params }
  if (patch.aliases) out.aliases = patch.aliases
  return out
}

export function normalizePolicy(raw) {
  const seed = seedDefaultPolicy()
  if (!raw || typeof raw !== 'object') return seed
  const models = { ...seed.models }
  if (raw.models && typeof raw.models === 'object') {
    // Old releases stored the unsupported dotted id. Preserve its overrides;
    // an explicitly configured canonical entry wins field-by-field below.
    for (const [dotted, id] of DOTTED_IDS) models[id] = deepMergeEntry(models[id], raw.models[dotted])
    for (const [id, cfg] of Object.entries(raw.models)) {
      if (!id || DOTTED_IDS.has(id)) continue
      const base =
        models[id] ||
        entry({
          id,
          display_name: id,
          family: id.includes('haiku')
            ? 'haiku'
            : id.includes('opus')
              ? 'opus'
              : id.includes('fable')
                ? 'fable'
                : id.includes('mythos')
                  ? 'mythos'
                  : 'sonnet',
          capabilities: heuristicCapabilities(id),
          params: {},
        })
      models[id] = deepMergeEntry(base, cfg)
    }
  }
  for (const [dotted, id] of DOTTED_IDS) {
    const names = [raw.models?.[dotted]?.aliases, raw.models?.[id]?.aliases].flatMap((aliases) =>
      Array.isArray(aliases) ? aliases : [],
    )
    models[id].aliases = [...new Set([dotted, ...names])]
    if ('id' in models[id]) models[id].id = id
  }
  for (const [id, cfg] of Object.entries(models)) {
    if (cfg.params?.on_enabled === 'convert_to_adaptive' && ![OPUS_55_ID, OPUS_56_ID, SONNET_56_ID].includes(id)) {
      cfg.params = { ...cfg.params, on_enabled: 'passthrough' }
    }
    // Older panel rows copied adaptive-only onto models that still accept
    // disabled thinking. Stored true would keep rejecting forced tool_choice.
    if (ADAPTIVE_OPTIONAL_IDS.has(id)) {
      cfg.capabilities = {
        ...cfg.capabilities,
        thinking_mode: 'adaptive_or_enabled',
        supports_adaptive: true,
        requires_adaptive: false,
      }
    }
    if (typeof cfg.betas?.pass_context_1m !== 'boolean') {
      const seeded = seed.models[id]?.betas?.pass_context_1m
      cfg.betas = {
        ...cfg.betas,
        pass_context_1m:
          typeof seeded === 'boolean' ? seeded : shouldPassContext1m(id, seed.defaults.context_1m_whitelist),
      }
    }
  }
  const rawDefaults = raw.defaults && typeof raw.defaults === 'object' ? raw.defaults : {}
  const hasWhitelist = Object.prototype.hasOwnProperty.call(rawDefaults, 'context_1m_whitelist')
  const aliases = { ...seed.aliases, ...(raw.aliases || {}) }
  for (const [alias, target] of Object.entries(aliases)) {
    const normalized = String(target).trim().toLowerCase()
    if (DOTTED_IDS.has(normalized)) aliases[alias] = DOTTED_IDS.get(normalized)
  }
  aliases[FABLE_51_LEGACY_ID] = FABLE_51_ID
  aliases[OPUS_55_LEGACY_ID] = OPUS_55_ID
  return {
    version: Number(raw.version) || 1,
    updated_at: raw.updated_at || new Date().toISOString(),
    source: raw.source || 'panel',
    defaults: {
      ...seed.defaults,
      ...rawDefaults,
      context_1m_whitelist: hasWhitelist
        ? normalizeContext1mWhitelist(rawDefaults.context_1m_whitelist, [])
        : [...seed.defaults.context_1m_whitelist],
    },
    models,
    aliases,
    catalog_mode: raw.catalog_mode || seed.catalog_mode,
  }
}

export function familyOfModelId(id = '') {
  const s = String(id || '').toLowerCase()
  if (/^(gpt-|codex-)/i.test(s)) return 'codex'
  if (s.includes('haiku')) return 'haiku'
  if (s.includes('opus')) return 'opus'
  if (s.includes('fable')) return 'fable'
  if (s.includes('mythos')) return 'mythos'
  if (s.includes('sonnet')) return 'sonnet'
  return 'other'
}

function heuristicCapabilities(modelId = '') {
  const m = String(modelId).toLowerCase()
  if (/^(gpt-|codex-)/i.test(m)) return { ...CAP_CODEX }
  if (/claude-haiku-5/.test(m)) return { ...CAP_HAIKU_55 }
  if (m.includes('haiku') || /claude-3[.-]/.test(m)) return { ...CAP_HAIKU }
  if (/claude-(sonnet|opus)-4-5/.test(m)) return { ...CAP_SONNET45 }
  if (/claude-(?:opus|sonnet)-5[-.][56](?![0-9])/.test(m) || /claude-(?:fable|mythos)-5/.test(m)) {
    return { ...CAP_ADAPTIVE_ONLY }
  }
  if (/claude-(?:opus|sonnet)-5/.test(m) || /claude-opus-4-[78]/.test(m)) {
    return { ...CAP_ADAPTIVE }
  }
  if (/claude-(sonnet|opus)-4-6/.test(m)) return { ...CAP_46 }
  return { ...CAP_46 }
}

export function loadModelPolicy({ force = false } = {}) {
  if (loaded && !force) return policy
  try {
    const repo = new SettingsRepo()
    const stored = repo.get(SETTINGS_KEY, null)
    if (stored) {
      const persisted = persistHaiku55Model(repo, persistOpus55Model(repo, stored))
      policy = normalizePolicy(persisted)
      policy.source = policy.source || 'settings'
    } else {
      policy = seedDefaultPolicy()
      repo.set(SETTINGS_KEY, policy)
    }
  } catch {
    policy = seedDefaultPolicy()
  }
  loaded = true
  return policy
}

/** Append Opus 5.5 onto an existing settings row. Does not reset other models. */
function persistOpus55Model(repo, stored) {
  if (!stored || typeof stored !== 'object') return stored
  const seed = seedDefaultPolicy()
  const models = stored.models && typeof stored.models === 'object' ? { ...stored.models } : {}
  let dirty = false
  if (models[OPUS_55_LEGACY_ID]) {
    const fromLegacy = deepMergeEntry(seed.models[OPUS_55_ID], models[OPUS_55_LEGACY_ID])
    models[OPUS_55_ID] = deepMergeEntry(fromLegacy, models[OPUS_55_ID])
    delete models[OPUS_55_LEGACY_ID]
    dirty = true
  } else if (!models[OPUS_55_ID]) {
    models[OPUS_55_ID] = seed.models[OPUS_55_ID]
    dirty = true
  }
  const aliases = { ...(stored.aliases || {}) }
  if (aliases[OPUS_55_LEGACY_ID] !== OPUS_55_ID) {
    aliases[OPUS_55_LEGACY_ID] = OPUS_55_ID
    dirty = true
  }
  if (!dirty) return stored
  const next = { ...stored, models, aliases }
  try {
    repo.set(SETTINGS_KEY, next)
  } catch {
    return next
  }
  return next
}

/** Append or migrate Haiku 5.5 onto an existing settings row. Does not reset other models. */
function persistHaiku55Model(repo, stored) {
  if (!stored || typeof stored !== 'object') return stored
  const seed = seedDefaultPolicy()
  const desired = seed.models[HAIKU_55_ID]
  const models = stored.models && typeof stored.models === 'object' ? { ...stored.models } : {}
  const current = models[HAIKU_55_ID]
  let dirty = false
  if (!current) {
    models[HAIKU_55_ID] = desired
    dirty = true
  } else {
    const wasOldSeed =
      Number(current.capabilities?.context_window) === 1_000_000 &&
      Number(current.params?.max_tokens_default) === 128_000 &&
      Number(current.params?.max_tokens_cap) === 128_000
    if (wasOldSeed) {
      models[HAIKU_55_ID] = deepMergeEntry(current, {
        capabilities: { context_window: desired.capabilities.context_window },
        params: {
          max_tokens_default: desired.params.max_tokens_default,
          max_tokens_cap: desired.params.max_tokens_cap,
        },
      })
      dirty = true
    }
  }
  if (!dirty) return stored
  const next = { ...stored, models }
  try {
    repo.set(SETTINGS_KEY, next)
  } catch {
    return next
  }
  return next
}

export function getModelPolicy() {
  if (!loaded) loadModelPolicy()
  return policy
}

export function saveModelPolicy(next) {
  policy = normalizePolicy(next)
  policy.updated_at = new Date().toISOString()
  policy.source = 'panel'
  try {
    const repo = new SettingsRepo()
    repo.set(SETTINGS_KEY, policy)
  } catch (e) {
    console.warn('[model-policy] persist failed', e?.message || e)
  }
  loaded = true
  return policy
}

export function resetModelPolicy() {
  policy = seedDefaultPolicy()
  try {
    const repo = new SettingsRepo()
    repo.set(SETTINGS_KEY, policy)
  } catch {}
  loaded = true
  return policy
}

export function resolvePolicyModelId(raw = '') {
  if (!loaded) loadModelPolicy()
  const m = String(raw || '').trim()
  if (!m) return null
  const bare = m.split('/').filter(Boolean).pop() || m
  const lower = stripClaudeCode1mSuffix(bare).toLowerCase()

  const aliasTarget = policy.aliases[lower] || policy.aliases[bare]
  if (aliasTarget && policy.models[aliasTarget]) return aliasTarget

  if (policy.models[bare]) return bare
  if (policy.models[lower]) return lower

  for (const [id, cfg] of Object.entries(policy.models)) {
    if ((cfg.aliases || []).some((a) => String(a).toLowerCase() === lower)) return id
  }

  for (const id of Object.keys(policy.models)) {
    if (id.toLowerCase() === lower) return id
  }

  return bare
}

export function getModelEntry(modelId = '') {
  if (!loaded) loadModelPolicy()
  const key = resolvePolicyModelId(modelId)
  if (key && policy.models[key]) return { id: key, ...policy.models[key] }
  const id = key || String(modelId || '')
  const caps = heuristicCapabilities(id)
  return {
    id,
    enabled: policy.defaults.enabled !== false,
    display_name: id,
    family: 'other',
    sort: 999,
    capabilities: caps,
    betas: {
      required: ['oauth-2025-04-20', 'interleaved-thinking-2025-05-14'],
      drop: policy.defaults.strip_context_1m !== false ? [CONTEXT_1M] : [],
      allow_client: true,
    },
    params: {
      max_tokens_default: policy.defaults.max_tokens || 16384,
      max_tokens_cap: 64000,
      thinking_fallback_budget: policy.defaults.thinking_fallback_budget || 4096,
      on_adaptive: caps.supports_adaptive ? 'passthrough' : 'convert_to_enabled',
      on_enabled: 'passthrough',
    },
    aliases: [],
    _heuristic: true,
  }
}

export function isModelEnabled(modelId = '') {
  return getModelEntry(modelId).enabled !== false
}

export function getCapabilities(modelId = '') {
  const { id, capabilities } = getModelEntry(modelId)
  // A manually cloned 5.5 entry may still advertise between_tools. Keep its stored settings intact.
  if (id === SONNET_56_ID || id === OPUS_56_ID) return { ...capabilities, supports_between_tools: false }
  return capabilities
}

/**
 * Preset capability boundary for one model. CRAG's official CLI table is not
 * this matrix: the pre-clean stage hands the entry across, and CRAG applies it.
 */
export function modelDirectiveForCrag(modelId = '') {
  const entry = getModelEntry(modelId)
  const caps = entry.capabilities || {}
  const params = entry.params || {}
  const positive = (value) => {
    const n = Number(value)
    return Number.isSafeInteger(n) && n > 0 ? n : 0
  }
  const drop = Array.isArray(entry.betas?.drop)
    ? entry.betas.drop.map((beta) => String(beta || '')).filter(Boolean)
    : []
  return {
    id: entry.id || String(modelId || ''),
    capabilities: {
      thinking_mode: String(caps.thinking_mode || ''),
      supports_adaptive: caps.supports_adaptive === true,
      requires_adaptive: caps.requires_adaptive === true,
      supports_effort: caps.supports_effort === true,
      supports_context_management: caps.supports_context_management === true,
      supports_1m: caps.supports_1m === true,
      supports_interleaved: caps.supports_interleaved === true,
    },
    params: {
      max_tokens_default: positive(params.max_tokens_default),
      max_tokens_cap: positive(params.max_tokens_cap),
      thinking_fallback_budget: positive(params.thinking_fallback_budget),
      on_adaptive: String(params.on_adaptive || ''),
      on_enabled: String(params.on_enabled || ''),
      ...(params.default_effort ? { default_effort: String(params.default_effort) } : {}),
    },
    betas: { drop },
  }
}

export function getContext1mWhitelist() {
  if (!loaded) loadModelPolicy()
  return normalizeContext1mWhitelist(policy.defaults?.context_1m_whitelist, DEFAULT_CONTEXT_1M_WHITELIST)
}

/**
 * Official 1M beta: matrix flag wins; whitelist is fallback for unset / heuristic ids.
 * strip_context_1m=false passes every official model.
 */
export function resolveContext1mPass(
  modelId = '',
  { entry = null, whitelist = DEFAULT_CONTEXT_1M_WHITELIST, strip = true } = {},
) {
  if (strip === false) return true
  if (typeof entry?.betas?.pass_context_1m === 'boolean') return entry.betas.pass_context_1m
  return shouldPassContext1m(modelId, whitelist)
}

export function shouldPassContext1mByPolicy(modelId = '') {
  if (!loaded) loadModelPolicy()
  return resolveContext1mPass(modelId, {
    entry: getModelEntry(modelId),
    whitelist: getContext1mWhitelist(),
    strip: policy.defaults.strip_context_1m !== false,
  })
}

export function getModelParams(modelId = '') {
  return getModelEntry(modelId).params
}

export const MIN_THINKING_BUDGET = 1024

function makeThinkingIncompatibleError(message, param = 'max_tokens') {
  const error = new Error(message)
  error.status = 400
  error.code = 'thinking_incompatible'
  error.body = {
    type: 'error',
    error: {
      type: 'invalid_request_error',
      code: 'thinking_incompatible',
      ...(param ? { param } : {}),
      message,
      details: { retryable: false },
    },
  }
  return error
}

/**
 * Platform-generated manual thinking budgets must satisfy 1024 <= budget_tokens < max_tokens
 * while preserving caller max_tokens. Rejects max_tokens <= 1024 with 400 thinking_incompatible.
 */
export function resolvePlatformThinkingBudget(body = {}, fallbackRaw = 4096) {
  const fallback = Math.max(MIN_THINKING_BUDGET, Math.floor(Number(fallbackRaw) || 4096))
  if (body?.max_tokens == null) return fallback
  const rawMax = Number(body.max_tokens)
  if (!Number.isFinite(rawMax) || rawMax <= 0) return fallback
  const maxTokens = Math.floor(rawMax)
  if (maxTokens <= MIN_THINKING_BUDGET) {
    throw makeThinkingIncompatibleError(
      `thinking.budget_tokens must be at least ${MIN_THINKING_BUDGET} and less than max_tokens (got max_tokens=${body.max_tokens}); increase max_tokens above ${MIN_THINKING_BUDGET} or disable thinking.`,
    )
  }
  return Math.min(fallback, Math.max(MIN_THINKING_BUDGET, Math.floor(maxTokens / 2)))
}

/**
 * Whether an adaptive-thinking body can be repaired via normalizeThinkingForModel
 * without violating 1024 <= budget_tokens < max_tokens.
 */
export function canRepairAdaptiveThinking(body = {}, modelOverride = null) {
  if (!body || typeof body !== 'object') return true
  if (!loaded) loadModelPolicy()
  if (policy.defaults.normalize_thinking === false) return true
  const thinking = body.thinking
  if (!thinking || typeof thinking !== 'object') return true
  if (String(thinking.type || '').toLowerCase() !== 'adaptive') return true
  const explicitBudget = Number(thinking.budget_tokens)
  if (Number.isFinite(explicitBudget) && explicitBudget > 0) return true
  const entry = getModelEntry(body.model || modelOverride || '')
  const params = entry.params || {}
  const caps = entry.capabilities || {}
  if (params.on_enabled === 'convert_to_adaptive') return true
  const action = params.on_adaptive || (caps.supports_adaptive ? 'passthrough' : 'convert_to_enabled')
  if (action !== 'convert_to_enabled') return true
  if (body.max_tokens == null) return true
  const rawMax = Number(body.max_tokens)
  if (!Number.isFinite(rawMax) || rawMax <= 0) return true
  return Math.floor(rawMax) > MIN_THINKING_BUDGET
}

/** Anthropic rejects thinking.enabled.budget_tokens < 1024. Preserve explicit caller budgets and max_tokens. */
export function clampEnabledThinkingBudget(body = {}) {
  const thinking = body?.thinking
  if (!thinking || typeof thinking !== 'object') return body
  if (String(thinking.type || '').toLowerCase() !== 'enabled') return body
  const fallback = Number(getModelParams(body.model || '').thinking_fallback_budget) || 4096
  let budget = Number(thinking.budget_tokens)
  if (!Number.isFinite(budget) || budget <= 0) budget = resolvePlatformThinkingBudget(body, fallback)
  if (Number(thinking.budget_tokens) !== budget) {
    body.thinking = { ...thinking, type: 'enabled', budget_tokens: budget }
  }
  // max_tokens is the caller's total thinking budget; never silently replace it.
  // The worker/provider is responsible for rejecting an incompatible budget.
  return body
}

function adaptiveOnlyThinking(thinking) {
  const display = thinking && typeof thinking === 'object' ? thinking.display : undefined
  if (display != null && String(display).trim() !== '') return { type: 'adaptive', display }
  return { type: 'adaptive' }
}

export function hasForcedToolChoice(body) {
  return ['tool', 'any'].includes(body?.tool_choice?.type)
}

export function requiredAdaptiveThinking(body) {
  if (body.thinking != null && body.thinking.type !== 'disabled') return
  if (hasForcedToolChoice(body) || getCapabilities(body.model).requires_adaptive !== true) return
  return adaptiveOnlyThinking(body.thinking)
}

export function normalizeThinkingByPolicy(body = {}) {
  if (!loaded) loadModelPolicy()
  if (!body || typeof body !== 'object') return body
  if (policy.defaults.normalize_thinking === false) return body
  const required = requiredAdaptiveThinking(body)
  if (required) body.thinking = required
  const thinking = body.thinking
  if (!thinking || typeof thinking !== 'object') return body

  const model = body.model || ''
  const entry = getModelEntry(model)
  const type = String(thinking.type || '').toLowerCase()
  const params = entry.params || {}
  const caps = entry.capabilities || {}
  const adaptiveOnly = params.on_enabled === 'convert_to_adaptive'

  if (adaptiveOnly && (type === 'disabled' || type === 'enabled' || type === 'adaptive')) {
    body.thinking = adaptiveOnlyThinking(thinking)
    return body
  }

  if (type === 'adaptive') {
    const action = params.on_adaptive || (caps.supports_adaptive ? 'passthrough' : 'convert_to_enabled')
    if (action === 'strip') {
      delete body.thinking
      return body
    }
    if (action === 'convert_to_enabled') {
      const explicitBudget = Number(thinking.budget_tokens)
      const fallback = params.thinking_fallback_budget || policy.defaults.thinking_fallback_budget || 4096
      const budget =
        Number.isFinite(explicitBudget) && explicitBudget > 0
          ? explicitBudget
          : resolvePlatformThinkingBudget(body, fallback)
      body.thinking = { type: 'enabled', budget_tokens: budget }
      return clampEnabledThinkingBudget(body)
    }
  }

  if (type === 'enabled') {
    // OAuth: keep thinking.enabled. convert_to_adaptive is ignored.
    const action = params.on_enabled || 'passthrough'
    if (action === 'strip') {
      delete body.thinking
      return body
    }
  }

  return clampEnabledThinkingBudget(body)
}

export function isOpus55Model(model = '') {
  const bare = String(model || '')
    .split('[')[0]
    .split('/')
    .filter(Boolean)
    .pop()
  return /^claude-opus-5(?:-5|\.5)(?=-|$)/i.test(bare || '')
}

export function isHaiku55Model(model = '') {
  const bare = String(model || '')
    .split('[')[0]
    .split('/')
    .filter(Boolean)
    .pop()
  return /^claude-haiku-5(?:-5|\.5)(?=-|$)/i.test(bare || '')
}

function haiku55EffortRequiresThinking(body) {
  const topLevel = String(body.output_config?.effort ?? '')
    .trim()
    .toLowerCase()
  return [topLevel, reasoningEffortOf(body)].some((effort) => effort === 'xhigh' || effort === 'max')
}

function applyHaiku55Thinking(body) {
  if (!body.thinking || typeof body.thinking !== 'object') return body
  const type = String(body.thinking.type || '').toLowerCase()
  const disabledBlocked = type === 'disabled' && haiku55EffortRequiresThinking(body)
  if (type === 'enabled' || body.thinking.budget_tokens != null || disabledBlocked) {
    body.thinking = adaptiveOnlyThinking(body.thinking)
  }
  return body
}

/**
 * Opus and Sonnet 5.5/5.6 reject forced tool choice and legacy thinking.
 * Preserve tool choice and strictness; incompatible caller contracts are
 * rejected at ingress. Sonnet 5.6 also requires the computer toolset.
 * The patched CLI forwards caller fields, so this has to happen before the hop.
 */
export function applyModelRequestRules(body = {}) {
  if (!body || typeof body !== 'object') return body
  validateBetweenToolsThinking(body)
  const canonical = resolvePolicyModelId(body.model)
  if (isHaiku55Model(body.model) || canonical === HAIKU_55_ID) {
    if (canonical === HAIKU_55_ID) body.model = canonical
    return applyHaiku55Thinking(body)
  }
  const is56 = canonical === OPUS_56_ID || canonical === SONNET_56_ID
  const migrateComputer = isOpus55Model(body.model) || is56
  if (!migrateComputer && canonical !== SONNET_55_ID) return body
  if (is56 || canonical === OPUS_55_ID || canonical === SONNET_55_ID) body.model = canonical
  if (body.thinking && typeof body.thinking === 'object') {
    const type = String(body.thinking.type || '').toLowerCase()
    if (type === 'disabled' || type === 'enabled' || body.thinking.budget_tokens != null) {
      body.thinking = adaptiveOnlyThinking(body.thinking)
    }
  }
  if (migrateComputer && Array.isArray(body.tools)) {
    body.tools = body.tools.map((tool) => {
      if (!tool || typeof tool !== 'object') return tool
      if (tool.type !== OPUS_55_COMPUTER_FROM) return tool
      return { ...tool, type: OPUS_55_COMPUTER_TO }
    })
  }
  return body
}

function stripTokens(header, tokens) {
  const drop = new Set(tokens)
  return String(header || '')
    .split(',')
    .map((s) => s.trim())
    .filter((t) => t && !drop.has(t))
    .join(',')
}

export function applyBetaPolicyToHeader(
  existingBeta = '',
  modelId = '',
  { isOfficial = false, whitelist, want1m = false } = {},
) {
  if (!loaded) loadModelPolicy()
  const pass =
    whitelist !== undefined
      ? resolveContext1mPass(modelId, {
          whitelist: normalizeContext1mWhitelist(whitelist, []),
          strip: policy.defaults.strip_context_1m !== false,
        })
      : shouldPassContext1mByPolicy(modelId)
  if (isOfficial) {
    let beta = String(existingBeta || '').trim() ? ensureOauthBeta(existingBeta) : defaultOfficialBetaHeader(modelId)
    if (!pass) return stripTokens(beta, [CONTEXT_1M])
    return want1m ? ensureContext1mBeta(beta) : beta
  }
  // Unofficial / OAuth mimic. Client/stored betas are ignored.
  // Bare unofficial never gets context-1m. Trailing [1m] on an allowed
  // model (pass_context_1m / whitelist) is an explicit 1M opt-in.
  const mimic = unofficialMimicryBetaHeader(modelId)
  if (want1m && pass) return ensureContext1mBeta(mimic)
  return mimic
}

export function unofficialMimicryBetaHeader(modelId = '') {
  const caps = getCapabilities(modelId)
  if (
    caps?.supports_context_management === false ||
    (/haiku/i.test(String(modelId || '')) && !/haiku-5/i.test(String(modelId || '')))
  ) {
    return HAIKU_BETA_HEADER
  }
  return joinBetas(fullClaudeCodeMimicryBetas().filter((t) => t !== CONTEXT_1M))
}

/** All policy model ids that look like Claude catalog ids (disabled included). */
export function getPolicyCatalogIds({ enabledOnly = false } = {}) {
  if (!loaded) loadModelPolicy()
  return Object.entries(policy.models || {})
    .filter(([id, cfg]) => isCatalogModelId(id) && (!enabledOnly || cfg.enabled !== false))
    .map(([id]) => id)
}

export function filterPublicModelIds(workerIds = []) {
  if (!loaded) loadModelPolicy()
  const mode = policy.catalog_mode || 'policy_only'
  const ids = [...new Set((workerIds || []).filter(Boolean).map((id) => DOTTED_IDS.get(id) ?? id))]

  if (mode === 'worker_only') {
    return policy.models.auto?.enabled === false || ids.includes('auto') ? ids : [...ids, 'auto']
  }

  // policy_only and legacy worker_intersect_policy: #/models is the catalog.
  return getPolicyCatalogIds({ enabledOnly: true })
}

export function listPolicyModels() {
  if (!loaded) loadModelPolicy()
  return Object.entries(policy.models)
    .map(([id, cfg]) => ({ id, ...cfg }))
    .sort((a, b) => (a.sort ?? 100) - (b.sort ?? 100) || a.id.localeCompare(b.id))
}

/**
 * Merge upstream catalog ids. Existing entries keep every admin edit. A new id is
 * public only under worker_only; other modes add it disabled for the admin to enable.
 * `displayNameOf(id)` may supply a display name (models.dev) for new entries.
 */
export function syncWorkerModelsIntoPolicy(workerIds = [], { displayNameOf = null } = {}) {
  if (!loaded) loadModelPolicy()
  const added = []
  const enabled = policy.catalog_mode === 'worker_only'
  for (const workerId of workerIds || []) {
    const id = DOTTED_IDS.get(workerId) ?? workerId
    if (!id || !isCatalogModelId(id)) continue
    if (/^gpt/i.test(id)) continue
    if (policy.models[id]) continue
    const family = familyOfModelId(id)
    const caps = heuristicCapabilities(id)
    policy.models[id] = entry({
      id,
      display_name: displayNameOf?.(id) || id,
      family,
      capabilities: caps,
      betas: family === 'codex' ? { required: [], drop: [CONTEXT_1M], pass_context_1m: false } : undefined,
      params:
        family === 'codex'
          ? {
              max_tokens_default: 16384,
              max_tokens_cap: 128000,
              on_adaptive: 'passthrough',
              on_enabled: 'passthrough',
            }
          : {
              on_adaptive: caps.supports_adaptive ? 'passthrough' : 'convert_to_enabled',
              on_enabled: 'passthrough',
            },
    })
    policy.models[id].enabled = enabled
    // pass_context_1m left unset → inherit defaults.context_1m_whitelist
    added.push(id)
  }
  if (added.length) {
    policy.updated_at = new Date().toISOString()
    policy.source = 'worker_merge'
    try {
      new SettingsRepo().set(SETTINGS_KEY, policy)
    } catch {}
  }
  return { policy, added }
}

/** Last-resort fill when the model has no policy default. Probe / short tests use this. */
export const FALLBACK_MAX_TOKENS = 4096

/** Official per-model default for a missing caller max_tokens. Never overwrites inbound. */
export function defaultMaxTokensForModel(modelId = '') {
  if (!loaded) loadModelPolicy()
  const params = getModelParams(modelId)
  const n = Number(params.max_tokens_default)
  const cap = Number(params.max_tokens_cap)
  let out = Number.isFinite(n) && n > 0 ? n : FALLBACK_MAX_TOKENS
  if (Number.isFinite(cap) && cap > 0 && out > cap) out = cap
  return out
}

export function applyMaxTokensCap(body = {}) {
  if (!body || typeof body !== 'object') return body
  const params = getModelParams(body.model || '')
  const cap = Number(params.max_tokens_cap)
  if (!cap || !Number.isFinite(cap)) return body
  const mt = Number(body.max_tokens)
  if (Number.isFinite(mt) && mt > cap) body.max_tokens = cap
  return body
}

/** between_tools is a distinct mode; never repair it into adaptive thinking. */
export function validateBetweenToolsThinking(body = {}, { code = 'thinking_incompatible' } = {}) {
  if (body.thinking?.type !== 'between_tools') return
  const invalid = (message) => {
    const error = new Error(message)
    error.status = 400
    error.body = { type: 'error', error: { type: 'invalid_request_error', code, message } }
    throw error
  }
  if (getCapabilities(body.model).supports_between_tools !== true)
    invalid('The selected model does not support between_tools thinking.')
  if (Object.keys(body.thinking).some((key) => key !== 'type'))
    invalid('between_tools thinking accepts only type; additional thinking fields are not supported.')
  // A per-turn control can override effort, but the top-level field must also
  // be legal when it is forwarded by a transport.
  const efforts = [body.output_config?.effort, reasoningEffortOf(body)].map((effort) =>
    String(effort || '').toLowerCase(),
  )
  if (efforts.some((effort) => ['xhigh', 'max'].includes(effort.trim())))
    invalid('between_tools thinking does not support xhigh or max effort.')
}

function inlineToolDefinitionsOf(messages) {
  if (!Array.isArray(messages)) return []
  const defs = []
  for (const message of messages) {
    if (!Array.isArray(message?.content)) continue
    for (const block of message.content) {
      const def =
        block?.type === 'tool_addition' && block.tool?.type === 'tool_definition' ? block.tool.definition : null
      if (def && typeof def === 'object' && !Array.isArray(def) && typeof def.name === 'string' && def.name) {
        defs.push(def)
      }
    }
  }
  return defs
}

/** Validate the caller contract before any model or persona rewrite. */
export function validateToolChoice(body = {}) {
  const choice = body.tool_choice
  if (choice == null) return
  const invalid = (message, code = 'invalid_tool_choice') => {
    const error = new Error(message)
    error.status = 400
    error.body = { type: 'error', error: { type: 'invalid_request_error', code, message } }
    throw error
  }
  if (!choice || typeof choice !== 'object' || !['auto', 'none', 'any', 'tool'].includes(choice.type))
    invalid('tool_choice.type must be auto, none, any, or tool.')
  const tools = Array.isArray(body.tools) ? body.tools : []
  const inlineTools = inlineToolDefinitionsOf(body.messages)
  if (choice.type !== 'none' && tools.length === 0 && inlineTools.length === 0)
    invalid('tool_choice requires a non-empty tools list.')
  if (
    choice.type === 'tool' &&
    (!choice.name ||
      (!tools.some((tool) => tool?.name === choice.name) && !inlineTools.some((tool) => tool?.name === choice.name)))
  )
    invalid('tool_choice.name must identify a supplied tool.')
  if (!hasForcedToolChoice(body)) return
  const entry = getModelEntry(body.model)
  if (entry.capabilities?.requires_adaptive === true)
    invalid(
      'This model requires adaptive thinking and does not support forced tool_choice. Choose a model that supports disabled thinking.',
      'tool_choice_incompatible',
    )
  if (['enabled', 'adaptive'].includes(body.thinking?.type))
    invalid('Forced tool_choice cannot be combined with enabled or adaptive thinking.', 'tool_choice_incompatible')
  if (entry.id === HAIKU_55_ID || isHaiku55Model(body.model)) {
    if (haiku55EffortRequiresThinking(body))
      invalid('Forced tool_choice on Haiku 5.5 requires effort of high or lower.', 'tool_choice_incompatible')
    if (body.thinking?.budget_tokens != null)
      invalid('Forced tool_choice on Haiku 5.5 cannot include a thinking budget.', 'tool_choice_incompatible')
  }
}
