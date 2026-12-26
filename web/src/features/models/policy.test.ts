import { describe, expect, it } from 'vitest'
import {
  apiModelStatus,
  catalogFacts,
  fastAliasState,
  filterModels,
  flattenApiModels,
} from './policy'
import {
  fmtBaseRates,
  fmtCacheWrite,
  fmtOauthMultiplier,
} from './price-display'

describe('catalogFacts', () => {
  it('reports 未同步 instead of seed constants', () => {
    const facts = catalogFacts({
      id: 'gpt-6-luna',
      capabilities: { context_window: 272000 },
    })
    expect(facts.synced).toBe(false)
    expect(facts.context).toBe('未同步')
    expect(facts.efforts).toBe('未同步')
  })

  it('formats synced upstream facts with OpenAI terms', () => {
    const facts = catalogFacts({
      id: 'gpt-6-luna',
      catalog: {
        context_window: 272000,
        max_context_window: 1050000,
        default_reasoning_level: 'medium',
        supported_reasoning_levels: ['low', 'medium', 'high'],
        service_tiers: [
          { id: 'priority', name: 'fast' },
          { id: 'flex', name: 'flex' },
        ],
        input_modalities: ['text', 'image'],
        supports_search_tool: true,
        supports_parallel_tool_calls: false,
        visibility: 'hide',
        synced_at: '2026-10-22T00:00:00.000Z',
      },
    })
    expect(facts).toMatchObject({
      synced: true,
      context: '272K',
      maxContext: '1.05M',
      defaultEffort: 'medium',
      efforts: 'low / medium / high',
      tierNames: 'fast / flex',
      tiers: 'fast（priority） / flex',
      input: '文本 / 图像',
      search: '支持',
      parallel: '不支持',
      visibility: '隐藏',
    })
  })

  it('distinguishes an empty tier list from a missing one', () => {
    expect(
      catalogFacts({ id: 'a', catalog: { service_tiers: [] } }).tiers
    ).toBe('无')
    expect(catalogFacts({ id: 'a', catalog: {} }).tiers).toBe('—')
    expect(
      catalogFacts({ id: 'a', catalog: { service_tiers: [] } }).tierNames
    ).toBe('无')
  })
})

describe('fastAliasState', () => {
  it('requires an explicitly declared priority tier', () => {
    const model = { id: 'gpt-6-luna', enabled: true, expose_fast: true }
    expect(fastAliasState(model)).toMatchObject({
      alias: 'gpt-6-luna-fast',
      enabled: true,
      available: false,
    })
    expect(fastAliasState(model).reason).toContain('priority')
  })

  it('shows the enabled Fast alias when the catalog has priority', () => {
    expect(
      fastAliasState({
        id: 'gpt-6-luna',
        enabled: true,
        expose_fast: true,
        catalog: { service_tiers: [{ id: 'priority', name: 'fast' }] },
      })
    ).toEqual({
      alias: 'gpt-6-luna-fast',
      enabled: true,
      available: true,
      reason: '',
    })
  })
})

describe('unified model filtering and pricing helpers', () => {
  it('filters by effective live ids when onlyLive is enabled', () => {
    const models = [{ id: 'm1' }, { id: 'm2' }]
    const effective = new Set(['m2'])
    expect(
      filterModels(models, {}, '', 'all', 'all', false, effective).map(
        (m) => m.id
      )
    ).toEqual(['m1', 'm2'])
    expect(
      filterModels(models, {}, '', 'all', 'all', true, effective).map(
        (m) => m.id
      )
    ).toEqual(['m2'])
  })

  it('uses unified input / output / cache_read order and formats OAuth multipliers', () => {
    const price = {
      input: 2,
      output: 12,
      cache_read: 0.2,
      cache_5m: 2.5,
      cache_1h: 4,
    }
    expect(fmtBaseRates(price)).toBe('$2.00 / $12.00 / $0.200')
    expect(fmtOauthMultiplier(3)).toBe('×3')
    expect(fmtOauthMultiplier(1.5)).toBe('×1.5')
    expect(fmtOauthMultiplier(1)).toBeNull()
    expect(fmtOauthMultiplier(null)).toBeNull()
    expect(fmtOauthMultiplier(0)).toBeNull()
    expect(fmtCacheWrite(price, 'anthropic')).toBe('$2.50 / $4.00')
    expect(fmtCacheWrite(price, 'openai')).toBe('$2.50')
    expect(
      fmtCacheWrite({ ...price, cache_5m: 0, cache_1h: 0 }, 'google')
    ).toBe('不适用')
  })

  it('handles both new ?view=models fields and legacy API channel payloads', () => {
    const rows = flattenApiModels([
      {
        id: 'ep-new',
        name: 'DeepSeek',
        protocol: 'openai',
        prefix: 'ds',
        disabled: false,
        available: true,
        models: [
          { name: 'deepseek-chat', alias: 'ds-chat', pricing: null },
          { name: 'deepseek-reasoner', alias: '', pricing: null },
        ],
      },
      {
        id: 'ep-legacy',
        protocol: 'anthropic',
        disabled: false,
        models: [{ name: 'claude-3-7-sonnet', alias: 'my-claude' }],
      },
      {
        id: 'ep-down',
        protocol: 'openai',
        disabled: true,
        available: false,
        models: [{ name: 'qwen-max' }],
      },
    ])
    expect(rows.map((r) => r.publicId)).toEqual([
      'ds/ds-chat',
      'ds/deepseek-reasoner',
      'my-claude',
      'qwen-max',
    ])
    expect(rows[0].alias).toBe('ds-chat')
    expect(rows[0].name).toBe('deepseek-chat')
    expect(rows[1].alias).toBe('deepseek-reasoner')
    expect(apiModelStatus(rows[0])).toEqual({
      label: '对外',
      live: true,
      variant: 'default',
    })
    expect(apiModelStatus(rows[2])).toEqual({
      label: '未上报',
      live: false,
      variant: 'secondary',
    })
    expect(apiModelStatus(rows[3])).toEqual({
      label: '停用',
      live: false,
      variant: 'outline',
    })
  })
})
