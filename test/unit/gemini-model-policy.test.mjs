import assert from 'node:assert/strict'
import { test } from 'node:test'
import {
  ANTIGRAVITY_INLINE_IMAGE_MIMES,
  DEFAULT_GEMINI_EFFORT,
  GEMINI_SEED_VERSION,
  buildGeminiPublicModelEntry,
  canonicalizeAntigravityClaudeSlug,
  clampEffortToSupported,
  classifyGeminiInlineMediaMime,
  effortFromThinkingBudget,
  getGeminiModelPolicy,
  getGeminiPolicyAliasMap,
  getGeminiPolicyCatalogIds,
  isAntigravityPolicyModelId,
  isAntigravityThirdPartyId,
  isDecodableInlineTextMime,
  isDefaultSupportedGeminiModel,
  isGeminiModelEnabled,
  isGeminiSeriesId,
  isSupportedGeminiInlineBinaryMime,
  isSyncableGeminiCatalogId,
  listGeminiPolicyModels,
  loadGeminiModelPolicy,
  normalizeInboundEffortSignal,
  preferredDefaultEffort,
  resetGeminiModelPolicy,
  extractImpliedModelEffort,
  resolveCanonicalGeminiModelId,
  resolveGeminiDefaultEffort,
  resolveGeminiModelFormatProfile,
  resolveGeminiPolicyEntry,
  resolveThinkingFormatForModel,
  saveGeminiModelPolicy,
  seedGeminiPolicy,
  setGeminiModelPolicyTestHooks,
  syncGeminiIdsIntoPolicy,
  thinkingBudgetFromEffort,
} from '../../src/lib/protocol/gemini-model-policy.mjs'
import { buildGeminiRequest, parseInboundToGemini } from '../../src/lib/protocol/gemini-convert.mjs'
import { resolveGeminiReasoningEffort } from '../../src/lib/protocol/log-fields.mjs'
import {
  GEMINI_EFFORT_ORDER,
  abstractGeminiModelId,
  collapseAntigravityModels,
  isAntigravityRoutedModel,
  isBlockedUpstreamGeminiModel,
  isGoogleGeminiBase,
  lowestEffortFromTiers,
  resolveUpstreamModel,
  sortEfforts,
} from '../../src/lib/gemini/model-catalog.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import { buildPricing } from '../../src/lib/admin/pricing-view.mjs'
import { setPriceCatalogTestHooks, setPriceOverride } from '../../src/lib/admin/price-catalog.mjs'
import { syncGeminiCatalog } from '../../src/lib/admin/catalog-monitor.mjs'

function makeMemorySettings(initial = {}) {
  const store = { ...initial }
  return {
    store,
    get(key, fallback = null) {
      return Object.hasOwn(store, key) ? store[key] : fallback
    },
    set(key, value) {
      store[key] = value
      return value
    },
  }
}

test('preferred Gemini defaults choose medium, otherwise lowest, with an empty-tier fallback', () => {
  assert.equal(preferredDefaultEffort(['high', 'medium', 'low']), 'medium')
  assert.equal(preferredDefaultEffort(['xhigh', 'high']), 'high')
  assert.equal(preferredDefaultEffort(['low', 'high']), 'low')
  assert.equal(preferredDefaultEffort([]), 'medium')
})

test('v4 Google production policy migrates only enabled lowest defaults, preserves pins, and reloads idempotently', () => {
  const row = (defaultEffort, efforts, extra = {}, params = {}) => ({
    enabled: true,
    capabilities: { supports_thinking: true, supports_effort: true, supported_efforts: efforts },
    params: { default_effort: defaultEffort, ...params },
    ...extra,
  })
  const pinned = { default_effort_pinned: true }
  const tiers = ['low', 'medium', 'high']
  const models = {
    'gemini-4-neon': row('low', [...tiers, 'xhigh'], {}, pinned),
    'gemini-4-carbon': row('low', tiers, {}, pinned),
    'ag-claude-opus-4-6': row('low', [...tiers, 'xhigh']),
    'gemini-4-argon': row('high', tiers, {}, pinned),
    'gemini-3.1-flash-image': row('off', [], {
      capabilities: { supports_thinking: false, supports_effort: false, supported_efforts: [] },
    }),
    'gemini-2.5-flash': row('minimal', ['minimal', ...tiers], { enabled: false }, pinned),
    'gemini-3-flash': row('low', [], { enabled: false }, pinned),
    'gemini-4.9-limited': row('low', ['low', 'high']),
    'gemini-4.9-inactive': row('low', tiers, { enabled: false }),
    'gemini-4.9-explicit-off': row('off', tiers, {}, pinned),
    'gemini-4.9-not-lowest': row('low', ['minimal', ...tiers], {}, pinned),
    'gemini-4.9-empty': row('low', []),
    'gemini-4.9-high-only': row('high', ['high', 'xhigh']),
  }
  const settings = makeMemorySettings({
    gemini_model_policy: { seed_version: 4, source: 'google', models },
  })
  setGeminiModelPolicyTestHooks({ settings })
  try {
    const migrated = loadGeminiModelPolicy()
    assert.equal(migrated.seed_version, 6)
    assert.equal(settings.store.gemini_model_policy.seed_version, 6)
    assert.equal(migrated.source, 'google')
    const expectedMigratedKeys = Object.keys(models)
      .map((k) => (k.startsWith('ag-claude-') ? `anti-${k.slice(3)}` : k))
      .sort()
    assert.deepEqual(Object.keys(migrated.models).sort(), expectedMigratedKeys, 'v4 does not backfill seeds')
    for (const [id, original] of Object.entries(models)) {
      const targetId = id.startsWith('ag-claude-') ? `anti-${id.slice(3)}` : id
      const changed = ['gemini-4-neon', 'gemini-4-carbon', 'ag-claude-opus-4-6'].includes(id)
      const actual = migrated.models[targetId]
      assert.equal(actual.params.default_effort, changed ? 'medium' : original.params.default_effort, id)
      assert.equal(actual.params.default_effort_pinned, original.params.default_effort_pinned, `${id} pin`)
      assert.equal(actual.enabled, original.enabled, `${id} enabled`)
    }
    assert.equal(migrated.models['gemini-4-neon'].capabilities.min_effort, 'low')
    assert.equal(migrated.models['gemini-4.9-high-only'].capabilities.min_effort, 'high')
    const request = parseInboundToGemini('openai-chat', {
      model: 'gemini-4-neon',
      messages: [{ role: 'user', content: 'hello' }],
    })
    assert.deepEqual(
      buildGeminiRequest(request, { target: 'gemini' }).generationConfig?.thinkingConfig,
      {
        thinkingLevel: 'medium',
        includeThoughts: true,
      },
      'production conversion injects the migrated default without an inbound effort',
    )
    assert.deepEqual(loadGeminiModelPolicy({ force: true }), migrated)
    // An existing v5 low default must never be migrated again, even when eligible under v4 rules.
    settings.store.gemini_model_policy.models['gemini-4-neon'].params.default_effort = 'low'
    assert.equal(loadGeminiModelPolicy({ force: true }).models['gemini-4-neon'].params.default_effort, 'low')
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('resolve Gemini defaults prefers medium for missing or unavailable values and preserves explicit choices', () => {
  const makePolicy = (params = {}, tiers = ['low', 'medium', 'high']) => ({
    models: { 'gemini-4-neon': { params, capabilities: { supported_efforts: tiers } } },
  })
  assert.equal(resolveGeminiDefaultEffort('gemini-4-neon', { policy: makePolicy() }), 'medium')
  assert.equal(resolveGeminiDefaultEffort('gemini-4-neon', { policy: makePolicy({}, ['high', 'xhigh']) }), 'high')
  assert.equal(resolveGeminiDefaultEffort('gemini-4-neon', { policy: makePolicy({}, []) }), 'medium')
  assert.equal(
    resolveGeminiDefaultEffort('gemini-4-neon', {
      policy: makePolicy({ default_effort: 'xhigh' }),
    }),
    'medium',
  )
  assert.equal(
    resolveGeminiDefaultEffort('gemini-4-neon', {
      policy: makePolicy({ default_effort: 'low' }),
      availableTiers: ['high', 'xhigh'],
    }),
    'high',
  )
  for (const effort of ['low', 'high', 'off']) {
    assert.equal(
      resolveGeminiDefaultEffort('gemini-4-neon', {
        policy: makePolicy({ default_effort: effort, default_effort_pinned: true }),
      }),
      effort,
    )
  }
})

test('sync recalculates unpinned defaults to preferred tiers while retaining pinned high and off', () => {
  const models = Object.fromEntries(
    [
      ['gemini-4-neon', 'high', false],
      ['gemini-4-carbon', 'high', true],
      ['gemini-4-argon', 'off', false],
    ].map(([id, effort, pinned]) => [
      id,
      {
        enabled: true,
        params: { default_effort: effort, ...(pinned ? { default_effort_pinned: true } : {}) },
        capabilities: { supported_efforts: ['low', 'medium', 'high'] },
      },
    ]),
  )
  const settings = makeMemorySettings({ gemini_model_policy: { seed_version: 5, source: 'google', models } })
  setGeminiModelPolicyTestHooks({ settings })
  try {
    loadGeminiModelPolicy()
    syncGeminiIdsIntoPolicy([
      ...Object.keys(models).map((id) => ({ id, supported_efforts: ['low', 'medium', 'high'] })),
      { id: 'gemini-4.9-high-only', supported_efforts: ['high', 'xhigh'] },
    ])
    const updated = getGeminiModelPolicy().models
    assert.equal(updated['gemini-4-neon'].params.default_effort, 'medium')
    assert.equal(updated['gemini-4-carbon'].params.default_effort, 'high')
    assert.equal(updated['gemini-4-carbon'].params.default_effort_pinned, true)
    assert.equal(updated['gemini-4-argon'].params.default_effort, 'off')
    assert.equal(updated['gemini-4.9-high-only'].params.default_effort, 'high')
    assert.equal(updated['gemini-4.9-high-only'].capabilities.min_effort, 'high')
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('R2 v2 panel migration preserves saved medium through reload and discovery', () => {
  const settings = makeMemorySettings({
    gemini_model_policy: {
      version: 1,
      seed_version: 2,
      source: 'panel',
      models: {
        'gemini-4-hydrogen': { id: 'gemini-4-hydrogen', enabled: true, params: { default_effort: 'medium' } },
        'gemini-4-neon': { id: 'gemini-4-neon', enabled: true },
      },
    },
  })
  setGeminiModelPolicyTestHooks({ settings })
  try {
    for (const pol of [loadGeminiModelPolicy(), loadGeminiModelPolicy({ force: true })]) {
      assert.equal(pol.models['gemini-4-hydrogen'].params.default_effort, 'medium', 'saved medium')
      assert.equal(pol.models['gemini-4-neon'].params.default_effort, 'medium', 'absent value prefers medium')
    }
    syncGeminiIdsIntoPolicy(['gemini-4-hydrogen-low', 'gemini-4-hydrogen-high'])
    assert.equal(getGeminiModelPolicy().models['gemini-4-hydrogen'].params.default_effort, 'medium')
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('R3 legacy tier migration preserves each ID enabled state across save reload and sync', () => {
  const fixture = [
    ['gemini-4-hydrogen', '', true],
    ['gemini-4-hydrogen-low', 'low', true],
    ['gemini-4-hydrogen-high', 'high', false],
    ['gemini-4-hydrogen-extra-high', 'xhigh', false],
    ['gemini-4-neon', '', false],
    ['gemini-4-neon-high', 'high', true],
    ['gemini-4-carbon-low', 'low', false],
    ['gemini-4-carbon-high', 'high', true],
  ]
  const settings = makeMemorySettings({
    gemini_model_policy: {
      version: 1,
      seed_version: 2,
      source: 'panel',
      models: Object.fromEntries(fixture.map(([id, , enabled]) => [id, { id, enabled }])),
    },
  })
  setGeminiModelPolicyTestHooks({ settings })
  try {
    const check = (pol) => {
      for (const [id, effort, enabled] of fixture) {
        assert.equal(isGeminiModelEnabled(pol, id), enabled, `${id} (${effort}) enabled`)
        if (effort) assert.equal(resolveCanonicalGeminiModelId(id).impliedEffort, effort)
      }
    }
    check(loadGeminiModelPolicy())
    check(saveGeminiModelPolicy(getGeminiModelPolicy()))
    check(loadGeminiModelPolicy({ force: true }))
    syncGeminiIdsIntoPolicy(fixture.map(([id]) => id))
    check(getGeminiModelPolicy())
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('R4 legacy tier aliases retain their effort with and without a base row', () => {
  for (const withBase of [true, false]) {
    const settings = makeMemorySettings({
      gemini_model_policy: {
        version: 1,
        seed_version: 2,
        source: 'panel',
        models: {
          ...(withBase
            ? { 'gemini-4-hydrogen': { enabled: true, aliases: ['h-fast', 'claude-sonnet-4-6', 'gemini-4-neon'] } }
            : {}),
          'gemini-4-hydrogen-high': { enabled: true, aliases: ['premium'] },
          'gemini-4-hydrogen-low': { enabled: false, aliases: ['disabled-tier'] },
        },
      },
    })
    setGeminiModelPolicyTestHooks({ settings })
    try {
      for (const pol of [
        loadGeminiModelPolicy(),
        saveGeminiModelPolicy(getGeminiModelPolicy()),
        loadGeminiModelPolicy({ force: true }),
      ]) {
        const aliasMap = getGeminiPolicyAliasMap(pol)
        const resolved = resolveUpstreamModel('premium', ['gemini-4-hydrogen-low', 'gemini-4-hydrogen-high'], {
          aliasMap,
        })
        assert.equal(resolved?.resolvedEffort, 'high', `premium effort withBase=${withBase}`)
        assert.equal(Object.hasOwn(aliasMap, 'disabled-tier'), false)
        assert.equal(isAntigravityRoutedModel('claude-sonnet-4-6', { aliasMap }), false)
        assert.equal(
          resolveUpstreamModel('gemini-4-neon', ['gemini-4-neon', 'gemini-4-hydrogen-low'], { aliasMap })?.publicId,
          'gemini-4-neon',
        )
      }
      const disabled = getGeminiModelPolicy()
      disabled.models['gemini-4-hydrogen'].enabled = false
      saveGeminiModelPolicy(disabled)
      assert.equal(Object.hasOwn(getGeminiPolicyAliasMap(), 'premium'), false)
      assert.equal(Object.hasOwn(getGeminiPolicyAliasMap(), 'h-fast'), false)
    } finally {
      setGeminiModelPolicyTestHooks(null)
    }
  }
})

test('gemini-model-policy v5 seeds clean base Google & Antigravity ag-* models aligned with agy /model', () => {
  const settings = makeMemorySettings()
  setGeminiModelPolicyTestHooks({ settings })
  try {
    const seed = seedGeminiPolicy()
    assert.equal(seed.platform, 'google')
    assert.equal(seed.seed_version, GEMINI_SEED_VERSION)
    assert.equal(seed.seed_version, 6)
    assert.equal(DEFAULT_GEMINI_EFFORT, 'medium')
    assert.equal(seed.allow_third_party_models, true)

    const ids = Object.keys(seed.models).sort()
    assert.deepEqual(ids, [
      'ag-gpt-oss-120b-medium',
      'anti-claude-haiku-4-5',
      'anti-claude-opus-4-6',
      'anti-claude-sonnet-4-6',
      'gemini-2.5-flash',
      'gemini-2.5-flash-lite',
      'gemini-2.5-pro',
      'gemini-3.1-flash-image',
      'gemini-3.1-pro',
      'gemini-3.6-flash',
      'gemini-3.7-flash',
      'gemini-3.8-flash',
      'gemini-4-argon',
      'gemini-4-carbon',
      'gemini-4-hydrogen',
      'gemini-4-neon',
    ])
    // Never seed tiered Google slugs or untiered -thinking Claude slugs
    for (const id of ids) {
      if (id.startsWith('gemini-')) {
        assert.equal(abstractGeminiModelId(id, 'google').isTiered, false, `${id} must be a clean base ID`)
      } else if (id.startsWith('anti-claude-')) {
        assert.equal(abstractGeminiModelId(id, 'anthropic').isTiered, false, `${id} must be a clean base ID`)
      }
    }

    assert.deepEqual(seed.models['gemini-4-neon'].capabilities.supported_efforts, ['low', 'medium', 'high', 'xhigh'])
    assert.deepEqual(seed.models['gemini-4-hydrogen'].capabilities.supported_efforts, [
      'low',
      'medium',
      'high',
      'xhigh',
    ])
    assert.deepEqual(seed.models['gemini-4-argon'].capabilities.supported_efforts, ['low', 'medium', 'high'])
    assert.deepEqual(seed.models['gemini-4-carbon'].capabilities.supported_efforts, ['low', 'medium', 'high'])
    assert.deepEqual(seed.models['gemini-3.8-flash'].capabilities.supported_efforts, ['low', 'medium', 'high'])
    assert.deepEqual(seed.models['gemini-3.7-flash'].capabilities.supported_efforts, ['low', 'medium', 'high'])
    assert.deepEqual(seed.models['gemini-3.6-flash'].capabilities.supported_efforts, ['low', 'medium', 'high'])
    assert.deepEqual(seed.models['gemini-3.1-pro'].capabilities.supported_efforts, ['low', 'medium', 'high'])
    assert.deepEqual(seed.models['anti-claude-opus-4-6'].capabilities.supported_efforts, [
      'low',
      'medium',
      'high',
      'xhigh',
    ])
    assert.deepEqual(seed.models['anti-claude-sonnet-4-6'].capabilities.supported_efforts, ['low', 'medium', 'high'])
    assert.deepEqual(seed.models['anti-claude-haiku-4-5'].capabilities.supported_efforts, [])
    assert.deepEqual(seed.models['ag-gpt-oss-120b-medium'].capabilities.supported_efforts, ['low', 'medium', 'high'])
    assert.equal(seed.models['gemini-3.1-pro'].enabled, true)
    assert.equal(seed.models['gemini-3.7-flash'].enabled, true)
    assert.equal(seed.models['gemini-3.6-flash'].enabled, true)
    assert.equal(seed.models['anti-claude-opus-4-6'].enabled, true)
    assert.equal(seed.models['anti-claude-sonnet-4-6'].enabled, true)
    assert.equal(seed.models['anti-claude-haiku-4-5'].enabled, true)
    assert.equal(seed.models['ag-gpt-oss-120b-medium'].enabled, true)
    assert.equal(seed.models['gemini-2.5-pro'].enabled, false)
    assert.equal(seed.models['gemini-2.5-flash'].enabled, false)
    assert.equal(seed.models['gemini-2.5-flash-lite'].enabled, false)

    for (const [id, row] of Object.entries(seed.models)) {
      assert.equal(isAntigravityPolicyModelId(id), true, `${id} should be an Antigravity policy id`)
      if (id.startsWith('anti-claude-')) {
        assert.equal(row.family, 'claude')
      } else if (id.startsWith('ag-gpt-')) {
        assert.equal(row.family, 'openai')
      } else {
        assert.equal(isGeminiSeriesId(id), true, `${id} should be a Gemini series id`)
        assert.equal(row.family, 'gemini')
      }
      if (id === 'gemini-3.1-flash-image') {
        assert.equal(row.enabled, true)
        assert.equal(row.display_name, 'Nano Banana 2')
        assert.deepEqual(row.aliases, ['nano-banana-2'])
        assert.equal(row.params.default_effort, 'off')
        assert.equal(row.capabilities.supports_thinking, false)
        assert.equal(row.capabilities.supports_effort, false)
        assert.deepEqual(row.capabilities.supported_efforts, [])
        assert.equal(row.capabilities.thinking.supported, false)
        assert.equal(row.capabilities.effort.supported, false)
      } else if (id === 'anti-claude-haiku-4-5') {
        assert.equal(row.enabled, true)
        assert.equal(row.params.default_effort, 'off')
        assert.equal(row.capabilities.thinking.supported, true)
        assert.equal(row.capabilities.thinking.types.adaptive.supported, false)
        assert.equal(row.capabilities.thinking.types.enabled.supported, true)
        assert.equal(row.capabilities.effort.supported, false)
      } else if (isDefaultSupportedGeminiModel(id)) {
        assert.equal(row.enabled, true)
        assert.equal(row.params.default_effort, DEFAULT_GEMINI_EFFORT)
        assert.equal(row.params.default_effort, 'medium')
        assert.equal(row.capabilities.thinking.supported, true)
        assert.equal(row.capabilities.effort.supported, true)
      }
    }

    // isDefaultSupportedGeminiModel exact allow/deny matrix
    for (const okId of [
      'gemini-4-neon',
      'gemini-4-neon-low',
      'gemini-4-neon-medium',
      'gemini-4-neon-high',
      'gemini-4-neon-xhigh',
      'gemini-4-hydrogen-high',
      'gemini-4-hydrogen-xhigh',
      'gemini-4-argon-medium',
      'gemini-4-carbon-high',
      'gemini-3.8-flash',
      'gemini-3.8-flash-low',
      'gemini-3.8-flash-medium',
      'gemini-3.8-flash-high',
      'gemini-3.7-flash',
      'gemini-3.6-flash',
      'gemini-3.1-pro',
      'gemini-3.1-pro-high',
      'gemini-3.1-flash-image',
      'nano-banana-2',
      'models/nano-banana-2',
      'anti-claude-opus-4-6',
      'anti-claude-opus-4-6-thinking',
      'anti-claude-sonnet-4-6',
      'anti-claude-sonnet-4-6-high',
      'anti-claude-sonnet-4.6',
      'anti-claude-haiku-4-5',
      'ag-gpt-oss-120b-medium',
    ]) {
      assert.equal(isDefaultSupportedGeminiModel(okId), true, `${okId} must be default-supported`)
      assert.equal(isGeminiModelEnabled(seed, okId), true, `${okId} must be enabled by default policy`)
    }

    for (const badId of [
      'gemini-4-neon-disabled',
      'gemini-4-argon-disabled',
      'gemini-4-carbon-disabled',
      'gemini-4-hydrogen-sonar',
      'gemini-4-hydrogen-tiered-high',
      'gemini-4-hydrogen-tiered-xhigh',
      'gemini-3.8-flash-tiered',
      'gemini-3.8-flash-xhigh',
      'tab_flash_lite_preview',
      'tab_jump_flash_lite_preview',
      'gemini-2.0-flash',
      'gemini-2.5-flash',
      'gemini-2.5-flash-thinking',
      'gemini-2.5-pro',
      'gemini-2.5-flash-image',
      'gemini-3-flash',
      'gemini-3-pro',
      'gemini-3-pro-image',
      'gemini-3.1-flash-lite',
      'gemini-3.1-flash-lite-image',
      'gemini-3.5-flash-lite',
      'claude-sonnet-5-5',
      'gpt-5.4',
      'ag-claude-opus-4-6',
      'ag-claude-sonnet-4-6',
    ]) {
      assert.equal(isDefaultSupportedGeminiModel(badId), false, `${badId} must NOT be default-supported`)
      if (badId !== 'gemini-3.8-flash-xhigh' && !isAntigravityThirdPartyId(badId)) {
        assert.equal(isGeminiModelEnabled(seed, badId), false, `${badId} must be disabled by default policy`)
      }
    }
    // When allow_third_party_models is false, ALL 3P models (even seeded anti-claude-*) are fail-closed; non-chat 3P is always blocked
    const disabled3p = { ...seed, allow_third_party_models: false }
    for (const tpId of [
      'anti-claude-opus-4-6',
      'anti-claude-sonnet-4-6',
      'ag-gpt-oss-120b-medium',
      'claude-sonnet-5-5',
      'gpt-5.4',
    ]) {
      assert.equal(
        isGeminiModelEnabled(disabled3p, tpId),
        false,
        `${tpId} must be blocked when allow_third_party_models=false`,
      )
    }
    assert.equal(isGeminiModelEnabled(seed, 'ag-gpt-tts-1'), false)
    assert.equal(isGeminiModelEnabled(seed, 'ag-gpt-embedding-1'), false)

    assert.equal(isGeminiSeriesId('claude-sonnet-5-5'), false)
    assert.equal(isGeminiSeriesId('gpt-5.4'), false)
    assert.equal(isSyncableGeminiCatalogId('gemini-embedding-001'), false)
    assert.equal(isSyncableGeminiCatalogId('gemini-4-neon-disabled'), false)
    assert.equal(isSyncableGeminiCatalogId('tab_flash_lite_preview'), false)
    assert.equal(isSyncableGeminiCatalogId('gemini-4-neon'), true)
    assert.equal(isSyncableGeminiCatalogId('gemini-3.1-flash-image'), true)
    assert.equal(isSyncableGeminiCatalogId('claude-opus-4-6-thinking'), true)
    assert.equal(isSyncableGeminiCatalogId('anti-claude-sonnet-4-6'), true)
    assert.equal(isSyncableGeminiCatalogId('ag-claude-sonnet-4-6'), false)
    assert.equal(resolveGeminiPolicyEntry('nano-banana-2')?.id, 'gemini-3.1-flash-image')
    assert.equal(resolveGeminiPolicyEntry('claude-opus-4-6-thinking')?.id, 'anti-claude-opus-4-6')
    assert.equal(resolveGeminiDefaultEffort('gemini-3.1-flash-image'), 'off')
    assert.equal(resolveGeminiDefaultEffort('nano-banana-2'), 'off')
    assert.equal(resolveGeminiDefaultEffort('gemini-4-neon'), 'medium')
    assert.equal(resolveGeminiDefaultEffort('anti-claude-opus-4-6'), 'medium')
    assert.equal(resolveGeminiDefaultEffort('anti-claude-haiku-4-5'), 'off')
    assert.equal(resolveGeminiDefaultEffort('gemini-4-neon', { availableTiers: ['medium', 'high'] }), 'medium')
    assert.equal(resolveGeminiDefaultEffort('claude-sonnet-5-5'), null)
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('loadGeminiModelPolicy migrates v1/v2 DB to v6: collapses tiered keys, merges efforts, backfills agy/Claude defaults', () => {
  const settings = makeMemorySettings({
    gemini_model_policy: {
      version: 1,
      seed_version: 2,
      source: 'google',
      platform: 'google',
      models: {
        'gemini-4-neon': {
          id: 'gemini-4-neon',
          display_name: 'Gemini 4 Neon',
          enabled: true,
          params: { default_effort: 'medium' },
        },
        'gemini-4-neon-high': { id: 'gemini-4-neon-high', display_name: 'gemini-4-neon-high', enabled: true },
        'gemini-4-carbon': {
          enabled: true,
          params: { default_effort: 'low', default_effort_pinned: true },
        },
        'gemini-4-neon-disabled': { id: 'gemini-4-neon-disabled', enabled: true },
        'gemini-4-hydrogen-sonar': { id: 'gemini-4-hydrogen-sonar', enabled: true },
        'gemini-4-hydrogen-tiered-high': { id: 'gemini-4-hydrogen-tiered-high', enabled: true },
        'gemini-3.8-flash-medium': { id: 'gemini-3.8-flash-medium', enabled: true },
        'gemini-3.8-flash-tiered': { id: 'gemini-3.8-flash-tiered', enabled: true },
        'gemini-3.1-flash-image': {
          id: 'gemini-3.1-flash-image',
          display_name: 'Nano Banana 2',
          enabled: true,
          params: { default_effort: 'medium' },
        },
        'gemini-3-flash': { id: 'gemini-3-flash', enabled: true, params: { default_effort: 'medium' } },
        'gemini-2.5-flash': { id: 'gemini-2.5-flash', enabled: true },
        'gemini-3-pro-image': { id: 'gemini-3-pro-image', display_name: 'Nano Banana Pro', enabled: true },
      },
    },
  })
  setGeminiModelPolicyTestHooks({ settings })
  try {
    const migrated = loadGeminiModelPolicy({ force: true })
    assert.equal(migrated.seed_version, 6)
    assert.equal(migrated.allow_third_party_models, true)
    assert.equal(migrated.models['gemini-4-neon-disabled'], undefined)
    assert.equal(migrated.models['gemini-4-neon-high'], undefined)
    assert.equal(migrated.models['gemini-3.8-flash-medium'], undefined)
    assert.equal(migrated.models['gemini-4-hydrogen-tiered-high'], undefined)

    assert.equal(migrated.models['gemini-4-neon'].enabled, true)
    assert.equal(migrated.models['gemini-4-neon'].params.default_effort, 'medium')
    assert.deepEqual(migrated.models['gemini-4-neon'].capabilities.supported_efforts, [
      'low',
      'medium',
      'high',
      'xhigh',
    ])
    assert.equal(migrated.models['gemini-4-carbon'].enabled, true)
    assert.equal(migrated.models['gemini-4-carbon'].params.default_effort, 'medium')
    assert.equal(migrated.models['gemini-4-carbon'].params.default_effort_pinned, true)
    assert.equal(migrated.models['gemini-3.8-flash'].enabled, true)
    assert.equal(migrated.models['gemini-3.8-flash'].params.default_effort, 'medium')
    assert.equal(migrated.models['gemini-3.1-pro'].enabled, true)
    assert.equal(migrated.models['gemini-3.7-flash'].enabled, true)
    assert.equal(migrated.models['gemini-3.6-flash'].enabled, true)
    assert.equal(migrated.models['anti-claude-opus-4-6'].enabled, true)
    assert.equal(migrated.models['anti-claude-sonnet-4-6'].enabled, true)
    assert.equal(migrated.models['anti-claude-haiku-4-5'].enabled, true)
    assert.equal(migrated.models['ag-gpt-oss-120b-medium'].enabled, true)
    assert.equal(migrated.models['gemini-3.1-flash-image'].enabled, true)
    assert.equal(migrated.models['gemini-3.1-flash-image'].params.default_effort, 'off')
    assert.deepEqual(migrated.models['gemini-3.1-flash-image'].aliases, ['nano-banana-2'])
    assert.equal(migrated.models['gemini-4-hydrogen-sonar'].enabled, false)
    assert.equal(migrated.models['gemini-4-hydrogen-tiered'].enabled, false)
    assert.equal(migrated.models['gemini-3.8-flash-tiered'].enabled, false)
    assert.equal(migrated.models['gemini-3-flash'].enabled, false)
    assert.equal(migrated.models['gemini-3-flash'].params.default_effort, 'medium')
    assert.equal(migrated.models['gemini-2.5-flash'].enabled, false)
    assert.equal(migrated.models['gemini-2.5-flash'].params.default_effort, 'medium')
    assert.equal(migrated.models['gemini-3-pro-image'].enabled, false)
    assert.equal(settings.store.gemini_model_policy.seed_version, 6)

    // Panel v2 policy keeps operator enabled flags & pinned medium, while collapsing tiered keys and backfilling new v4 models
    const panelSettings = makeMemorySettings({
      gemini_model_policy: {
        version: 1,
        seed_version: 2,
        source: 'panel',
        platform: 'google',
        models: {
          'gemini-3-flash': { id: 'gemini-3-flash', enabled: true, params: { default_effort: 'medium' } },
          'gemini-4-neon': {
            id: 'gemini-4-neon',
            enabled: false,
            params: { default_effort: 'medium', default_effort_pinned: true },
          },
          'gemini-4-carbon-high': { id: 'gemini-4-carbon-high', enabled: true, params: { default_effort: 'medium' } },
          'gemini-4-neon-disabled': { id: 'gemini-4-neon-disabled', enabled: true },
        },
      },
    })
    setGeminiModelPolicyTestHooks({ settings: panelSettings })
    const kept = loadGeminiModelPolicy({ force: true })
    assert.equal(kept.seed_version, 6)
    assert.equal(kept.allow_third_party_models, true)
    assert.equal(kept.models['gemini-3-flash'].enabled, true)
    assert.equal(kept.models['gemini-3-flash'].params.default_effort, 'medium')
    assert.equal(kept.models['gemini-4-neon'].enabled, false)
    assert.equal(kept.models['gemini-4-neon'].params.default_effort, 'medium')
    assert.equal(kept.models['gemini-4-neon'].params.default_effort_pinned, true)
    assert.equal(kept.models['gemini-4-carbon-high'], undefined)
    assert.equal(kept.models['gemini-4-carbon'].enabled, true)
    assert.equal(kept.models['gemini-4-carbon'].params.default_effort, 'medium')
    assert.equal(kept.models['gemini-4-neon-disabled'], undefined)
    assert.equal(kept.models['anti-claude-sonnet-4-6'].enabled, true)
    assert.equal(isGeminiModelEnabled(kept, 'gemini-3-flash'), true)
    assert.equal(isGeminiModelEnabled(kept, 'gemini-4-neon'), false)

    // Once on v6, saving allow_third_party_models: false persists across reload
    saveGeminiModelPolicy({ ...kept, allow_third_party_models: false })
    const reloadedFalse = loadGeminiModelPolicy({ force: true })
    assert.equal(reloadedFalse.seed_version, 6)
    assert.equal(reloadedFalse.allow_third_party_models, false)
    assert.equal(isGeminiModelEnabled(reloadedFalse, 'anti-claude-sonnet-4-6'), false)
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('syncGeminiIdsIntoPolicy merges tiered slugs into base rows, updates supported_efforts/min_effort, and respects default_effort_pinned', () => {
  const settings = makeMemorySettings()
  setGeminiModelPolicyTestHooks({ settings })
  try {
    const pol = getGeminiModelPolicy()
    pol.models['gemini-4-neon'].params.default_effort = 'high'
    pol.models['gemini-4-argon'].enabled = false
    saveGeminiModelPolicy(pol)
    // Saving changed default_effort pins it automatically; also ensure save collapses tiered IDs if passed
    const savedWithTier = saveGeminiModelPolicy({
      ...getGeminiModelPolicy(),
      models: {
        ...getGeminiModelPolicy().models,
        'gemini-4-carbon-high': { enabled: true, params: { default_effort: 'high', default_effort_pinned: false } },
      },
    })
    assert.equal(savedWithTier.models['gemini-4-carbon-high'], undefined)
    assert.equal(savedWithTier.models['gemini-4-neon'].params.default_effort_pinned, true)

    const result = syncGeminiIdsIntoPolicy([
      { id: 'gemini-4.5-pro-medium', display_name: 'Gemini 4.5 Pro Medium', context: 2_000_000 },
      { id: 'gemini-4.5-pro-high', display_name: 'Gemini 4.5 Pro High', context: 2_000_000 },
      { id: 'gemini-4-neon', display_name: 'Gemini 4 Neon' },
      { id: 'gemini-4-neon-high', display_name: 'Gemini 4 Neon High' },
      { id: 'gemini-4-neon-disabled', display_name: 'Disabled' },
      { id: 'gemini-3-flash', display_name: 'Gemini 3 Flash' },
      { id: 'tab_flash_lite_preview', display_name: 'Tab' },
      { id: 'claude-sonnet-4-6-high', display_name: 'Claude' },
      { id: 'gpt-oss-120b-medium', display_name: 'GPT OSS' },
      { id: 'gemini-embedding-001', display_name: 'Embedding' },
    ])

    assert.equal(result.ok, true)
    assert.equal(result.synced, 5)
    assert.deepEqual(result.added, ['gemini-4.5-pro', 'gemini-3-flash'])
    const updated = getGeminiModelPolicy()
    assert.equal(updated.models['gemini-4-neon-high'], undefined)
    assert.equal(updated.models['gemini-4.5-pro-medium'], undefined)
    assert.equal(updated.models['claude-sonnet-4-6-high'], undefined)
    assert.equal(updated.models['gpt-oss-120b-medium'], undefined)
    assert.ok(updated.models['gemini-4.5-pro'])
    assert.equal(updated.models['gemini-4.5-pro'].enabled, false)
    assert.deepEqual(updated.models['gemini-4.5-pro'].capabilities.supported_efforts, ['medium', 'high'])
    assert.equal(updated.models['gemini-4.5-pro'].capabilities.min_effort, 'medium')
    assert.equal(updated.models['gemini-4.5-pro'].params.default_effort, 'medium')
    assert.equal(updated.models['gemini-4.5-pro'].capabilities.context_window, 2_000_000)
    assert.ok(updated.models['anti-claude-sonnet-4-6'])
    assert.equal(updated.models['anti-claude-sonnet-4-6'].enabled, true)
    assert.ok(updated.models['ag-gpt-oss-120b-medium'])

    // Subsequent discovery of a lower tier keeps the unpinned default at preferred medium
    syncGeminiIdsIntoPolicy([
      { id: 'gemini-4.5-pro-low' },
      { id: 'gemini-4.5-pro-medium' },
      { id: 'gemini-4.5-pro-high' },
    ])
    const afterLower = getGeminiModelPolicy()
    assert.deepEqual(afterLower.models['gemini-4.5-pro'].capabilities.supported_efforts, ['low', 'medium', 'high'])
    assert.equal(afterLower.models['gemini-4.5-pro'].capabilities.min_effort, 'low')
    assert.equal(afterLower.models['gemini-4.5-pro'].params.default_effort, 'medium')

    // Pinned model preserves operator choice across sync
    assert.equal(afterLower.models['gemini-4-neon'].params.default_effort, 'high')
    assert.equal(afterLower.models['gemini-3-flash'].enabled, false)
    assert.equal(afterLower.models['gemini-3-flash'].params.default_effort, 'medium')
    assert.equal(afterLower.models['gemini-4-argon'].enabled, false)
    assert.equal(updated.models['gemini-4-neon-disabled'], undefined)
    assert.equal(updated.models['tab_flash_lite_preview'], undefined)
    assert.equal(updated.models['gemini-embedding-001'], undefined)
    assert.ok(getGeminiPolicyCatalogIds().includes('gemini-4.5-pro'))
    assert.ok(getGeminiPolicyCatalogIds().includes('anti-claude-sonnet-4-6'))
    assert.equal(
      listGeminiPolicyModels().some((m) => m.id === 'gemini-4-argon'),
      false,
    )
    assert.equal(
      listGeminiPolicyModels().some((m) => m.id === 'gemini-4.5-pro'),
      false,
    )
    assert.equal(isGeminiModelEnabled('gemini-4-argon'), false)
    assert.equal(isGeminiModelEnabled('gemini-4.5-pro'), false)
    assert.equal(isGeminiModelEnabled('gemini-3-flash'), false)
    assert.equal(isGeminiModelEnabled('anti-claude-sonnet-4-6-high'), true)
    assert.equal(isGeminiModelEnabled('ag-claude-sonnet-4-6-high'), false)

    // Operator can explicitly enable a synced model, edit aliases/max_tokens, or disable third-party models
    updated.models['gemini-4.5-pro'].enabled = true
    updated.models['gemini-4.5-pro'].aliases = ['g45p']
    updated.models['gemini-4.5-pro'].params.default_max_tokens = 32768
    updated.models['gemini-4.5-pro'].params.max_tokens_cap = 131072
    updated.allow_third_party_models = false
    saveGeminiModelPolicy(updated)
    assert.equal(isGeminiModelEnabled('gemini-4.5-pro'), true)
    assert.equal(isGeminiModelEnabled('g45p'), true)
    assert.equal(getGeminiModelPolicy().models['gemini-4.5-pro'].params.max_tokens_default, 32768)
    assert.equal(getGeminiModelPolicy().models['gemini-4.5-pro'].params.max_tokens_cap, 131072)
    assert.equal(isGeminiModelEnabled('anti-claude-sonnet-4-6-high'), false)
    assert.equal(isGeminiModelEnabled('ag-tab_flash_lite_preview'), false)

    resetGeminiModelPolicy()
    assert.equal(resolveGeminiDefaultEffort('gemini-4-neon'), 'medium')
    assert.equal(isGeminiModelEnabled('gemini-4-argon'), true)
    assert.equal(isGeminiModelEnabled('anti-claude-sonnet-4-6-high'), true)
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('Gemini requests without thinking level inject default medium across all 4 inbound protocols', () => {
  const settings = makeMemorySettings()
  setGeminiModelPolicyTestHooks({ settings })
  try {
    const cases = [
      [
        'gemini',
        { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
        { routeModel: 'gemini-3.1-pro', routeStream: false },
      ],
      ['openai-chat', { model: 'gemini-4-neon', messages: [{ role: 'user', content: 'hello' }] }, {}],
      ['openai-responses', { model: 'gemini-3-pro', input: 'hello' }, {}],
      ['anthropic', { model: 'gemini-3.8-flash', max_tokens: 128, messages: [{ role: 'user', content: 'hello' }] }, {}],
    ]
    for (const [proto, body, opts] of cases) {
      const ir = parseInboundToGemini(proto, body, opts)
      const out = buildGeminiRequest(ir, { target: 'gemini' })
      assert.deepEqual(
        out.generationConfig?.thinkingConfig,
        { thinkingLevel: 'medium', includeThoughts: true },
        `[${proto}] should inject medium thinkingLevel when omitted`,
      )
      // Antigravity SHM keeps minimal generationConfig contract
      const agOut = buildGeminiRequest(ir, { target: 'antigravity' })
      assert.equal('generationConfig' in agOut, false, `[${proto}] antigravity must keep minimal generationConfig`)
    }

    // Gemini 2.5 uses thinkingBudget (medium = 8192)
    const ir25 = parseInboundToGemini('openai-chat', {
      model: 'gemini-2.5-pro',
      messages: [{ role: 'user', content: 'hello' }],
    })
    assert.deepEqual(buildGeminiRequest(ir25, { target: 'gemini' }).generationConfig?.thinkingConfig, {
      thinkingBudget: 8192,
      includeThoughts: true,
    })

    // Non-thinking Gemini 2.0 flash does not get thinkingConfig injected
    const ir20 = parseInboundToGemini('openai-chat', {
      model: 'gemini-2.0-flash',
      messages: [{ role: 'user', content: 'hello' }],
    })
    assert.equal(buildGeminiRequest(ir20, { target: 'gemini' }).generationConfig?.thinkingConfig, undefined)

    // Explicit caller thinking level or disabled thinking must never be overwritten
    const explicitHigh = parseInboundToGemini('openai-chat', {
      model: 'gemini-3.1-pro',
      reasoning_effort: 'high',
      messages: [{ role: 'user', content: 'hello' }],
    })
    assert.equal(
      buildGeminiRequest(explicitHigh, { target: 'gemini' }).generationConfig?.thinkingConfig?.thinkingLevel,
      'high',
    )

    const explicitDisabled = parseInboundToGemini('anthropic', {
      model: 'gemini-3.1-pro',
      max_tokens: 64,
      thinking: { type: 'disabled' },
      messages: [{ role: 'user', content: 'hello' }],
    })
    assert.deepEqual(buildGeminiRequest(explicitDisabled, { target: 'gemini' }).generationConfig?.thinkingConfig, {
      thinkingLevel: 'low',
      includeThoughts: false,
    })

    // Operator panel override to off disables default injection
    const pol = getGeminiModelPolicy()
    pol.models['gemini-4-neon'].params.default_effort = 'off'
    saveGeminiModelPolicy(pol)
    const irOff = parseInboundToGemini('openai-chat', {
      model: 'gemini-4-neon',
      messages: [{ role: 'user', content: 'hello' }],
    })
    assert.equal(buildGeminiRequest(irOff, { target: 'gemini' }).generationConfig?.thinkingConfig, undefined)
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('resolveUpstreamModel and Gemini scheduler respect default_effort, aliases, blocked IDs, and policy switch', async () => {
  const settings = makeMemorySettings()
  setGeminiModelPolicyTestHooks({ settings })
  try {
    // Tiered Antigravity slot resolves unsuffixed request to defaultEffort (`-low` / `-medium`)
    const tiered = ['gemini-3.8-flash-low', 'gemini-3.8-flash-medium', 'gemini-3.8-flash-high']
    const defaultHit = resolveUpstreamModel('gemini-3.8-flash', tiered, { defaultEffort: 'low' })
    assert.equal(defaultHit?.upstreamModel, 'gemini-3.8-flash-low')
    assert.equal(defaultHit?.publicId, 'gemini-3.8-flash')
    assert.equal(defaultHit?.resolvedEffort, 'low')
    assert.deepEqual(defaultHit?.supportedEfforts, ['low', 'medium', 'high'])
    assert.equal(defaultHit?.upstreamIsTiered, true)

    // Explicit requestedEffort takes precedence over default
    const explicitHit = resolveUpstreamModel('gemini-3.8-flash', tiered, {
      requestedEffort: 'high',
      defaultEffort: 'low',
    })
    assert.equal(explicitHit?.upstreamModel, 'gemini-3.8-flash-high')
    assert.equal(explicitHit?.resolvedEffort, 'high')

    // When account exposes BOTH bare and tiered variants and effective effort is non-'off', tiered slug wins
    const bareAndTiered = ['gemini-4-neon', 'gemini-4-neon-low', 'gemini-4-neon-medium']
    const preferTiered = resolveUpstreamModel('gemini-4-neon', bareAndTiered, { defaultEffort: 'medium' })
    assert.equal(preferTiered?.upstreamModel, 'gemini-4-neon-medium')
    assert.equal(preferTiered?.publicId, 'gemini-4-neon')
    assert.equal(preferTiered?.resolvedEffort, 'medium')
    assert.equal(preferTiered?.upstreamIsTiered, true)

    // When effective effort is 'off' (thinkingDisabled / defaultEffort: 'off') and bare exists, bare wins
    const bareOnOff = resolveUpstreamModel('gemini-4-neon', bareAndTiered, { defaultEffort: 'off' })
    assert.equal(bareOnOff?.upstreamModel, 'gemini-4-neon')
    assert.equal(bareOnOff?.resolvedEffort, 'off')
    assert.equal(bareOnOff?.upstreamIsTiered, false)

    // Nano Banana 2 alias maps to gemini-3.1-flash-image and routes to Antigravity
    assert.equal(isAntigravityRoutedModel('nano-banana-2'), true)
    assert.equal(isAntigravityRoutedModel('models/nano-banana-2'), true)
    const nb2 = resolveUpstreamModel('nano-banana-2', ['gemini-3.1-flash-image', 'gemini-4-neon-disabled'])
    assert.equal(nb2?.upstreamModel, 'gemini-3.1-flash-image')
    assert.equal(nb2?.publicId, 'gemini-3.1-flash-image')

    // Blocked upstream slugs (*-disabled / tab_*) are never resolved
    assert.equal(isBlockedUpstreamGeminiModel('gemini-4-neon-disabled'), true)
    assert.equal(isBlockedUpstreamGeminiModel('tab_flash_lite_preview'), true)
    assert.equal(isBlockedUpstreamGeminiModel('ag-tab_jump_flash_lite_preview'), true)
    assert.equal(
      resolveUpstreamModel('gemini-4-neon-disabled', ['gemini-4-neon-disabled', 'tab_flash_lite_preview']),
      null,
    )
    assert.equal(
      resolveUpstreamModel('tab_flash_lite_preview', ['gemini-4-neon-disabled', 'tab_flash_lite_preview']),
      null,
    )

    // Disabling a Gemini model in policy hides it from scheduler.catalog() and blocks scheduling
    const pol = getGeminiModelPolicy()
    pol.models['gemini-4-carbon'].enabled = false
    saveGeminiModelPolicy(pol)

    const scheduler = createGeminiScheduler({
      schedulerRuntime: createMockSchedulerRuntime(),
      callHost: async (op) => {
        if (op === 'list') {
          return {
            payload_state: 'installed',
            environments: [
              {
                id: 'env-1',
                proxy_id: 'px-1',
                auth_state: 'authorized',
                auth_method: 'oauth',
                models_discovered: true,
                models: [
                  'gemini-3.1-pro-medium',
                  'gemini-4-carbon-medium',
                  'gemini-4-neon',
                  'gemini-2.5-pro',
                  'gemini-3.1-flash-image',
                  'claude-opus-4-6-thinking',
                  'claude-haiku-4-5',
                  'gemini-4-neon-disabled',
                  'tab_flash_lite_preview',
                ],
                account: {
                  state: 'ok',
                  model_catalog: [
                    { id: 'gemini-3.1-pro-medium', provider: 'google', quota_group: 'gemini' },
                    { id: 'gemini-4-carbon-medium', provider: 'google', quota_group: 'gemini' },
                    { id: 'gemini-4-neon', provider: 'google', quota_group: 'gemini' },
                    { id: 'gemini-2.5-pro', provider: 'google', quota_group: 'gemini' },
                    { id: 'gemini-3.1-flash-image', provider: 'google', quota_group: 'gemini' },
                    { id: 'claude-opus-4-6-thinking', provider: 'anthropic', quota_group: '3p' },
                    { id: 'claude-haiku-4-5', provider: 'anthropic', quota_group: '3p' },
                    { id: 'gemini-4-neon-disabled', provider: 'google', quota_group: 'gemini' },
                    { id: 'tab_flash_lite_preview', provider: 'google', quota_group: 'gemini' },
                  ],
                },
              },
            ],
          }
        }
        throw new Error(`unexpected op: ${op}`)
      },
    })

    const cat = await scheduler.catalog()
    const ids = cat.models.map((m) => m.id)
    assert.equal(ids.includes('gemini-3.1-pro-medium'), false)
    assert.equal(ids.includes('gemini-3.1-pro'), true)
    assert.equal(ids.includes('gemini-4-carbon-medium'), false)
    assert.equal(ids.includes('gemini-2.5-pro'), false)
    assert.equal(ids.includes('gemini-4-neon-disabled'), false)
    assert.equal(ids.includes('tab_flash_lite_preview'), false)
    assert.equal(ids.includes('gemini-4-neon'), true)
    assert.equal(ids.includes('gemini-3.1-flash-image'), true)
    assert.equal(ids.includes('anti-claude-opus-4-6'), true)
    assert.equal(ids.includes('anti-claude-haiku-4-5'), true)

    await assert.rejects(
      () =>
        scheduler.stream({
          model: 'gemini-4-carbon',
          geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
        }),
      (err) => err?.code === 'gemini_model_unavailable' && err?.status === 404,
    )
    await assert.rejects(
      () =>
        scheduler.stream({
          model: 'gemini-2.5-pro',
          geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
        }),
      (err) => err?.code === 'gemini_model_unavailable' && err?.status === 404,
    )
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('resolveGeminiReasoningEffort falls back to defaultEffort=medium only when omitted and not disabled', () => {
  assert.equal(
    resolveGeminiReasoningEffort({
      inbound: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      model: 'gemini-4-neon',
      defaultEffort: 'medium',
    }),
    'medium',
  )
  assert.equal(
    resolveGeminiReasoningEffort({
      inbound: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      model: 'gemini-4-neon',
      defaultEffort: 'off',
    }),
    null,
  )
  assert.equal(
    resolveGeminiReasoningEffort({
      inbound: { thinking: { type: 'disabled' } },
      parsed: { thinking: { disabled: true } },
      model: 'gemini-4-neon',
      defaultEffort: 'medium',
    }),
    'none',
  )
})

test('buildPricing includes Google Gemini policy models and supports google/* price overrides', () => {
  const settings = makeMemorySettings()
  setGeminiModelPolicyTestHooks({ settings })
  setPriceCatalogTestHooks({ settings, backgroundRefresh: false })
  try {
    const view = buildPricing()
    assert.ok(view.policy['gemini-4-neon']?.effective)
    assert.equal(Object.hasOwn(view.policy, 'gemini-3.1-flash-image'), true)
    assert.equal(view.models.find((m) => m.platform === 'google' && m.id === 'gemini-4-neon')?.in_policy, true)
    assert.equal(view.models.find((m) => m.platform === 'google' && m.id === 'gemini-3.8-flash')?.in_policy, true)

    const ov = setPriceOverride('google/gemini-4-neon', { input: 3, output: 15, cache_read: 0.3 })
    assert.equal(ov.ok, true)
    const after = buildPricing()
    assert.equal(after.policy['gemini-4-neon']?.source, 'override')
    assert.equal(after.policy['gemini-4-neon']?.effective?.input, 3)
  } finally {
    setPriceCatalogTestHooks(null)
    setGeminiModelPolicyTestHooks(null)
  }
})

test('syncGeminiCatalog collapses tiered slot models into clean base policy entries without writing tiered IDs', async () => {
  const settings = makeMemorySettings({
    price_catalog_modelsdev: {
      fetched_at: '2026-11-25T00:00:00.000Z',
      status: 'ok',
      error: null,
      anthropic: {},
      openai: {},
      google: {
        'gemini-4.2-pro': { name: 'Gemini 4.2 Pro', context: 2_000_000, price: null },
        'gemini-3.1-flash-image': { name: 'Nano Banana 2', context: 1_048_576, price: null },
        'gemini-embedding-001': { name: 'Embedding', context: 2048, price: null },
      },
    },
  })
  setGeminiModelPolicyTestHooks({ settings })
  setPriceCatalogTestHooks({ settings, backgroundRefresh: false })
  try {
    const res = await syncGeminiCatalog({
      callGeminiHost: async (op) => {
        if (op === 'list') {
          return {
            environments: [
              {
                id: 'env-g1',
                proxy_id: 'px-1',
                auth_state: 'authorized',
                auth_method: 'oauth',
                models_discovered: true,
                models: [
                  'gemini-4-neon-low',
                  'gemini-4-neon-high',
                  'gemini-4-neon-disabled',
                  'tab_flash_lite_preview',
                  'claude-sonnet-4-6-high',
                  'claude-opus-5-thinking',
                  'gpt-oss-120b-medium',
                ],
                account: {
                  model_catalog: [
                    { id: 'gemini-4-neon-low', provider: 'google', quota_group: 'gemini' },
                    { id: 'gemini-4-neon-high', provider: 'google', quota_group: 'gemini' },
                    { id: 'gemini-4-neon-disabled', provider: 'google', quota_group: 'gemini' },
                    { id: 'tab_flash_lite_preview', provider: 'google', quota_group: 'gemini' },
                    { id: 'claude-sonnet-4-6-high', provider: 'anthropic', quota_group: '3p' },
                    { id: 'claude-opus-5-thinking', provider: 'anthropic', quota_group: '3p' },
                    { id: 'gpt-oss-120b-medium', provider: 'openai', quota_group: '3p' },
                  ],
                },
              },
              {
                id: 'env-api-key',
                proxy_id: 'px-2',
                auth_state: 'authorized',
                auth_method: 'api_key',
                models_discovered: true,
                models: ['gemini-4.9-api-only'],
              },
            ],
          }
        }
        return {}
      },
      refreshModelsDev: false,
      settingsRepo: settings,
    })
    assert.equal(res.ok, true)
    assert.ok(res.ids.includes('gemini-4-neon'))
    assert.equal(res.ids.includes('gemini-4-neon-low'), false)
    assert.equal(res.ids.includes('gemini-4-neon-high'), false)
    assert.ok(res.ids.includes('gemini-3.1-flash-image'))
    assert.ok(res.ids.includes('anti-claude-sonnet-4-6'))
    assert.ok(res.ids.includes('anti-claude-opus-5'))
    assert.ok(res.ids.includes('ag-gpt-oss-120b-medium'))
    assert.equal(res.ids.includes('gemini-4.2-pro'), false)
    assert.equal(res.ids.includes('gemini-4.9-api-only'), false)
    assert.equal(getGeminiModelPolicy().models['gemini-4-neon-low'], undefined)
    assert.equal(getGeminiModelPolicy().models['gemini-4-neon-high'], undefined)
    assert.deepEqual(getGeminiModelPolicy().models['gemini-4-neon'].capabilities.supported_efforts, ['low', 'high'])
    assert.equal(getGeminiModelPolicy().models['anti-claude-opus-5']?.enabled, true)
    assert.equal(getGeminiModelPolicy().models['gemini-4.2-pro']?.enabled, false)
    assert.equal(getGeminiModelPolicy().models['gemini-4.9-api-only']?.enabled, false)
    assert.equal(getGeminiModelPolicy().models['gemini-4-neon-disabled'], undefined)
    assert.equal(getGeminiModelPolicy().models['tab_flash_lite_preview'], undefined)
    assert.equal(res.ids.includes('claude-sonnet-4-6-high'), false)
    assert.equal(res.ids.includes('claude-opus-5-thinking'), false)
    assert.equal(res.ids.includes('gpt-oss-120b-medium'), false)
    assert.equal(res.ids.includes('gemini-embedding-001'), false)
    assert.equal(resolveGeminiDefaultEffort('gemini-4.2-pro'), 'medium')
    assert.equal(resolveGeminiDefaultEffort('anti-claude-opus-5'), 'medium')
    assert.equal(resolveGeminiDefaultEffort('gemini-3.1-flash-image'), 'off')
    assert.equal(settings.store.model_catalog_sync?.gemini?.status, 'ok')
  } finally {
    setPriceCatalogTestHooks(null)
    setGeminiModelPolicyTestHooks(null)
  }
})

test('gemini-4-carbon-high and parenthesized effort resolve cleanly across tiered and untiered catalogs', () => {
  const settings = makeMemorySettings()
  setGeminiModelPolicyTestHooks({ settings })
  try {
    const seeded = seedGeminiPolicy()
    assert.ok(seeded.models['gemini-4-carbon'], 'gemini-4-carbon must exist in seedGeminiPolicy')
    assert.equal(seeded.models['gemini-4-carbon'].params.default_effort, 'medium')
    assert.equal(resolveGeminiDefaultEffort('gemini-4-carbon-high'), 'medium')

    // 1. Account exposes tiered carbon slugs
    const tieredCarbon = ['gemini-4-carbon-low', 'gemini-4-carbon-medium', 'gemini-4-carbon-high']
    const exactHigh = resolveUpstreamModel('gemini-4-carbon-high', tieredCarbon)
    assert.equal(exactHigh?.upstreamModel, 'gemini-4-carbon-high')
    assert.equal(exactHigh?.publicId, 'gemini-4-carbon')
    assert.equal(exactHigh?.resolvedEffort, 'high')
    assert.deepEqual(exactHigh?.supportedEfforts, ['low', 'medium', 'high'])
    assert.equal(exactHigh?.upstreamIsTiered, true)

    const parenHigh = resolveUpstreamModel('gemini-4-carbon(high)', tieredCarbon)
    assert.equal(parenHigh?.upstreamModel, 'gemini-4-carbon-high')
    assert.equal(parenHigh?.publicId, 'gemini-4-carbon')
    assert.equal(parenHigh?.resolvedEffort, 'high')

    // Carbon has no xhigh in the capability table; retain normalization of this invalid level.
    const clampedHigh = resolveUpstreamModel('gemini-4-carbon-xhigh', tieredCarbon)
    assert.equal(clampedHigh?.upstreamModel, 'gemini-4-carbon-high')
    assert.equal(clampedHigh?.publicId, 'gemini-4-carbon')
    assert.equal(clampedHigh?.resolvedEffort, 'high')
    // Hydrogen supports xhigh: an account with only high cannot silently satisfy it.
    assert.equal(resolveUpstreamModel('gemini-4-hydrogen-xhigh', ['gemini-4-hydrogen-high']), null)

    // 2. Account only exposes untiered base `gemini-4-carbon` -> `gemini-4-carbon-high` preserves clean publicId & resolvedEffort
    const untieredCarbon = ['gemini-4-carbon']
    const fallbackBase = resolveUpstreamModel('gemini-4-carbon-high', untieredCarbon)
    assert.equal(fallbackBase?.upstreamModel, 'gemini-4-carbon')
    assert.equal(fallbackBase?.publicId, 'gemini-4-carbon')
    assert.equal(fallbackBase?.resolvedEffort, 'high')
    assert.deepEqual(fallbackBase?.supportedEfforts, [])
    assert.equal(fallbackBase?.upstreamIsTiered, false)
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('model-catalog abstraction helpers protect 3P models, capability suffixes, and resolveUpstreamModel edge cases', () => {
  assert.deepEqual(GEMINI_EFFORT_ORDER, ['minimal', 'low', 'medium', 'high', 'xhigh'])
  assert.equal(isGoogleGeminiBase('gemini-4-neon'), true)
  assert.equal(isGoogleGeminiBase('models/gemini-4-neon-high'), true)
  assert.equal(isGoogleGeminiBase('ag-gpt-oss-120b-medium'), false)
  assert.equal(isGoogleGeminiBase('claude-sonnet-4-6-high'), false)
  assert.equal(isGoogleGeminiBase('gpt-oss-120b-medium'), false)

  // Google gemini-* strips only trailing effort tokens
  assert.deepEqual(abstractGeminiModelId('models/gemini-4-neon-high'), {
    rawId: 'models/gemini-4-neon-high',
    baseId: 'gemini-4-neon',
    effort: 'high',
    isTiered: true,
    provider: 'google',
  })
  assert.deepEqual(abstractGeminiModelId('gemini-4-neon(max)'), {
    rawId: 'gemini-4-neon(max)',
    baseId: 'gemini-4-neon',
    effort: 'xhigh',
    isTiered: true,
    provider: 'google',
  })
  // Never strip -lite / -image / -preview / -exp / -pro / -flash
  for (const intact of [
    'gemini-3.1-flash-lite',
    'gemini-3.1-flash-image',
    'gemini-2.5-pro-preview',
    'gemini-2.5-flash-exp',
    'gemini-3.1-pro',
    'gemini-3.8-flash',
  ]) {
    const abs = abstractGeminiModelId(intact)
    assert.equal(abs.baseId, intact)
    assert.equal(abs.isTiered, false)
  }
  // Never strip 3P model suffixes like ag-gpt-oss-120b-medium
  assert.deepEqual(abstractGeminiModelId('ag-gpt-oss-120b-medium'), {
    rawId: 'ag-gpt-oss-120b-medium',
    baseId: 'ag-gpt-oss-120b-medium',
    effort: '',
    isTiered: false,
    provider: 'openai',
  })
  assert.deepEqual(abstractGeminiModelId('claude-sonnet-4-6-high', 'anthropic'), {
    rawId: 'claude-sonnet-4-6-high',
    baseId: 'claude-sonnet-4-6',
    effort: 'high',
    isTiered: true,
    provider: 'anthropic',
  })
  assert.deepEqual(abstractGeminiModelId('claude-opus-4-6-thinking', 'anthropic'), {
    rawId: 'claude-opus-4-6-thinking',
    baseId: 'claude-opus-4-6',
    effort: '',
    isTiered: false,
    provider: 'anthropic',
  })
  assert.deepEqual(abstractGeminiModelId('anti-claude-sonnet-4.6-medium'), {
    rawId: 'anti-claude-sonnet-4.6-medium',
    baseId: 'anti-claude-sonnet-4-6',
    effort: 'medium',
    isTiered: true,
    provider: 'anthropic',
  })

  assert.deepEqual(sortEfforts(['high', 'max', 'low', 'LOW', 'auto', 'off', 'minimal']), [
    'minimal',
    'low',
    'high',
    'xhigh',
  ])
  assert.equal(lowestEffortFromTiers(['high', 'medium', 'low']), 'low')
  assert.equal(lowestEffortFromTiers([]), '')

  const collapsed = collapseAntigravityModels(
    [
      'gemini-4-neon',
      'gemini-4-neon-low',
      'gemini-4-neon-medium',
      'gemini-4-neon-high',
      'gemini-4-neon-xhigh',
      'gemini-4-neon-disabled',
      'tab_flash_lite_preview',
      'gpt-oss-120b-medium',
      'claude-sonnet-4-6-high',
      'claude-opus-4-6-thinking',
      'claude-opus-4-6-high',
    ],
    { allowThirdParty: true },
  )
  assert.deepEqual(
    collapsed.map((m) => ({ id: m.id, efforts: m.supported_efforts, provider: m.provider })),
    [
      { id: 'gemini-4-neon', efforts: ['low', 'medium', 'high', 'xhigh'], provider: 'google' },
      { id: 'ag-gpt-oss-120b-medium', efforts: [], provider: 'openai' },
      { id: 'anti-claude-sonnet-4-6', efforts: ['high'], provider: 'anthropic' },
      { id: 'anti-claude-opus-4-6', efforts: ['high'], provider: 'anthropic' },
    ],
  )
  assert.deepEqual(
    collapseAntigravityModels(['gemini-4-neon-low', 'gpt-oss-120b-medium'], { allowThirdParty: false }).map(
      (m) => m.id,
    ),
    ['gemini-4-neon'],
  )

  // resolveUpstreamModel edge cases: thinkingDisabled, clamping, auto, untiered
  const tieredOnly = ['gemini-4-neon-low', 'gemini-4-neon-high']
  const disabledTiered = resolveUpstreamModel('gemini-4-neon', tieredOnly, {
    thinkingDisabled: true,
    requestedEffort: 'high',
  })
  assert.equal(disabledTiered?.upstreamModel, 'gemini-4-neon-high')
  assert.equal(disabledTiered?.resolvedEffort, 'off')
  assert.equal(disabledTiered?.upstreamIsTiered, true)

  const autoFallback = resolveUpstreamModel('gemini-4-neon', tieredOnly, { defaultEffort: 'auto' })
  assert.equal(autoFallback?.upstreamModel, 'gemini-4-neon-low')
  assert.equal(autoFallback?.resolvedEffort, 'low')

  const missingDefaultFallback = resolveUpstreamModel('gemini-4-neon', tieredOnly, { defaultEffort: 'medium' })
  assert.equal(missingDefaultFallback?.upstreamModel, 'gemini-4-neon-low')
  assert.equal(missingDefaultFallback?.resolvedEffort, 'low')

  const clampMinimal = resolveUpstreamModel('gemini-4-neon', tieredOnly, { requestedEffort: 'minimal' })
  assert.equal(clampMinimal?.upstreamModel, 'gemini-4-neon-low')
  assert.equal(clampMinimal?.resolvedEffort, 'low')

  const clampMax = resolveUpstreamModel('gemini-4-neon', tieredOnly, { requestedEffort: 'max' })
  assert.equal(clampMax, null)

  const optOverridesReq = resolveUpstreamModel('gemini-4-neon-high', tieredOnly, { requestedEffort: 'low' })
  assert.equal(optOverridesReq?.upstreamModel, 'gemini-4-neon-high')
  assert.equal(optOverridesReq?.resolvedEffort, 'high')

  // Untiered account formula
  const untiered = ['gemini-4-neon']
  assert.equal(
    resolveUpstreamModel('gemini-4-neon', untiered, { thinkingDisabled: true, requestedEffort: 'high' })
      ?.resolvedEffort,
    'off',
  )
  assert.equal(resolveUpstreamModel('gemini-4-neon', untiered, { defaultEffort: 'auto' })?.resolvedEffort, '')
  assert.equal(resolveUpstreamModel('gemini-4-neon', untiered, { defaultEffort: 'low' })?.resolvedEffort, 'low')
  assert.equal(
    resolveUpstreamModel('gemini-4-neon', untiered, { requestedEffort: 'max', defaultEffort: 'low' })?.resolvedEffort,
    'xhigh',
  )

  // 3P keeps ag-*
  const oss = resolveUpstreamModel('ag-gpt-oss-120b-medium', ['gpt-oss-120b-medium'])
  assert.equal(oss?.publicId, 'ag-gpt-oss-120b-medium')
  assert.equal(oss?.upstreamModel, 'gpt-oss-120b-medium')
  assert.equal(oss?.upstreamIsTiered, false)
})

test('buildGeminiPublicModelEntry outputs full Anthropic 2026 /v1/models capabilities', () => {
  const settings = makeMemorySettings()
  setGeminiModelPolicyTestHooks({ settings })
  try {
    const neon = buildGeminiPublicModelEntry('gemini-4-neon', {
      supportedEfforts: ['low', 'medium', 'high', 'xhigh'],
    })
    assert.equal(neon.id, 'gemini-4-neon')
    assert.equal(neon.type, 'model')
    assert.equal(neon.owned_by, 'google')
    assert.equal(neon.max_input_tokens, 1_000_000)
    assert.equal(neon.max_tokens, 65536)
    assert.equal(neon.capabilities.thinking.supported, true)
    assert.equal(neon.capabilities.thinking.types.adaptive.supported, true)
    assert.equal(neon.capabilities.thinking.types.enabled.supported, true)
    assert.equal(neon.capabilities.effort.supported, true)
    assert.equal('minimal' in neon.capabilities.effort, false)
    assert.equal(neon.capabilities.effort.xhigh.supported, true)
    assert.equal(neon.capabilities.effort.max.supported, true)

    const argon = buildGeminiPublicModelEntry('gemini-4-argon', {
      supportedEfforts: ['low', 'medium', 'high'],
    })
    assert.equal(argon.capabilities.effort.high.supported, true)
    assert.equal(argon.capabilities.effort.xhigh.supported, false)
    assert.equal(argon.capabilities.effort.max.supported, false)

    const flash25 = buildGeminiPublicModelEntry('gemini-2.5-flash')
    assert.equal(flash25.capabilities.effort.minimal.supported, true)
    assert.equal(flash25.capabilities.effort.xhigh.supported, false)

    const nb2 = buildGeminiPublicModelEntry('gemini-3.1-flash-image')
    assert.equal(nb2.capabilities.thinking.supported, false)
    assert.equal(nb2.capabilities.effort.supported, false)

    const haiku3p = buildGeminiPublicModelEntry('anti-claude-haiku-4-5-20251001')
    assert.equal(haiku3p.owned_by, 'anthropic')
    assert.equal(haiku3p.capabilities.thinking_mode, 'enabled_only')
    assert.equal(haiku3p.capabilities.thinking.types.adaptive.supported, false)
    assert.equal(haiku3p.capabilities.thinking.types.enabled.supported, true)
    assert.equal(haiku3p.capabilities.effort.supported, false)

    const sonnet3p = buildGeminiPublicModelEntry('anti-claude-sonnet-4-6-high', {
      supportedEfforts: ['low', 'medium', 'high'],
    })
    assert.equal(sonnet3p.capabilities.thinking_mode, 'adaptive_or_enabled')
    assert.equal(sonnet3p.capabilities.thinking.types.adaptive.supported, true)
    assert.equal(sonnet3p.capabilities.effort.high.supported, true)
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('SSOT format profile & thinking resolver cover level/budget/adaptive/effort bounds, media mimes, tools, and aliases', () => {
  const settings = makeMemorySettings()
  setGeminiModelPolicyTestHooks({ settings })
  try {
    // 1. Gemini 4 level models: neon/hydrogen support xhigh (max->xhigh, minimal->low); carbon/argon clamp xhigh->high
    const neonProfile = resolveGeminiModelFormatProfile('gemini-4-neon', { target: 'antigravity' })
    assert.equal(neonProfile.thinking.mode, 'level')
    assert.equal(neonProfile.thinking.wire_param, 'thinkingLevel')
    assert.deepEqual(neonProfile.thinking.allowed_levels, ['low', 'medium', 'high', 'xhigh'])
    assert.equal(neonProfile.tools.plain_json_schema, true)
    assert.equal(neonProfile.tools.omit_tools_when_choice_none, true)
    assert.deepEqual(neonProfile.media.allowed_image_mimes, [...ANTIGRAVITY_INLINE_IMAGE_MIMES])

    const neonMax = resolveThinkingFormatForModel('gemini-4-neon', { effort: 'max' })
    assert.equal(neonMax.effectiveEffort, 'xhigh')
    assert.deepEqual(neonMax.thinkingConfig, { includeThoughts: true, thinkingLevel: 'xhigh' })

    const neonMinimal = resolveThinkingFormatForModel('gemini-4-neon', { effort: 'minimal' })
    assert.equal(neonMinimal.effectiveEffort, 'low')
    assert.deepEqual(neonMinimal.thinkingConfig, { includeThoughts: true, thinkingLevel: 'low' })

    const carbonXhigh = resolveThinkingFormatForModel('gemini-4-carbon', { effort: 'xhigh' })
    assert.equal(carbonXhigh.effectiveEffort, 'high')
    assert.deepEqual(carbonXhigh.thinkingConfig, { includeThoughts: true, thinkingLevel: 'high' })

    const flash3Min = resolveThinkingFormatForModel('gemini-3-flash', { effort: 'minimal' })
    assert.deepEqual(flash3Min.thinkingConfig, { includeThoughts: true, thinkingLevel: 'minimal' })

    const levelDisabled = resolveThinkingFormatForModel('gemini-4-neon', { disabled: true })
    assert.deepEqual(levelDisabled.thinkingConfig, { thinkingLevel: 'low', includeThoughts: false })

    // 2. Gemini 2.5 budget models: thinkingBudget bounds & disable -> 0
    const pro25Budget = resolveThinkingFormatForModel('gemini-2.5-pro', { budgetTokens: 60000 })
    assert.equal(pro25Budget.mode, 'budget')
    assert.deepEqual(pro25Budget.thinkingConfig, { includeThoughts: true, thinkingBudget: 24576 })
    assert.deepEqual(resolveThinkingFormatForModel('gemini-2.5-pro', { disabled: true }).thinkingConfig, {
      thinkingBudget: 0,
    })
    assert.equal(effortFromThinkingBudget(0), 'none')
    assert.equal(effortFromThinkingBudget(1024), 'minimal')
    assert.equal(effortFromThinkingBudget(4096), 'low')
    assert.equal(effortFromThinkingBudget(12000), 'medium')
    assert.equal(effortFromThinkingBudget(24576), 'high')
    assert.equal(effortFromThinkingBudget(32000), 'xhigh')
    assert.equal(thinkingBudgetFromEffort('low'), 4096)
    assert.equal(normalizeInboundEffortSignal('thinking_level_extra-high'), 'xhigh')
    assert.equal(clampEffortToSupported('max', ['low', 'medium', 'high']), 'high')

    // 3. Non-thinking / image output model (`nano-banana-2` -> `gemini-3.1-flash-image`): strips unsupported thinking
    const nb2Profile = resolveGeminiModelFormatProfile('nano-banana-2', { target: 'antigravity' })
    assert.equal(nb2Profile.id, 'gemini-3.1-flash-image')
    assert.equal(nb2Profile.thinking.supported, false)
    assert.equal(nb2Profile.media.supports_image_output, true)
    assert.equal(nb2Profile.tools.supported, false)
    const nb2Adaptive = resolveThinkingFormatForModel('nano-banana-2', { thinkingType: 'adaptive', effort: 'high' })
    assert.equal(nb2Adaptive.supported, false)
    assert.equal(nb2Adaptive.thinkingConfig, null)
    assert.equal(nb2Adaptive.strippedUnsupportedAdaptive, true)
    assert.equal(nb2Adaptive.strippedUnsupportedThinking, true)

    // 4. Anthropic-on-Antigravity Haiku downgrades unsupported adaptive -> enabled budget & strips effort
    const haikuAdaptive = resolveThinkingFormatForModel(
      'anti-claude-haiku-4-5-20251001',
      { thinkingType: 'adaptive', effort: 'high' },
      { target: 'antigravity' },
    )
    assert.equal(haikuAdaptive.mode, 'enabled_only')
    assert.equal(haikuAdaptive.strippedUnsupportedAdaptive, true)
    assert.deepEqual(haikuAdaptive.anthropicThinking, { type: 'enabled', budget_tokens: 16384 })
    assert.equal(haikuAdaptive.outputEffort, null)

    const sonnetAdaptive = resolveThinkingFormatForModel(
      'anti-claude-sonnet-4.6',
      { thinkingType: 'adaptive', effort: 'high' },
      { target: 'antigravity' },
    )
    assert.equal(sonnetAdaptive.mode, 'adaptive_or_enabled')
    assert.equal(sonnetAdaptive.strippedUnsupportedAdaptive, false)
    assert.deepEqual(sonnetAdaptive.anthropicThinking, { type: 'adaptive' })
    assert.equal(sonnetAdaptive.outputEffort, 'high')

    // 5. Inline media MIME matrix (single-rule positive & negative checks)
    assert.deepEqual(classifyGeminiInlineMediaMime('image/png', { target: 'antigravity' }), {
      mime: 'image/png',
      kind: 'native_image',
      supportedAsBinary: true,
      decodableAsText: false,
    })
    assert.deepEqual(classifyGeminiInlineMediaMime('text/markdown; charset=utf-8', { target: 'antigravity' }), {
      mime: 'text/markdown',
      kind: 'decodable_text',
      supportedAsBinary: false,
      decodableAsText: true,
    })
    assert.equal(isDecodableInlineTextMime('application/problem+json'), true)
    assert.equal(isDecodableInlineTextMime('application/x-yaml'), true)
    assert.equal(isDecodableInlineTextMime('image/svg+xml'), false, 'SVG must remain image/unsupported, never text')
    assert.equal(isSupportedGeminiInlineBinaryMime('application/pdf', { target: 'antigravity' }), false)
    assert.equal(isSupportedGeminiInlineBinaryMime('application/pdf', { target: 'gemini' }), true)
    assert.equal(isSupportedGeminiInlineBinaryMime('audio/mpeg', { target: 'gemini' }), true)
    assert.equal(isSupportedGeminiInlineBinaryMime('audio/mpeg', { target: 'antigravity' }), false)

    // 6. Custom policy aliases, preview base fallback, and dotted Claude canonicalization
    syncGeminiIdsIntoPolicy([{ id: 'gemini-4.5-pro-low' }, { id: 'gemini-4.5-pro-high' }])
    const pol = getGeminiModelPolicy()
    pol.models['gemini-4.5-pro'].enabled = true
    pol.models['gemini-4.5-pro'].aliases = ['g45p']
    saveGeminiModelPolicy(pol)
    const aliasMap = getGeminiPolicyAliasMap()
    assert.deepEqual(aliasMap.g45p, { id: 'gemini-4.5-pro', effort: '' })
    assert.equal(resolveCanonicalGeminiModelId('g45p(high)').canonicalId, 'gemini-4.5-pro')
    assert.equal(resolveCanonicalGeminiModelId('g45p(high)').impliedEffort, 'high')

    const customHit = resolveUpstreamModel('g45p(high)', ['gemini-4.5-pro-low', 'gemini-4.5-pro-high'], { aliasMap })
    assert.equal(customHit?.publicId, 'gemini-4.5-pro')
    assert.equal(customHit?.upstreamModel, 'gemini-4.5-pro-high')
    assert.equal(customHit?.resolvedEffort, 'high')

    const previewFallback = resolveUpstreamModel('gemini-3.1-pro-preview-high', [
      'gemini-3.1-pro-low',
      'gemini-3.1-pro-high',
    ])
    assert.equal(previewFallback?.publicId, 'gemini-3.1-pro')
    assert.equal(previewFallback?.upstreamModel, 'gemini-3.1-pro-high')
    assert.equal(previewFallback?.resolvedEffort, 'high')

    assert.equal(canonicalizeAntigravityClaudeSlug('anti-claude-sonnet-4.6-high'), 'anti-claude-sonnet-4-6-high')
    const dottedClaudeHit = resolveUpstreamModel('anti-claude-sonnet-4.6-high', ['claude-sonnet-4-6-high'])
    assert.equal(dottedClaudeHit?.publicId, 'anti-claude-sonnet-4-6')
    assert.equal(dottedClaudeHit?.upstreamModel, 'claude-sonnet-4-6-high')
    assert.equal(dottedClaudeHit?.resolvedEffort, 'high')

    const opusThinkingHit = resolveUpstreamModel('anti-claude-opus-4-6', ['claude-opus-4-6-thinking'], {
      requestedEffort: 'high',
    })
    assert.equal(opusThinkingHit?.publicId, 'anti-claude-opus-4-6')
    assert.equal(opusThinkingHit?.upstreamModel, 'claude-opus-4-6-thinking')
    assert.equal(opusThinkingHit?.resolvedEffort, 'high')

    assert.equal(resolveUpstreamModel('ag-claude-opus-4-6', ['claude-opus-4-6-thinking']), null)
    assert.equal(
      resolveUpstreamModel('claude-opus-4-6', ['claude-opus-4-6-thinking'], { allowUnprefixedNonGemini: false }),
      null,
    )
    assert.equal(
      resolveUpstreamModel('claude-opus-4-6', ['claude-opus-4-6-thinking'], { allowUnprefixedNonGemini: true }),
      null,
      'bare claude-* must never route to Antigravity even when allowUnprefixedNonGemini is true',
    )
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('loadGeminiModelPolicy v3->v5 migration preserves admin settings on source=google and sync never re-enables disabled models', async () => {
  const { resolvePrice } = await import('../../src/lib/admin/price-catalog.mjs')
  const { calculateCost } = await import('../../src/lib/admin/pricing.mjs')
  // Builtin rates exist for newly default-enabled Gemini 3.6/3.7 Flash models
  for (const id of ['gemini-3.6-flash', 'gemini-3.7-flash']) {
    const p = resolvePrice(id)
    assert.equal(p?.id, id, `${id} must resolve from builtin rates`)
    assert.equal(p?.platform, 'google')
    const cost = calculateCost({ input_tokens: 1_000_000, output_tokens: 1_000_000 }, id)
    assert.equal(cost.known, true)
    assert.equal(cost.input_cost, 0.5)
    assert.equal(cost.output_cost, 3)
  }

  // 1. v3 + source='google' (the real production shape after catalog-monitor runs):
  //    existing enabled flags & default_effort must be preserved; missing v4 seeds are backfilled;
  //    missing allow_third_party_models defaults to true, while explicit false is preserved.
  const v3Missing3p = makeMemorySettings({
    gemini_model_policy: {
      version: 1,
      seed_version: 3,
      source: 'google',
      platform: 'google',
      models: {
        'gemini-3.8-flash': { id: 'gemini-3.8-flash', enabled: false, params: { default_effort: 'low' } },
        'gemini-2.5-pro': { id: 'gemini-2.5-pro', enabled: true, params: { default_effort: 'low' } },
        'gemini-4-neon': { id: 'gemini-4-neon', enabled: true, params: { default_effort: 'medium' } },
      },
    },
  })
  setGeminiModelPolicyTestHooks({ settings: v3Missing3p })
  try {
    const migrated = loadGeminiModelPolicy({ force: true })
    assert.equal(migrated.seed_version, 6)
    assert.equal(migrated.allow_third_party_models, true)
    assert.equal(migrated.models['gemini-3.8-flash'].enabled, false)
    assert.equal(migrated.models['gemini-2.5-pro'].enabled, true)
    assert.equal(migrated.models['gemini-4-neon'].params.default_effort, 'medium')
    assert.equal(migrated.models['anti-claude-opus-4-6'].enabled, true)
    assert.equal(migrated.models['gemini-3.6-flash'].enabled, true)
    assert.equal(migrated.models['gemini-3.7-flash'].enabled, true)
    assert.equal(migrated.models['gemini-3.1-pro'].enabled, true)

    // Explicit allow_third_party_models: false in v3 must NOT be flipped to true
    const v3ExplicitFalse = makeMemorySettings({
      gemini_model_policy: {
        version: 1,
        seed_version: 3,
        source: 'google',
        platform: 'google',
        allow_third_party_models: false,
        models: {
          'gemini-3.8-flash': { id: 'gemini-3.8-flash', enabled: false, params: { default_effort: 'low' } },
          'gemini-2.5-pro': { id: 'gemini-2.5-pro', enabled: true, params: { default_effort: 'low' } },
          'gemini-4-neon': { id: 'gemini-4-neon', enabled: true, params: { default_effort: 'medium' } },
        },
      },
    })
    setGeminiModelPolicyTestHooks({ settings: v3ExplicitFalse })
    const migratedFalse = loadGeminiModelPolicy({ force: true })
    assert.equal(migratedFalse.seed_version, 6)
    assert.equal(migratedFalse.allow_third_party_models, false)
    assert.equal(migratedFalse.models['gemini-3.8-flash'].enabled, false)
    assert.equal(migratedFalse.models['gemini-2.5-pro'].enabled, true)
    assert.equal(migratedFalse.models['gemini-4-neon'].params.default_effort, 'medium')

    // v5 -> v6 migration: renames persisted ag-claude-* to anti-claude-*, preserves settings & prefers existing anti-claude-*
    const v5Settings = makeMemorySettings({
      gemini_model_policy: {
        seed_version: 5,
        source: 'panel',
        platform: 'google',
        allow_third_party_models: true,
        models: {
          'ag-claude-opus-4-6': {
            id: 'ag-claude-opus-4-6',
            display_name: 'Legacy Opus',
            enabled: false,
            params: { default_effort: 'high', default_effort_pinned: true },
          },
          'ag-claude-sonnet-4-6': {
            id: 'ag-claude-sonnet-4-6',
            display_name: 'Legacy Sonnet',
            enabled: false,
          },
          'anti-claude-sonnet-4-6': {
            id: 'anti-claude-sonnet-4-6',
            display_name: 'Preferred Sonnet',
            enabled: true,
          },
          'ag-gpt-oss-120b-medium': {
            id: 'ag-gpt-oss-120b-medium',
            enabled: true,
          },
        },
      },
    })
    setGeminiModelPolicyTestHooks({ settings: v5Settings })
    const migratedV6 = loadGeminiModelPolicy({ force: true })
    assert.equal(migratedV6.seed_version, 6)
    assert.equal(migratedV6.models['ag-claude-opus-4-6'], undefined)
    assert.equal(migratedV6.models['ag-claude-sonnet-4-6'], undefined)
    assert.equal(migratedV6.models['anti-claude-opus-4-6']?.enabled, false)
    assert.equal(migratedV6.models['anti-claude-opus-4-6']?.params?.default_effort, 'high')
    assert.equal(migratedV6.models['anti-claude-sonnet-4-6']?.display_name, 'Preferred Sonnet')
    assert.equal(migratedV6.models['anti-claude-sonnet-4-6']?.enabled, true)
    assert.equal(migratedV6.models['ag-gpt-oss-120b-medium']?.enabled, true)
    assert.equal(isGeminiModelEnabled(migratedV6, 'ag-claude-sonnet-4-6'), false)

    // 2. Panel disables anti-claude-opus-4-6 -> 1st catalog sync (writes source='google') ->
    //    2nd OAuth slot sync with default_enabled: true must keep it disabled.
    const fresh = makeMemorySettings()
    setGeminiModelPolicyTestHooks({ settings: fresh })
    const pol = loadGeminiModelPolicy({ force: true })
    pol.models['anti-claude-opus-4-6'].enabled = false
    saveGeminiModelPolicy(pol)
    assert.equal(getGeminiModelPolicy().models['anti-claude-opus-4-6'].enabled, false)

    syncGeminiIdsIntoPolicy([{ id: 'anti-claude-opus-4-6', supported_efforts: ['low', 'high'] }], { source: 'google' })
    assert.equal(getGeminiModelPolicy().models['anti-claude-opus-4-6'].enabled, false)

    syncGeminiIdsIntoPolicy(
      [{ id: 'anti-claude-opus-4-6', supported_efforts: ['low', 'high'], default_enabled: true }],
      {
        source: 'google',
      },
    )
    assert.equal(getGeminiModelPolicy().models['anti-claude-opus-4-6'].enabled, false)
    assert.equal(isGeminiModelEnabled(getGeminiModelPolicy(), 'anti-claude-opus-4-6'), false)
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('ultra effort maps to xhigh and resolves to gemini-4-neon-xhigh (clamped to high on carbon)', () => {
  const settings = makeMemorySettings()
  setGeminiModelPolicyTestHooks({ settings })
  try {
    assert.equal(normalizeInboundEffortSignal('ultra'), 'xhigh')
    assert.equal(clampEffortToSupported('ultra', ['low', 'medium', 'high', 'xhigh']), 'xhigh')
    assert.equal(clampEffortToSupported('ultra', ['low', 'medium', 'high']), 'high')
    assert.equal(thinkingBudgetFromEffort('ultra'), 24576)

    const absParen = abstractGeminiModelId('gemini-4-neon(ultra)', 'google')
    assert.equal(absParen.baseId, 'gemini-4-neon')
    assert.equal(absParen.effort, 'xhigh')

    const absSuffix = abstractGeminiModelId('gemini-4-neon-ultra', 'google')
    assert.equal(absSuffix.baseId, 'gemini-4-neon')
    assert.equal(absSuffix.effort, 'xhigh')

    const canonSuffix = resolveCanonicalGeminiModelId('gemini-4-neon-ultra')
    assert.equal(canonSuffix.canonicalId, 'gemini-4-neon')
    assert.equal(canonSuffix.impliedEffort, 'xhigh')

    const canonParen = resolveCanonicalGeminiModelId('gemini-4-neon(ultra)')
    assert.equal(canonParen.canonicalId, 'gemini-4-neon')
    assert.equal(canonParen.impliedEffort, 'xhigh')

    const available = [
      'gemini-4-neon-low',
      'gemini-4-neon-medium',
      'gemini-4-neon-high',
      'gemini-4-neon-xhigh',
      'gemini-4-carbon-low',
      'gemini-4-carbon-medium',
      'gemini-4-carbon-high',
    ]
    const neonResolved = resolveUpstreamModel('gemini-4-neon', available, { requestedEffort: 'ultra' })
    assert.equal(neonResolved?.upstreamModel, 'gemini-4-neon-xhigh')
    assert.equal(neonResolved?.resolvedEffort, 'xhigh')

    const carbonResolved = resolveUpstreamModel('gemini-4-carbon', available, { requestedEffort: 'ultra' })
    assert.equal(carbonResolved?.upstreamModel, 'gemini-4-carbon-high')
    assert.equal(carbonResolved?.resolvedEffort, 'high')

    const neonThinking = resolveThinkingFormatForModel('gemini-4-neon', { effort: 'ultra' })
    assert.equal(neonThinking.effectiveEffort, 'xhigh')
    assert.equal(neonThinking.thinkingConfig?.thinkingLevel, 'xhigh')
    assert.equal(neonThinking.reasoningEffort, 'xhigh')

    const carbonThinking = resolveThinkingFormatForModel('gemini-4-carbon', { effort: 'ultra' })
    assert.equal(carbonThinking.effectiveEffort, 'high')
    assert.equal(carbonThinking.thinkingConfig?.thinkingLevel, 'high')
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})

test('ultra model-name notation takes the same policy-row and implied-effort paths as xhigh', () => {
  // Each assertion guards one regex/token in gemini-model-policy.mjs; the xhigh twin is the control.
  for (const [ultra, xhigh] of [
    ['gemini-4-neon-ultra', 'gemini-4-neon-xhigh'],
    ['gemini-4-neon(ultra)', 'gemini-4-neon(xhigh)'],
  ]) {
    assert.equal(extractImpliedModelEffort(ultra), 'xhigh', `${ultra} implies xhigh`)
    assert.equal(extractImpliedModelEffort(ultra), extractImpliedModelEffort(xhigh))
  }
  // findPolicyRow falls back to the base row through stripVariantSuffixes (GEMINI_VARIANT_SUFFIX_RE); the
  // -latest / -preview-* forms only resolve when `ultra` is stripped as a variant suffix before them.
  for (const [ultra, xhigh] of [
    ['gemini-4-neon-ultra-latest', 'gemini-4-neon-xhigh-latest'],
    ['gemini-2.5-flash-ultra-preview-05-20', 'gemini-2.5-flash-xhigh-preview-05-20'],
  ]) {
    assert.ok(resolveGeminiPolicyEntry(xhigh), `${xhigh} resolves to a policy row`)
    assert.equal(
      resolveGeminiPolicyEntry(ultra)?.id,
      resolveGeminiPolicyEntry(xhigh)?.id,
      `${ultra} resolves like ${xhigh}`,
    )
  }
  assert.equal(resolveGeminiPolicyEntry('gemini-4-neon-ultra')?.id, 'gemini-4-neon')
  assert.equal(resolveGeminiPolicyEntry('gemini-4-neon-ultra')?.id, resolveGeminiPolicyEntry('gemini-4-neon-xhigh')?.id)
  assert.equal(isGeminiModelEnabled('gemini-4-neon-ultra'), isGeminiModelEnabled('gemini-4-neon-xhigh'))
  // isTiered is true for a dash suffix (MODEL_TIER_SUFFIX_RE) and false for the parenthesised form.
  assert.equal(resolveCanonicalGeminiModelId('gemini-4-neon-ultra').isTiered, true)
  assert.equal(resolveCanonicalGeminiModelId('gemini-4-neon(ultra)').isTiered, false)
})

test('invalid thinking effort/budget/paren on Google models falls back to semantic auto instead of lowest tier or 404', () => {
  const settings = makeMemorySettings()
  setGeminiModelPolicyTestHooks({ settings })
  try {
    // Unrecognized effort falls back to semantic auto (`medium`), not lowest tier (`minimal`/`low`).
    assert.equal(clampEffortToSupported('bogus', ['minimal', 'low', 'medium', 'high']), 'medium')
    assert.equal(clampEffortToSupported('turbo', ['low', 'medium', 'high', 'xhigh']), 'medium')
    // Valid out-of-range effort still clamps to nearest supported tier.
    assert.equal(clampEffortToSupported('xhigh', ['low', 'medium', 'high']), 'high')
    assert.equal(clampEffortToSupported('minimal', ['low', 'medium', 'high', 'xhigh']), 'low')

    // Invalid parenthesized effort on Google Gemini model resolves via default/auto tier instead of returning null.
    const available = ['gemini-4-neon-low', 'gemini-4-neon-medium', 'gemini-4-neon-high', 'gemini-4-neon-xhigh']
    const resolvedInvalidParen = resolveUpstreamModel('gemini-4-neon(bogus)', available, { defaultEffort: 'medium' })
    assert.equal(resolvedInvalidParen?.publicId, 'gemini-4-neon')
    assert.equal(resolvedInvalidParen?.upstreamModel, 'gemini-4-neon-medium')
    assert.equal(resolvedInvalidParen?.resolvedEffort, 'medium')

    // resolveThinkingFormatForModel falls back to semantic auto on invalid effort, budget, or type.
    for (const badInput of [
      { effort: 'bogus' },
      { budgetTokens: -99 },
      { budgetTokens: 'not-a-number' },
      { thinkingType: 'unknown_mode' },
      { invalidFallback: true },
    ]) {
      const res = resolveThinkingFormatForModel('gemini-4-neon', badInput)
      assert.equal(res.effectiveEffort, 'medium')
      assert.deepEqual(res.thinkingConfig, { includeThoughts: true, thinkingLevel: 'medium' })
    }
  } finally {
    setGeminiModelPolicyTestHooks(null)
  }
})
