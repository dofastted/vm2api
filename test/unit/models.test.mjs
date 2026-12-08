import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  buildAnthropicParityModelEntry,
  canonicalizeDottedClaudeId,
  formatAnthropicParityCapabilities,
  isCatalogModelId,
  latestIdForFamily,
  listOfficialModels,
  resolveCatalogModel,
  setModelCatalog,
  ingestWorkerModels,
  validateOfficialModel,
  clearModelsCache,
  gatewayModelCatalog,
  SEED_MODEL_IDS,
  getCatalogIds,
} from '../../src/lib/protocol/models.mjs'
import { seedDefaultPolicy } from '../../src/lib/protocol/model-policy.mjs'

test('isCatalogModelId rejects fragments', () => {
  assert.equal(isCatalogModelId('claude-sonnet-5'), true)
  assert.equal(isCatalogModelId('claude-fable-5-1'), true)
  assert.equal(isCatalogModelId('claude-3'), false)
  assert.equal(isCatalogModelId('claude-fable-5.md'), false)
  assert.equal(isCatalogModelId('claude-haiku-'), false)
})

test('alias resolves to latest non-fast catalog id', () => {
  const ids = ['claude-sonnet-4-6', 'claude-sonnet-5', 'claude-sonnet-5-fast', 'claude-opus-4-8', 'claude-opus-5']
  assert.equal(latestIdForFamily('sonnet', ids), 'claude-sonnet-5')
  assert.equal(latestIdForFamily('opus', ids), 'claude-opus-5')
  assert.equal(resolveCatalogModel('sonnet', ids).model, 'claude-sonnet-5')
  const opus1m = resolveCatalogModel('opus[1m]', ids)
  assert.equal(opus1m.model, 'claude-opus-5')
  assert.equal(opus1m.want1m, true)
})

test('haiku calling aliases resolve to the dated catalog id', () => {
  setModelCatalog(['claude-sonnet-5', 'claude-opus-5', 'claude-haiku-4-5-20251001', 'claude-fable-5'])
  assert.equal(resolveCatalogModel('claude-haiku-4-5').ok, true)
  assert.equal(resolveCatalogModel('claude-haiku-4-5').model, 'claude-haiku-4-5-20251001')
  assert.equal(validateOfficialModel('claude-haiku-4-5').ok, true)
  assert.equal(validateOfficialModel('claude-haiku-4-5').model, 'claude-haiku-4-5-20251001')
  assert.equal(validateOfficialModel('anthropic/claude-haiku-4-5').model, 'claude-haiku-4-5-20251001')
  assert.equal(validateOfficialModel('haiku').model, 'claude-haiku-4-5-20251001')
  clearModelsCache()
})

test('validateOfficialModel only accepts the loaded catalog', () => {
  setModelCatalog(['claude-sonnet-5', 'claude-opus-4-6', 'claude-haiku-4-5-20251001', 'claude-fable-5'])
  assert.equal(validateOfficialModel('anthropic/claude-sonnet-5').ok, true)
  assert.equal(validateOfficialModel('anthropic/claude-sonnet-5').model, 'claude-sonnet-5')
  assert.equal(validateOfficialModel('openrouter/anthropic/claude-opus-4-6').model, 'claude-opus-4-6')
  assert.equal(validateOfficialModel('sonnet').model, 'claude-sonnet-5')
  assert.equal(validateOfficialModel('gpt-4o').ok, false)
  assert.equal(validateOfficialModel('claude-made-up-99').ok, false)
  assert.equal(validateOfficialModel('claude-opus-4-1').ok, false)
  clearModelsCache()
})

test('empty catalog rejects unresolved ids; validate seeds from model-policy', () => {
  clearModelsCache()
  const r = resolveCatalogModel('claude-sonnet-5', [])
  assert.equal(r.ok, false)
  assert.equal(r.reason, 'catalog_unavailable')
  assert.equal(validateOfficialModel('claude-sonnet-5').ok, true)
  assert.equal(validateOfficialModel('claude-opus-5').ok, true)
  assert.equal(validateOfficialModel('claude-made-up-99').ok, false)
  clearModelsCache()
})

test('ingestWorkerModels merges worker list responses into the catalog', () => {
  clearModelsCache()
  ingestWorkerModels({ object: 'list', data: [{ id: 'claude-sonnet-5' }, { id: 'not-a-model' }] })
  ingestWorkerModels({ data: ['claude-opus-4-6'] })
  assert.deepEqual(getCatalogIds().sort(), ['claude-opus-4-6', 'claude-sonnet-5'])
  assert.equal(validateOfficialModel('claude-made-up-99').ok, false)
  clearModelsCache()
})

test('seed catalog matches the console model-policy matrix including opus-5', () => {
  const expected = Object.keys(seedDefaultPolicy().models || {}).sort()
  assert.deepEqual([...SEED_MODEL_IDS].sort(), expected)
  assert.ok(SEED_MODEL_IDS.includes('claude-opus-5'))
  assert.ok(SEED_MODEL_IDS.includes('claude-sonnet-5'))
  assert.ok(SEED_MODEL_IDS.includes('claude-sonnet-5-5'))
  assert.ok(SEED_MODEL_IDS.includes('claude-fable-5'))
  assert.ok(SEED_MODEL_IDS.includes('claude-fable-5-1'))
  assert.ok(SEED_MODEL_IDS.includes('claude-fable-5-2'))
  assert.ok(SEED_MODEL_IDS.includes('claude-opus-5-5'))
  assert.ok(SEED_MODEL_IDS.includes('claude-haiku-5-5'))
  assert.ok(SEED_MODEL_IDS.includes('auto'))
  assert.ok(!SEED_MODEL_IDS.includes('claude-fable-5.1'))
  clearModelsCache()
  const cat = gatewayModelCatalog()
  const ids = cat.data.map((m) => m.id)
  assert.ok(ids.includes('claude-opus-5'))
  assert.ok(ids.includes('claude-fable-5-1'))
  assert.ok(!ids.includes('claude-fable-5.1'))
  assert.equal(validateOfficialModel('claude-opus-5').ok, true)
  assert.equal(validateOfficialModel('auto').model, 'auto')
  assert.equal(validateOfficialModel('opus').model, 'claude-opus-5')
  assert.equal(validateOfficialModel('claude-opus-5-5').model, 'claude-opus-5-5')
  assert.equal(validateOfficialModel('claude-opus-5.5').model, 'claude-opus-5-5')
  assert.equal(validateOfficialModel('anthropic/claude-opus-5.5').model, 'claude-opus-5-5')
  assert.ok(ids.includes('claude-opus-5-5'))
  assert.ok(!ids.includes('claude-opus-5.5'))
  assert.equal(validateOfficialModel('claude-fable-5-1').model, 'claude-fable-5-1')
  assert.equal(validateOfficialModel('claude-fable-5.1').model, 'claude-fable-5-1')
  assert.equal(validateOfficialModel('anthropic/claude-fable-5.1').model, 'claude-fable-5-1')
  assert.equal(validateOfficialModel('fable').model, 'claude-fable-5-2')
  assert.equal(validateOfficialModel('claude-fable-5-2').model, 'claude-fable-5-2')
  assert.equal(validateOfficialModel('claude-fable-5.2').model, 'claude-fable-5-2')
  assert.equal(validateOfficialModel('claude-fable-5.1[1m]').model, 'claude-fable-5-1')
  assert.equal(validateOfficialModel('claude-fable-5.1[1m]').want1m, true)
  clearModelsCache()
})

test('claude-fable-5-1 shares fable-5 policy params', () => {
  const seed = seedDefaultPolicy()
  const a = seed.models['claude-fable-5']
  const b = seed.models['claude-fable-5-1']
  assert.equal(b.family, 'fable')
  assert.deepEqual(b.params, a.params)
  assert.deepEqual(b.capabilities, a.capabilities)
  assert.equal(b.betas.pass_context_1m, a.betas.pass_context_1m)
})

test('old worker catalogs cannot restore the unsupported dotted Fable 5.1 id', () => {
  setModelCatalog(['claude-fable-5.1', 'claude-fable-5-1'])
  assert.deepEqual(getCatalogIds(), ['claude-fable-5-1'])
  assert.equal(validateOfficialModel('claude-fable-5.1').model, 'claude-fable-5-1')
  clearModelsCache()
})

test('every dotted claude id is canonicalized, not just the listed ones', () => {
  // Regression: the dotted → hyphen map used to be hardcoded per model, so each
  // new x.y release (sonnet 5.5, haiku 5.5) silently failed to route.
  assert.equal(canonicalizeDottedClaudeId('claude-opus-5.5'), 'claude-opus-5-5')
  assert.equal(canonicalizeDottedClaudeId('claude-sonnet-5.5'), 'claude-sonnet-5-5')
  assert.equal(canonicalizeDottedClaudeId('claude-haiku-5.5'), 'claude-haiku-5-5')
  assert.equal(canonicalizeDottedClaudeId('claude-fable-5.1'), 'claude-fable-5-1')
  // Already canonical, dated, and non-claude ids must pass through untouched.
  assert.equal(canonicalizeDottedClaudeId('claude-opus-5-5'), 'claude-opus-5-5')
  assert.equal(canonicalizeDottedClaudeId('claude-haiku-4-5-20251001'), 'claude-haiku-4-5-20251001')
  assert.equal(canonicalizeDottedClaudeId('claude-3-5-haiku'), 'claude-3-5-haiku')
  assert.equal(canonicalizeDottedClaudeId('gpt-6.2-sol'), 'gpt-6.2-sol')
  assert.equal(canonicalizeDottedClaudeId('codex-1.0'), 'codex-1.0')
  assert.equal(canonicalizeDottedClaudeId(''), '')
})

test('dotted 5.5 ids resolve for every family, with prefix and 1m suffix', () => {
  clearModelsCache()
  gatewayModelCatalog()
  for (const [dotted, canonical] of [
    ['claude-opus-5.5', 'claude-opus-5-5'],
    ['claude-sonnet-5.5', 'claude-sonnet-5-5'],
    ['claude-haiku-5.5', 'claude-haiku-5-5'],
  ]) {
    assert.equal(validateOfficialModel(dotted).model, canonical)
    assert.equal(validateOfficialModel(`anthropic/${dotted}`).model, canonical)
    assert.equal(validateOfficialModel(`openrouter/anthropic/${dotted}`).model, canonical)
    const with1m = validateOfficialModel(`${dotted}[1m]`)
    assert.equal(with1m.model, canonical)
    assert.equal(with1m.want1m, true)
    assert.ok(!getCatalogIds().includes(dotted))
  }
  clearModelsCache()
})

test('a dotted id stays canonical when the worker catalog is still pending', () => {
  clearModelsCache()
  setModelCatalog([], { source: 'go-slot-worker' })
  const pending = validateOfficialModel('claude-sonnet-5.5')
  assert.equal(pending.ok, true)
  assert.equal(pending.model, 'claude-sonnet-5-5')
  clearModelsCache()
})

test('gatewayModelCatalog stays local and never hops', () => {
  clearModelsCache()
  const cat = gatewayModelCatalog()
  assert.equal(cat.source, 'model-policy')
  assert.equal(cat.object, 'list')
  assert.ok(Array.isArray(cat.data))
  assert.ok(cat.data.length > 0)
  const ids = cat.data.map((m) => m.id)
  assert.ok(
    ids.some((id) => /^gpt-/i.test(id)),
    JSON.stringify(ids.slice(0, 12)),
  )
  assert.ok(
    ids.some((id) => String(id).startsWith('claude-')),
    JSON.stringify(ids.slice(0, 12)),
  )
})

test('gatewayModelCatalog filters by key group_type', () => {
  clearModelsCache()
  const all = gatewayModelCatalog().data
  const isGpt = (m) => m.owned_by === 'openai'
  assert.ok(all.some(isGpt) && all.some((m) => !isGpt(m)))
  const openai = gatewayModelCatalog({ groupType: 'openai' }).data
  assert.ok(openai.length > 0 && openai.every(isGpt))
  const anthropic = gatewayModelCatalog({ groupType: 'anthropic' }).data
  assert.ok(anthropic.length > 0 && !anthropic.some(isGpt))
  assert.equal(gatewayModelCatalog({ groupType: 'all' }).data.length, all.length)
})

test('enabled GPT image models are listed for openai and all keys, never for anthropic keys', async () => {
  const { openTestDatabase } = await import('../lib/pg-test-db.mjs')
  const { loadGptModelPolicy, saveGptModelPolicy } = await import('../../src/lib/protocol/gpt-model-policy.mjs')
  const databaseFixture = await openTestDatabase({ global: true })
  loadGptModelPolicy({ force: true })
  try {
    saveGptModelPolicy({ image_tools: { 'gpt-image-2.5-sunburst': { enabled: false } } })
    clearModelsCache()
    const ids = (groupType) => gatewayModelCatalog({ groupType }).data.map((m) => m.id)
    assert.ok(ids('openai').includes('gpt-image-2.5-flare'))
    assert.ok(ids('all').includes('gpt-image-2.5-flare'))
    assert.ok(ids('openai').includes('gpt-image-2.6-flare'))
    assert.ok(ids('openai').includes('gpt-image-2.6-sunburst'))
    assert.ok(ids('all').includes('gpt-image-2.6-flare'))
    assert.ok(!ids('openai').includes('gpt-image-2.5-sunburst'))
    assert.ok(!ids('anthropic').includes('gpt-image-2.5-flare'))
    const row = gatewayModelCatalog({ groupType: 'openai' }).data.find((m) => m.id === 'gpt-image-2.5-flare')
    assert.equal(row.owned_by, 'openai')
    assert.equal(row.family, 'gpt-image')
  } finally {
    await databaseFixture.close()
    loadGptModelPolicy({ force: true })
    clearModelsCache()
  }
})

test('formatAnthropicParityCapabilities preserves flat fields and adds Anthropic 2026 thinking/effort schema', () => {
  const haikuCaps = formatAnthropicParityCapabilities({
    context_window: 200_000,
    supports_1m: false,
    thinking_mode: 'enabled_only',
    supports_adaptive: false,
    requires_adaptive: false,
    supports_interleaved: false,
    supports_effort: false,
  })
  assert.equal(haikuCaps.context_window, 200_000)
  assert.equal(haikuCaps.thinking_mode, 'enabled_only')
  assert.deepEqual(haikuCaps.thinking, {
    supported: true,
    types: { adaptive: { supported: false }, enabled: { supported: true } },
  })
  assert.deepEqual(haikuCaps.effort, {
    supported: false,
    low: { supported: false },
    medium: { supported: false },
    high: { supported: false },
    xhigh: { supported: false },
    max: { supported: false },
  })
  assert.equal('minimal' in haikuCaps.effort, false)

  const adaptiveOnlyCaps = formatAnthropicParityCapabilities({
    context_window: 1_000_000,
    supports_1m: true,
    thinking_mode: 'adaptive_only',
    supports_adaptive: true,
    requires_adaptive: true,
    supports_effort: true,
  })
  assert.deepEqual(adaptiveOnlyCaps.thinking, {
    supported: true,
    types: { adaptive: { supported: true }, enabled: { supported: false } },
  })
  assert.equal(adaptiveOnlyCaps.effort.supported, true)
  assert.equal(adaptiveOnlyCaps.effort.xhigh.supported, true)
  assert.equal(adaptiveOnlyCaps.effort.max.supported, true)

  const withMinimal = formatAnthropicParityCapabilities(
    { context_window: 1_000_000, thinking_mode: 'level', supports_effort: true },
    { supportedEfforts: ['minimal', 'low', 'medium', 'high'], thinkingTypes: { adaptive: true, enabled: true } },
  )
  assert.deepEqual(withMinimal.effort, {
    supported: true,
    minimal: { supported: true },
    low: { supported: true },
    medium: { supported: true },
    high: { supported: true },
    xhigh: { supported: false },
    max: { supported: false },
  })

  const nonThinking = formatAnthropicParityCapabilities(
    { context_window: 1_000_000, supports_thinking: false, supports_effort: false, thinking_mode: 'none' },
    { supportedEfforts: [] },
  )
  assert.deepEqual(nonThinking.thinking, {
    supported: false,
    types: { adaptive: { supported: false }, enabled: { supported: false } },
  })
  assert.equal(nonThinking.effort.supported, false)
})

test('buildAnthropicParityModelEntry and listOfficialModels emit Anthropic 2026 /v1/models fields', () => {
  const custom = buildAnthropicParityModelEntry({
    id: 'claude-sonnet-4-6',
    display_name: 'Sonnet 4.6',
    owned_by: 'anthropic',
    family: 'sonnet',
    capabilities: {
      context_window: 1_000_000,
      supports_1m: true,
      thinking_mode: 'adaptive_or_enabled',
      supports_adaptive: true,
      supports_effort: true,
    },
    params: { max_tokens_default: 16384, max_tokens_cap: 64000 },
  })
  assert.equal(custom.type, 'model')
  assert.equal(custom.max_input_tokens, 1_000_000)
  assert.equal(custom.max_tokens, 64000)
  assert.equal(custom.capabilities.thinking.supported, true)
  assert.equal(custom.capabilities.thinking.types.adaptive.supported, true)
  assert.equal(custom.capabilities.thinking.types.enabled.supported, true)
  assert.equal(custom.capabilities.effort.supported, true)

  clearModelsCache()
  gatewayModelCatalog()
  const official = listOfficialModels()
  const sonnet46 = official.find((m) => m.id === 'claude-sonnet-4-6')
  assert.ok(sonnet46)
  assert.equal(sonnet46.type, 'model')
  assert.equal(sonnet46.max_input_tokens, 1_000_000)
  assert.equal(sonnet46.max_tokens, 64000)
  assert.equal(sonnet46.capabilities.supports_1m, true)
  assert.equal(sonnet46.capabilities.thinking.types.adaptive.supported, true)
  assert.equal(sonnet46.capabilities.effort.high.supported, true)

  const haiku45 = official.find((m) => m.id === 'claude-haiku-4-5-20251001')
  assert.ok(haiku45)
  assert.equal(haiku45.max_input_tokens, 200_000)
  assert.equal(haiku45.max_tokens, 64000)
  assert.equal(haiku45.capabilities.thinking.types.enabled.supported, true)
  assert.equal(haiku45.capabilities.thinking.types.adaptive.supported, false)
  assert.equal(haiku45.capabilities.effort.supported, false)
  clearModelsCache()
})
