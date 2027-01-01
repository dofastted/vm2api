import { createElement, type ReactNode } from 'react'
import {
  QueryClient,
  QueryClientProvider,
  type UseMutationOptions,
  type useMutation as UseMutationFn,
} from '@tanstack/react-query'
import type { ApiKeyItem } from '@/types/panel-keys'
import type {
  SchedulerExplainResponse,
  SchedulerPool,
} from '@/types/panel-pools'
import { readFileSync } from 'node:fs'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import * as apiModule from '@/lib/api'
import { keyScopePreviewQueryOptions } from '@/features/keys/queries'
import * as poolsApiModule from './api'
import { PoolKeysTab } from './keys-tab'
import {
  analyzeMemberConflicts,
  buildPoolPayload,
  classifyAnthropicModelTier,
  createDefaultPoolDraft,
  defaultSystemPromptModeForProvider,
  detectPoolModelPreset,
  formatExcludedReason,
  formatExplainSummary,
  formatTtlLabel,
  INTRA_TIER_STRATEGY_LABELS,
  isPromptLockedProvider,
  normalizeIntraTierStrategy,
  normalizePoolPromptPreset,
  normalizeProviderScope,
  POOL_LOCKED_DEFAULTS,
  POOL_MODEL_TOKEN_ANTHROPIC_LEGACY,
  POOL_MODEL_TOKEN_ANTHROPIC_NEW,
  poolModelsSummaryLabel,
  poolToDraft,
  resolveGlobalStickyPoolDefaults,
  secondsToTtlParts,
  SYSTEM_PROMPT_MAX_BYTES,
  ttlPartsToSeconds,
  validateFallbackPool,
  validatePoolPromptPolicy,
} from './pool-rules'
import { PoolPromptTab } from './prompt-tab'
import { PoolStickyTab } from './sticky-tab'

const poolsHarness = vi.hoisted(() => ({
  hooks: null as null | { values: unknown[]; cursor: number },
  confirmDialogs: [] as Array<{
    open: boolean
    title: ReactNode
    desc: ReactNode
    isLoading?: boolean
    disabled?: boolean
    onOpenChange: (open: boolean) => void
    handleConfirm?: () => void
  }>,
  buttonClicks: [] as Array<{
    label: string
    onClick?: () => void
    disabled?: boolean
  }>,
  pendingPredicate: null as
    | null
    | ((opts: UseMutationOptions<unknown, Error, unknown, unknown>) => boolean),
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!poolsHarness.hooks) return actual.useState(initial as never)
      const idx = poolsHarness.hooks.cursor++
      if (idx >= poolsHarness.hooks.values.length) {
        poolsHarness.hooks.values[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        poolsHarness.hooks.values[idx],
        (next: unknown) => {
          poolsHarness.hooks!.values[idx] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(
                  poolsHarness.hooks!.values[idx]
                )
              : next
        },
      ]
    },
    useEffect: (
      effect: () => void | (() => void),
      deps?: readonly unknown[]
    ) => {
      if (poolsHarness.hooks) return
      return actual.useEffect(effect, deps)
    },
  }
})

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children: unknown }) =>
    createElement('a', null, children as never),
}))

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useMutation: ((
      options: UseMutationOptions<unknown, Error, unknown, unknown>,
      qc?: QueryClient
    ) => {
      const result = (actual.useMutation as typeof UseMutationFn)(options, qc)
      if (!poolsHarness.hooks) return result
      const mutateSpy = vi.fn((vars: unknown) =>
        options.mutationFn ? options.mutationFn(vars, {} as never) : undefined
      )
      return {
        ...result,
        isPending: Boolean(poolsHarness.pendingPredicate?.(options)),
        mutate: mutateSpy,
      }
    }) as typeof UseMutationFn,
  }
})

vi.mock('@/components/confirm-dialog', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/confirm-dialog')>()
  return {
    ConfirmDialog: (props: (typeof poolsHarness.confirmDialogs)[number]) => {
      poolsHarness.confirmDialogs.push(props)
      return actual.ConfirmDialog(props as never)
    },
  }
})

vi.mock('@/components/ui/alert-dialog', () => ({
  AlertDialog: ({
    open,
    children,
  }: {
    open?: boolean
    children?: ReactNode
  }) =>
    open
      ? createElement('div', { 'data-slot': 'alert-dialog' }, children)
      : null,
  AlertDialogContent: ({ children }: { children?: ReactNode }) =>
    createElement('div', { 'data-slot': 'alert-dialog-content' }, children),
  AlertDialogHeader: ({ children }: { children?: ReactNode }) =>
    createElement('div', null, children),
  AlertDialogFooter: ({ children }: { children?: ReactNode }) =>
    createElement('div', null, children),
  AlertDialogTitle: ({ children }: { children?: ReactNode }) =>
    createElement('h2', null, children),
  AlertDialogDescription: ({ children }: { children?: ReactNode }) =>
    createElement('div', null, children),
  AlertDialogCancel: ({
    children,
    disabled,
  }: {
    children?: ReactNode
    disabled?: boolean
  }) => createElement('button', { type: 'button', disabled }, children),
  AlertDialogAction: ({
    children,
    disabled,
  }: {
    children?: ReactNode
    disabled?: boolean
  }) => createElement('button', { type: 'button', disabled }, children),
}))

vi.mock('@/components/ui/button', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/button')>()
  const textOf = (node: unknown): string => {
    if (typeof node === 'string' || typeof node === 'number')
      return String(node)
    if (Array.isArray(node)) return node.map(textOf).join('')
    if (node && typeof node === 'object' && 'props' in node) {
      return textOf(
        (node as { props?: { children?: unknown } }).props?.children
      )
    }
    return ''
  }
  return {
    ...actual,
    Button: (props: React.ComponentProps<typeof actual.Button>) => {
      poolsHarness.buttonClicks.push({
        label: textOf(props.children).trim(),
        onClick: props.onClick as (() => void) | undefined,
        disabled: props.disabled,
      })
      return actual.Button(props)
    },
  }
})

function makePool(overrides: Partial<SchedulerPool> = {}): SchedulerPool {
  return {
    id: 'pool_aaaaaaaa',
    slug: 'pool-a',
    name: 'Pool A',
    description: '',
    enabled: true,
    exclusive_members: false,
    provider_scope: 'anthropic',
    plan_tags: ['max_20x'],
    pool_role: 'primary',
    sort_order: 0,
    fallback_pool_id: null,
    allow_cross_prompt_fallback: false,
    intra_tier_strategy: 'least_inflight_swrr',
    session_queue_max: 16,
    session_queue_timeout_ms: 60000,
    queue_wait_ms: 15000,
    queue_max: 50,
    machine_sticky_enabled: true,
    machine_ttl_seconds: 604800,
    session_sticky_enabled: true,
    session_ttl_seconds: 86400,
    session_busy_wait_ms: 0,
    session_overflow_policy: 'spill_immediately',
    system_prompt_mode: 'official',
    system_prompt_preset: 'official_full',
    system_prompt_text: '',
    client_system_policy: 'prepend_pool',
    jev_profile: 'inherit_global',
    members: [],
    ...overrides,
  }
}

describe('v4 locked defaults & provider prompt lock', () => {
  it('enforces all v4 locked default values on new pool drafts', () => {
    expect(POOL_LOCKED_DEFAULTS.exclusive_members).toBe(false)
    expect(POOL_LOCKED_DEFAULTS.session_overflow_policy).toBe('wait_then_spill')
    expect(POOL_LOCKED_DEFAULTS.session_busy_wait_ms).toBe(5000)
    expect(POOL_LOCKED_DEFAULTS.machine_ttl_seconds).toBe(604800)
    expect(POOL_LOCKED_DEFAULTS.session_ttl_seconds).toBe(86400)
    expect(POOL_LOCKED_DEFAULTS.session_queue_max).toBe(16)
    expect(POOL_LOCKED_DEFAULTS.intra_tier_strategy).toBe('inherit')
    expect(POOL_LOCKED_DEFAULTS.session_queue_timeout_ms).toBe(60000)
    expect(POOL_LOCKED_DEFAULTS.system_prompt_mode).toBe('inherit_global')

    const draft = createDefaultPoolDraft()
    expect(draft.intra_tier_strategy).toBe('inherit')
    expect(draft.exclusive_members).toBe(false)
    expect(draft.session_overflow_policy).toBe('wait_then_spill')
    expect(draft.session_busy_wait_ms).toBe(5000)
    expect(draft.machine_ttl_seconds).toBe(604800)
    expect(draft.session_ttl_seconds).toBe(86400)
    expect(draft.session_queue_max).toBe(16)
    expect(draft.session_queue_timeout_ms).toBe(60000)
    expect(draft.system_prompt_mode).toBe('inherit_global')

    expect(defaultSystemPromptModeForProvider('anthropic')).toBe(
      'inherit_global'
    )
    expect(defaultSystemPromptModeForProvider('mixed')).toBe('inherit_global')
    expect(defaultSystemPromptModeForProvider('api')).toBe('inherit_global')
    expect(defaultSystemPromptModeForProvider('openai')).toBe('passthrough')
    expect(
      buildPoolPayload({
        ...draft,
        name: 'Inherit Pool',
        slug: 'inherit-pool',
      }).intra_tier_strategy
    ).toBe('inherit')
    expect(
      buildPoolPayload({
        ...draft,
        name: 'Cache Pool',
        slug: 'cache-pool',
        intra_tier_strategy: 'cache_first',
      }).intra_tier_strategy
    ).toBe('cache_first')
    expect(
      buildPoolPayload({
        ...draft,
        name: 'Cache Pool Zero Idle',
        slug: 'cache-pool-zero-idle',
        intra_tier_strategy: 'cache_first',
        unbound_idle_first_window_seconds: 0,
      }).unbound_idle_first_window_seconds
    ).toBe(0)
    expect(
      buildPoolPayload({
        ...draft,
        name: 'Cache Pool Inherit Idle',
        slug: 'cache-pool-inherit-idle',
        intra_tier_strategy: 'cache_first',
        unbound_idle_first_window_seconds: null,
      }).unbound_idle_first_window_seconds
    ).toBeNull()
    expect(defaultSystemPromptModeForProvider('google')).toBe('passthrough')
    expect(defaultSystemPromptModeForProvider('gemini')).toBe('passthrough')

    expect(
      createDefaultPoolDraft({ provider_scope: 'mixed' }).system_prompt_mode
    ).toBe('inherit_global')
    expect(
      createDefaultPoolDraft({ provider_scope: 'api' }).system_prompt_mode
    ).toBe('inherit_global')
    expect(
      createDefaultPoolDraft({ provider_scope: 'openai' }).system_prompt_mode
    ).toBe('passthrough')
    expect(
      createDefaultPoolDraft({ provider_scope: 'google' }).system_prompt_mode
    ).toBe('passthrough')

    const missingModeDraft = poolToDraft(
      makePool({
        provider_scope: 'anthropic',
        system_prompt_mode: '' as SchedulerPool['system_prompt_mode'],
      })
    )
    expect(missingModeDraft.system_prompt_mode).toBe('inherit_global')

    expect(normalizePoolPromptPreset('official_303')).toBe('official_full')
    expect(normalizePoolPromptPreset('official')).toBe('official')
    expect(
      poolToDraft(
        makePool({
          system_prompt_preset:
            'official_303' as unknown as SchedulerPool['system_prompt_preset'],
        })
      ).system_prompt_preset
    ).toBe('official_full')
  })

  it('inherits only the global sticky TTLs for new pool drafts, clamped to pool TTL bounds, and never copies the enabled switches', () => {
    expect(resolveGlobalStickyPoolDefaults(null)).toEqual({
      machine_ttl_seconds: 604800,
      session_ttl_seconds: 86400,
    })

    const customSticky = resolveGlobalStickyPoolDefaults({
      sticky: {
        enabled: false,
        machine_enabled: false,
        machine_ttl_seconds: 172800,
        session_ttl_seconds: 7200,
        ttl_seconds: 86400,
      },
    })
    expect(customSticky).toEqual({
      machine_ttl_seconds: 172800,
      session_ttl_seconds: 7200,
    })

    const draftFromGlobal = createDefaultPoolDraft(customSticky)
    expect(draftFromGlobal.machine_ttl_seconds).toBe(172800)
    expect(draftFromGlobal.session_ttl_seconds).toBe(7200)
    expect(draftFromGlobal.machine_sticky_enabled).toBe(
      POOL_LOCKED_DEFAULTS.machine_sticky_enabled
    )
    expect(draftFromGlobal.session_sticky_enabled).toBe(
      POOL_LOCKED_DEFAULTS.session_sticky_enabled
    )

    const legacyAliases = resolveGlobalStickyPoolDefaults({
      sticky: {
        device_ttl_seconds: 10,
        ttl_seconds: 9999999,
      },
    })
    expect(legacyAliases).toEqual({
      machine_ttl_seconds: 60,
      session_ttl_seconds: 604800,
    })

    expect(
      resolveGlobalStickyPoolDefaults({
        sticky: { machine_ttl_seconds: 99999999, session_ttl_seconds: 1 },
      })
    ).toEqual({ machine_ttl_seconds: 2592000, session_ttl_seconds: 60 })
  })

  it('locks openai and google (including gemini alias) pools to passthrough', () => {
    expect(normalizeProviderScope('gemini')).toBe('google')
    expect(isPromptLockedProvider('openai')).toBe(true)
    expect(isPromptLockedProvider('google')).toBe(true)
    expect(isPromptLockedProvider('gemini')).toBe(true)
    expect(isPromptLockedProvider('anthropic')).toBe(false)
    expect(isPromptLockedProvider('mixed')).toBe(false)
    expect(isPromptLockedProvider('api')).toBe(false)

    for (const scope of ['openai', 'google'] as const) {
      const bad = validatePoolPromptPolicy({
        provider_scope: scope,
        system_prompt_mode: 'official',
      })
      expect(bad.ok).toBe(false)
      expect(bad.code).toBe('pool_prompt_unsupported_provider')

      const ok = validatePoolPromptPolicy({
        provider_scope: scope,
        system_prompt_mode: 'passthrough',
      })
      expect(ok.ok).toBe(true)

      const payload = buildPoolPayload({
        ...createDefaultPoolDraft({ provider_scope: scope }),
        name: `${scope}-pool`,
        system_prompt_mode: 'override',
        system_prompt_text: 'should be stripped',
      })
      expect(payload.system_prompt_mode).toBe('passthrough')
      expect(payload.system_prompt_text).toBe('')
    }
  })

  it('enforces 64 KiB UTF-8 limit on override/append prompt text', () => {
    const oversized = '中'.repeat(Math.ceil(SYSTEM_PROMPT_MAX_BYTES / 3) + 1)
    const res = validatePoolPromptPolicy({
      provider_scope: 'anthropic',
      system_prompt_mode: 'override',
      system_prompt_text: oversized,
    })
    expect(res.ok).toBe(false)
    expect(res.code).toBe('prompt_too_large')
    expect(res.bytes).toBeGreaterThan(SYSTEM_PROMPT_MAX_BYTES)
  })

  it('hides System Prompt editor for openai/google pools and shows 6-mode selector for anthropic', () => {
    const qc = new QueryClient()
    const googleHtml = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: qc },
        createElement(PoolPromptTab, {
          pool: makePool({
            provider_scope: 'google',
            system_prompt_mode: 'passthrough',
          }),
        })
      )
    )
    expect(googleHtml).toContain(
      'OpenAI / Google 分组池不使用 System Prompt 注入（恒透传）'
    )
    expect(googleHtml).not.toContain('选择 Anthropic 池级 System Prompt 策略')

    const anthropicOverrideHtml = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: qc },
        createElement(PoolPromptTab, {
          pool: makePool({
            provider_scope: 'anthropic',
            system_prompt_mode: 'override',
            system_prompt_text: 'hello',
          }),
        })
      )
    )
    expect(anthropicOverrideHtml).toContain('官方提示词')
    expect(anthropicOverrideHtml).toContain('0注入')
    expect(anthropicOverrideHtml).toContain('客户端自带 system 合并策略')
    expect(anthropicOverrideHtml).not.toContain('prompt_version')

    const anthropicZeroHtml = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: qc },
        createElement(PoolPromptTab, {
          pool: makePool({
            provider_scope: 'anthropic',
            system_prompt_mode: 'zero_inject',
          }),
        })
      )
    )
    expect(anthropicZeroHtml).toContain('data-testid="zero-inject-notice"')
    expect(anthropicZeroHtml).toContain('Setup Token / Cookie 换票')
    expect(anthropicZeroHtml).toContain('封号率极高')
    expect(anthropicZeroHtml).not.toContain('prompt_version')

    const anthropicAppendHtml = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: qc },
        createElement(PoolPromptTab, {
          pool: makePool({
            provider_scope: 'anthropic',
            system_prompt_mode: 'append',
            system_prompt_text: 'tail',
          }),
        })
      )
    )
    expect(anthropicAppendHtml).not.toContain('客户端自带 system 合并策略')
  })
})

describe('TTL unit conversions', () => {
  it('converts between seconds and days/hours/minutes cleanly', () => {
    expect(secondsToTtlParts(604800, 'days')).toEqual({
      value: 7,
      unit: 'days',
    })
    expect(secondsToTtlParts(86400, 'hours')).toEqual({
      value: 24,
      unit: 'hours',
    })
    expect(secondsToTtlParts(1800)).toEqual({
      value: 30,
      unit: 'minutes',
    })
    expect(ttlPartsToSeconds(7, 'days')).toBe(604800)
    expect(ttlPartsToSeconds(24, 'hours')).toBe(86400)
    expect(ttlPartsToSeconds(15, 'minutes')).toBe(900)
    expect(formatTtlLabel(604800)).toBe('7 天')
    expect(formatTtlLabel(86400)).toBe('24 小时')
    expect(formatTtlLabel(3600)).toBe('1 小时')
    expect(formatTtlLabel(900)).toBe('15 分钟')
  })
})

describe('cross-pool member conflict & D1 risk rules', () => {
  const officialPool = makePool({
    id: 'pool_official',
    name: '官方提示词池',
    provider_scope: 'anthropic',
    system_prompt_mode: 'official',
    members: [
      {
        node_type: 'claude_vm',
        node_id: 'vm-crag-1',
        enabled: true,
        member_role: 'active',
        weight_tier_override: null,
        sub_weight_override: null,
        member_order: 0,
      },
      {
        node_type: 'claude_vm',
        node_id: 'vm-cli-1',
        enabled: true,
        member_role: 'active',
        weight_tier_override: null,
        sub_weight_override: null,
        member_order: 1,
      },
    ],
  })

  const zeroPool = makePool({
    id: 'pool_zero',
    name: '0注入池',
    provider_scope: 'anthropic',
    system_prompt_mode: 'zero_inject',
  })

  const exclusivePool = makePool({
    id: 'pool_exclusive',
    name: '高敏独享池',
    exclusive_members: true,
    provider_scope: 'anthropic',
    system_prompt_mode: 'official',
  })

  it('warns (but allows, D1) when Anthropic CRAG VM joins another Prompt mode pool', () => {
    const res = analyzeMemberConflicts({
      targetPool: zeroPool,
      candidate: {
        node_type: 'claude_vm',
        node_id: 'vm-crag-1',
        runtime_kind: 'crag',
      },
      allPools: [officialPool, zeroPool],
    })
    expect(res.level).toBe('warning')
    if (res.level === 'warning') {
      expect(res.reason).toBe('crag_cross_prompt')
      expect(res.message).toContain('风控警告')
      expect(res.message).toContain('官方提示词池')
    }
  })

  it('blocks old cli-node when joining a conflicting Prompt mode pool', () => {
    const res = analyzeMemberConflicts({
      targetPool: zeroPool,
      candidate: {
        node_type: 'claude_vm',
        node_id: 'vm-cli-1',
        runtime_kind: 'cli-node',
      },
      allPools: [officialPool, zeroPool],
    })
    expect(res.level).toBe('blocked')
    if (res.level === 'blocked') {
      expect(res.reason).toBe('cli_node_prompt_conflict')
    }
  })

  it('blocks reuse when exclusive_members is enabled on target or owning pool', () => {
    const targetExclusive = analyzeMemberConflicts({
      targetPool: exclusivePool,
      candidate: {
        node_type: 'claude_vm',
        node_id: 'vm-crag-1',
        runtime_kind: 'crag',
      },
      allPools: [officialPool, exclusivePool],
    })
    expect(targetExclusive.level).toBe('blocked')
    if (targetExclusive.level === 'blocked') {
      expect(targetExclusive.reason).toBe('exclusive_target')
    }

    const otherExclusivePool = makePool({
      ...exclusivePool,
      id: 'pool_other_exc',
      members: [
        {
          node_type: 'gemini_env',
          node_id: 'gem-1',
          enabled: true,
          member_role: 'active',
          weight_tier_override: null,
          sub_weight_override: null,
          member_order: 0,
        },
      ],
    })
    const ownerExclusive = analyzeMemberConflicts({
      targetPool: makePool({ id: 'pool_gem_2', provider_scope: 'google' }),
      candidate: {
        node_type: 'gemini_env',
        node_id: 'gem-1',
        runtime_kind: 'gemini',
      },
      allPools: [otherExclusivePool],
    })
    expect(ownerExclusive.level).toBe('blocked')
    if (ownerExclusive.level === 'blocked') {
      expect(ownerExclusive.reason).toBe('exclusive_other')
    }
  })

  it('validates fallback cycles, max depth 3, and cross-prompt guard', () => {
    const p1 = makePool({
      id: 'p1',
      name: 'P1',
      system_prompt_mode: 'official',
      fallback_pool_id: 'p2',
    })
    const p2 = makePool({
      id: 'p2',
      name: 'P2',
      system_prompt_mode: 'official',
      fallback_pool_id: 'p1',
    })
    const cycle = validateFallbackPool({
      sourcePool: p1,
      nextFallbackPoolId: 'p2',
      allPools: [p1, p2],
    })
    expect(cycle.ok).toBe(false)
    expect(cycle.error).toContain('环形引用')

    const crossPromptBlocked = validateFallbackPool({
      sourcePool: makePool({
        id: 'p1',
        system_prompt_mode: 'official',
        allow_cross_prompt_fallback: false,
      }),
      nextFallbackPoolId: 'pool_zero',
      allPools: [zeroPool],
    })
    expect(crossPromptBlocked.ok).toBe(false)
    expect(crossPromptBlocked.error).toContain('禁止跨 Prompt')

    const crossPromptAllowed = validateFallbackPool({
      sourcePool: makePool({
        id: 'p1',
        system_prompt_mode: 'official',
        allow_cross_prompt_fallback: true,
      }),
      nextFallbackPoolId: 'pool_zero',
      allPools: [zeroPool],
    })
    expect(crossPromptAllowed.ok).toBe(true)
    expect(crossPromptAllowed.warning).toContain('切换为目标池')
  })
})

describe('Explain result formatting', () => {
  it('formats hit pool, JEV profile, SessionGate state, affinity why, order and excluded codes', () => {
    const resp: SchedulerExplainResponse = {
      resolved_pool_id: 'pool_official',
      resolved_pool_name: '官方提示词池',
      jev_profile: 'enforce',
      session_gate: { held: true, queue_depth: 2, queue_max: 16 },
      selected_node: {
        node_key: 'claude_vm:vm-02',
        name: 'VM-02',
        effective_weight_tier: 8,
        stood_in: true,
      },
      affinity: {
        why: 'SessionSpillBusy',
        stood_in: true,
        preserve_machine_home: true,
      },
      prompt_policy: { mode: 'official', applies: true },
      order: [
        {
          node_key: 'claude_vm:vm-02',
          effective_weight_tier: 8,
          selected: true,
        },
      ],
      excluded: [
        { node_key: 'claude_vm:vm-01', reason: 'cooldown' },
        { node_key: 'claude_vm:vm-03', reason: 'quota_exhausted' },
      ],
    }

    const summary = formatExplainSummary(resp)
    expect(summary.resolvedPoolLabel).toContain('官方提示词池')
    expect(summary.selectedNodeLabel).toContain('VM-02')
    expect(summary.selectedNodeLabel).toContain('T8')
    expect(summary.selectedNodeLabel).toContain('临时替补')
    expect(summary.affinityLabel).toContain('满了就换')
    expect(summary.gateLabel).toContain('FIFO 排队 2/16')
    expect(summary.jevLabel).toBe('强制审查拦截')
    expect(summary.jevTone).toBe('neutral')
    expect(summary.promptLabel).toBe('官方提示词')
    expect(summary.orderCount).toBe(1)
    expect(summary.excludedCount).toBe(2)
    expect(summary.excludedItems[0].reasonLabel).toBe('冷却中')
    expect(summary.excludedItems[1].reasonLabel).toContain('95%')
    expect(formatExcludedReason('new_session_blocked')).toContain(
      '暂停接新会话'
    )
    expect(formatExcludedReason('new_sessions_blocked')).toContain(
      '暂停接新会话'
    )
    expect(formatExcludedReason('daily_session_limit')).toBe('今日新会话上限')

    const customSummary = formatExplainSummary({
      prompt_policy: { mode: 'custom', applies: true },
    })
    expect(customSummary.promptLabel).toBe('自定义模板（全局）')
  })
})

describe('related page regressions (/system, /keys, /settings)', () => {
  it('/system no longer calls inheritProtocolOnSlots to wipe slot overrides on save', () => {
    const source = readFileSync(
      new URL('../system/index.tsx', import.meta.url),
      'utf8'
    )
    expect(source).not.toContain('inheritProtocolOnSlots')
    expect(source).not.toContain('patchVm')
    expect(source).toContain('继承全局')
    expect(source).toContain('/pools')
  })

  it('/keys removes inline VmPoolsCard and links to /pools', () => {
    const source = readFileSync(
      new URL('../keys/key-pool-picker.tsx', import.meta.url),
      'utf8'
    )
    expect(source).not.toContain('VmPoolsCard')
    expect(source).toContain("to='/pools'")
  })

  it('matches shared golden model allowlist fixture and presets', () => {
    const golden = JSON.parse(
      readFileSync(
        new URL(
          '../../../../test/fixtures/pool-model-allowlist-golden.json',
          import.meta.url
        ),
        'utf8'
      )
    )
    for (const tc of golden.tier_cases as Array<{
      model: string
      tier: 'new' | 'legacy' | null
    }>) {
      expect(classifyAnthropicModelTier(tc.model)).toBe(tc.tier)
    }

    expect(detectPoolModelPreset([])).toBe('all')
    expect(detectPoolModelPreset([POOL_MODEL_TOKEN_ANTHROPIC_NEW])).toBe(
      'anthropic_new'
    )
    expect(detectPoolModelPreset([POOL_MODEL_TOKEN_ANTHROPIC_LEGACY])).toBe(
      'anthropic_legacy'
    )
    expect(detectPoolModelPreset(['claude-sonnet-4-6'])).toBe('custom')
    expect(
      poolModelsSummaryLabel([POOL_MODEL_TOKEN_ANTHROPIC_LEGACY])
    ).toContain('旧模型')

    const draft = createDefaultPoolDraft({
      name: 'Zero Legacy',
      allowed_models: [POOL_MODEL_TOKEN_ANTHROPIC_LEGACY],
    })
    const payload = buildPoolPayload(draft)
    expect(payload.allowed_models).toEqual([POOL_MODEL_TOKEN_ANTHROPIC_LEGACY])

    const qc = new QueryClient()
    const html = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: qc },
        createElement(PoolPromptTab, {
          pool: makePool({
            provider_scope: 'anthropic',
            system_prompt_mode: 'zero_inject',
            allowed_models: [POOL_MODEL_TOKEN_ANTHROPIC_LEGACY],
          }),
        })
      )
    )
    expect(html).toContain('Anthropic 新模型 (5-5 及以上)')
    expect(html).toContain('Anthropic 旧模型 (5-5 以前)')
    expect(html).not.toContain('筛选目录模型')
  })
})

describe('pool prompt_mask_mode & member prompt_mask_override', () => {
  it('normalizes mask modes and enforces off lock for openai/google pools', async () => {
    const {
      PROMPT_MASK_MODE_LABELS,
      normalizePromptMaskMode,
      normalizePromptMaskOverride,
      createDefaultPoolDraft,
      poolToDraft,
      buildPoolPayload,
    } = await import('./pool-rules')

    expect(Object.keys(PROMPT_MASK_MODE_LABELS)).toEqual([
      'inherit',
      'on',
      'off',
    ])
    expect(normalizePromptMaskMode('on')).toBe('on')
    expect(normalizePromptMaskMode('OFF')).toBe('off')
    expect(normalizePromptMaskMode('invalid')).toBe('inherit')
    expect(normalizePromptMaskOverride(null)).toBeNull()
    expect(normalizePromptMaskOverride('')).toBeNull()
    expect(normalizePromptMaskOverride('inherit')).toBe('inherit')
    expect(normalizePromptMaskOverride('on')).toBe('on')
    expect(normalizePromptMaskOverride('bad')).toBeNull()

    const anthDraft = createDefaultPoolDraft({
      provider_scope: 'anthropic',
      prompt_mask_mode: 'on',
    })
    expect(anthDraft.prompt_mask_mode).toBe('on')
    const anthPayload = buildPoolPayload({ ...anthDraft, name: 'anth-pool' })
    expect(anthPayload.prompt_mask_mode).toBe('on')

    const openaiDraft = createDefaultPoolDraft({
      provider_scope: 'openai',
      prompt_mask_mode: 'on',
    })
    expect(openaiDraft.prompt_mask_mode).toBe('off')
    expect(
      buildPoolPayload({ ...openaiDraft, name: 'openai-pool' }).prompt_mask_mode
    ).toBe('off')

    const googleFromPool = poolToDraft(
      makePool({
        id: 'p-g',
        slug: 'p-g',
        name: 'Google',
        provider_scope: 'google',
        system_prompt_mode: 'passthrough',
        prompt_mask_mode: 'on',
      })
    )
    expect(googleFromPool.prompt_mask_mode).toBe('off')
    expect(buildPoolPayload(googleFromPool).prompt_mask_mode).toBe('off')
  })

  it('renders PoolPromptTab prompt_mask_mode selector for Anthropic pool', async () => {
    const React = await import('react')
    const { QueryClient, QueryClientProvider } =
      await import('@tanstack/react-query')
    const { renderToStaticMarkup } = await import('react-dom/server')
    const { PoolPromptTab } = await import('./prompt-tab')

    const qc = new QueryClient()
    const html = renderToStaticMarkup(
      React.createElement(
        QueryClientProvider,
        { client: qc },
        React.createElement(PoolPromptTab, {
          pool: makePool({
            id: 'preset_anthropic_official_minimal',
            slug: 'anthropic-official-minimal',
            name: '官方最简提示词池',
            provider_scope: 'anthropic',
            system_prompt_mode: 'official',
            system_prompt_preset: 'official',
            prompt_mask_mode: 'on',
          }),
        })
      )
    )

    expect(html).toContain(
      '回包提示词遮蔽与注入 Token 扣除（prompt_mask_mode）'
    )
    expect(html).not.toContain(
      '0 注入思考签名替换（thinking_signature_replace_mode）'
    )

    const zeroHtml = renderToStaticMarkup(
      React.createElement(
        QueryClientProvider,
        { client: qc },
        React.createElement(PoolPromptTab, {
          pool: makePool({
            id: 'pool_zero_sig',
            slug: 'zero-sig',
            name: '零注入实验池',
            provider_scope: 'anthropic',
            system_prompt_mode: 'zero_inject',
            thinking_signature_replace_mode: 'on',
          }),
        })
      )
    )
    expect(zeroHtml).toContain(
      '0 注入思考签名替换（thinking_signature_replace_mode）'
    )
  })

  it('normalizes thinking_signature_replace_mode and scopes it strictly to zero_inject pools', async () => {
    const {
      THINKING_SIGNATURE_REPLACE_MODE_LABELS,
      normalizeThinkingSignatureReplaceMode,
      createDefaultPoolDraft,
      poolToDraft,
      buildPoolPayload,
    } = await import('./pool-rules')

    expect(Object.keys(THINKING_SIGNATURE_REPLACE_MODE_LABELS)).toEqual([
      'inherit',
      'on',
      'off',
    ])
    expect(normalizeThinkingSignatureReplaceMode('on')).toBe('on')
    expect(normalizeThinkingSignatureReplaceMode('OFF')).toBe('off')
    expect(normalizeThinkingSignatureReplaceMode('invalid')).toBe('inherit')

    const zeroDraft = createDefaultPoolDraft({
      provider_scope: 'anthropic',
      system_prompt_mode: 'zero_inject',
      thinking_signature_replace_mode: 'on',
    })
    expect(zeroDraft.thinking_signature_replace_mode).toBe('on')
    expect(
      buildPoolPayload({ ...zeroDraft, name: 'zero-on' })
        .thinking_signature_replace_mode
    ).toBe('on')

    const zeroOffDraft = createDefaultPoolDraft({
      provider_scope: 'anthropic',
      system_prompt_mode: 'zero_inject',
      thinking_signature_replace_mode: 'off',
    })
    expect(
      buildPoolPayload({ ...zeroOffDraft, name: 'zero-off' })
        .thinking_signature_replace_mode
    ).toBe('off')

    const officialDraft = createDefaultPoolDraft({
      provider_scope: 'anthropic',
      system_prompt_mode: 'official',
      thinking_signature_replace_mode: 'on',
    })
    expect(officialDraft.thinking_signature_replace_mode).toBe('inherit')
    expect(
      buildPoolPayload({
        ...zeroDraft,
        name: 'switched-official',
        system_prompt_mode: 'official',
      }).thinking_signature_replace_mode
    ).toBe('inherit')

    const openaiFromPool = poolToDraft(
      makePool({
        id: 'p-oa-sig',
        slug: 'p-oa-sig',
        name: 'OpenAI',
        provider_scope: 'openai',
        system_prompt_mode: 'passthrough',
        thinking_signature_replace_mode: 'on',
      })
    )
    expect(openaiFromPool.thinking_signature_replace_mode).toBe('inherit')
    expect(
      buildPoolPayload(openaiFromPool).thinking_signature_replace_mode
    ).toBe('inherit')
  })

  it('normalizes service_tier_policy, scopes it to openai pools, and renders force_fast quota warning', async () => {
    const {
      SERVICE_TIER_POLICY_LABELS,
      normalizeServiceTierPolicy,
      createDefaultPoolDraft,
      poolToDraft,
      buildPoolPayload,
    } = await import('./pool-rules')
    const { PoolPromptTab } = await import('./prompt-tab')
    const React = await import('react')
    const { renderToStaticMarkup } = await import('react-dom/server')
    const { QueryClient, QueryClientProvider } =
      await import('@tanstack/react-query')

    expect(Object.keys(SERVICE_TIER_POLICY_LABELS)).toEqual([
      'follow_client',
      'force_fast',
      'force_standard',
    ])
    expect(normalizeServiceTierPolicy('force_fast')).toBe('force_fast')
    expect(normalizeServiceTierPolicy('FORCE_STANDARD')).toBe('force_standard')
    expect(normalizeServiceTierPolicy('ultra_fast')).toBe('follow_client')

    const oaiFast = createDefaultPoolDraft({
      provider_scope: 'openai',
      service_tier_policy: 'force_fast',
    })
    expect(oaiFast.service_tier_policy).toBe('force_fast')
    expect(
      buildPoolPayload({ ...oaiFast, name: 'oai-fast' }).service_tier_policy
    ).toBe('force_fast')

    const anthDraft = createDefaultPoolDraft({
      provider_scope: 'anthropic',
      service_tier_policy: 'force_fast',
    })
    expect(anthDraft.service_tier_policy).toBe('follow_client')
    expect(
      buildPoolPayload({ ...anthDraft, name: 'anth-pool' }).service_tier_policy
    ).toBe('follow_client')

    const fromOai = poolToDraft(
      makePool({
        id: 'p-oai-std',
        slug: 'p-oai-std',
        name: 'OpenAI Std',
        provider_scope: 'openai',
        system_prompt_mode: 'passthrough',
        service_tier_policy: 'force_standard',
      })
    )
    expect(fromOai.service_tier_policy).toBe('force_standard')

    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const oaiHtml = renderToStaticMarkup(
      React.createElement(
        QueryClientProvider,
        { client: qc },
        React.createElement(PoolPromptTab, {
          pool: makePool({
            id: 'p-oai-fast-ui',
            slug: 'p-oai-fast-ui',
            name: 'OpenAI Fast',
            provider_scope: 'openai',
            system_prompt_mode: 'passthrough',
            service_tier_policy: 'force_fast',
          }),
        })
      )
    )
    expect(oaiHtml).toContain('推理速度（service_tier）')
    expect(oaiHtml).toContain('强制 Fast 会消耗更多账号额度与积分')

    const googleHtml = renderToStaticMarkup(
      React.createElement(
        QueryClientProvider,
        { client: qc },
        React.createElement(PoolPromptTab, {
          pool: makePool({
            id: 'p-google-ui',
            slug: 'p-google-ui',
            name: 'Google Pool',
            provider_scope: 'google',
            system_prompt_mode: 'passthrough',
          }),
        })
      )
    )
    expect(googleHtml).not.toContain('推理速度（service_tier）')
  })

  it('lists the affected key and its change before unbinding, and spells out an empty scope', async () => {
    const calls: string[] = []
    const apiSpy = vi
      .spyOn(apiModule, 'api')
      .mockImplementation(async (url, init) => {
        calls.push(`${init?.method} ${url}`)
        return { ok: true } as never
      })
    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const conversion = {
      access_mode: 'scoped' as const,
      platforms: [],
      allowed_pool_ids: ['pool_aaaaaaaa'],
      default_pool_id: null,
      requires_selection: false,
      equivalent: true,
      reason: null,
      accounts_added: 0,
      accounts_removed: 0,
      channels_added: 0,
      channels_removed: 0,
    }
    const key: ApiKeyItem = {
      id: 'key-1',
      name: 'Strict Client',
      status: 'active',
      allowed_pool_ids: ['pool_aaaaaaaa'],
      pool_binding_mode: 'strict_pool',
      scope_summary: {
        kind: 'legacy',
        access_mode: null,
        platforms: null,
        owner_id: null,
        pool_ids: ['pool_aaaaaaaa'],
        account_count: 2,
        channel_count: 1,
        conversion,
      },
    }
    const setKey = (next: ApiKeyItem) => {
      qc.setQueryData(['panel', 'api-keys'], { keys: [next] })
      poolsHarness.hooks = { values: [], cursor: 0 }
      render()
      poolsHarness.buttonClicks.find((b) => b.label === '解绑')?.onClick?.()
      return render()
    }
    const render = () => {
      poolsHarness.hooks!.cursor = 0
      poolsHarness.confirmDialogs.length = 0
      poolsHarness.buttonClicks.length = 0
      return renderToStaticMarkup(
        createElement(
          QueryClientProvider,
          { client: qc },
          createElement(PoolKeysTab, { pool: makePool({}) })
        )
      )
    }
    const dialog = () =>
      poolsHarness.confirmDialogs[poolsHarness.confirmDialogs.length - 1]
    const confirmButton = (html: string) =>
      (html.split('data-slot="alert-dialog-content"')[1] || '')
        .match(/<button\b[^>]*>[\s\S]*?<\/button>/g)
        ?.find((b) => b.includes('>解绑密钥<'))

    try {
      const waiting = setKey(key)
      expect(waiting).toContain('受影响的密钥：Strict Client')
      expect(confirmButton(waiting)).toContain('disabled=""')

      const preview = keyScopePreviewQueryOptions(
        {
          access_mode: 'scoped',
          platforms: [],
          allowed_pool_ids: [],
          default_pool_id: null,
          owner_id: null,
        },
        'key-1'
      )
      qc.setQueryData(preview.queryKey, {
        account_count: 0,
        channel_count: 0,
        platforms: {},
        pools: [],
        change: {
          accounts_added: 0,
          accounts_removed: 2,
          channels_added: 0,
          channels_removed: 1,
        },
      })
      const ready = render()
      expect(ready).toContain('比现在少 2 个账号、1 个 API 渠道')
      expect(ready).toContain('所有请求都会被拒绝')
      expect(confirmButton(ready)).not.toContain('disabled=""')

      dialog().handleConfirm?.()
      await vi.waitFor(() =>
        expect(calls).toEqual([
          'PATCH /api/panel/api-keys/key-1',
          'DELETE /api/panel/pools/pool_aaaaaaaa/keys/key-1',
        ])
      )

      const old = (pool_binding_mode: 'strict_pool' | 'legacy_scope') =>
        setKey({
          ...key,
          pool_binding_mode,
          scope_summary: {
            ...key.scope_summary!,
            conversion: {
              ...conversion,
              equivalent: false,
              reason: 'pool_with_platform',
            },
          },
        })
      expect(old('strict_pool')).toContain('所有请求都会被拒绝')
      expect(old('legacy_scope')).toContain('可能比现在更大')

      poolsHarness.pendingPredicate = (opts) =>
        String(opts.onSuccess).includes('已解绑密钥')
      calls.length = 0
      expect(confirmButton(render())).toContain('disabled=""')
      expect(dialog().isLoading).toBe(true)
      dialog().handleConfirm?.()
      expect(calls).toEqual([])
    } finally {
      poolsHarness.hooks = null
      poolsHarness.pendingPredicate = null
      apiSpy.mockRestore()
      qc.clear()
    }
  })

  it('requires ConfirmDialog before unbinding pool sticky records and disables confirm while isLoading', () => {
    const deleteStickySpy = vi
      .spyOn(poolsApiModule, 'deleteSchedulerSticky')
      .mockResolvedValue({ ok: true } as never)
    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const pool = makePool()
    qc.setQueryData(
      ['panel', 'scheduler-sticky', { pool_id: pool.id }],
      [
        {
          scope_kind: 'session',
          model_family: 'claude',
          identity_id: 'sess-xyz',
          node_type: 'vm',
          node_id: 'vm-01',
          node_key: 'vm:vm-01',
          hits: 3,
          expires_at_ms: Date.now() + 60_000,
        },
      ]
    )
    poolsHarness.hooks = { values: [], cursor: 0 }

    const renderStickyTab = () => {
      poolsHarness.hooks!.cursor = 0
      poolsHarness.confirmDialogs.length = 0
      poolsHarness.buttonClicks.length = 0
      return renderToStaticMarkup(
        createElement(
          QueryClientProvider,
          { client: qc },
          createElement(PoolStickyTab, { pool, allPools: [pool] })
        )
      )
    }

    try {
      renderStickyTab()
      const unbindTrigger = poolsHarness.buttonClicks.find(
        (b) => b.label === '解绑'
      )
      expect(unbindTrigger).toBeDefined()
      unbindTrigger?.onClick?.()
      expect(deleteStickySpy).not.toHaveBeenCalled()

      const openHtml = renderStickyTab()
      expect(openHtml).toContain('aria-label="解绑 会话粘性 sess-xyz"')
      expect(openHtml).toContain('border-destructive/45')
      const dialog = poolsHarness.confirmDialogs.find(
        (d) => d.title === '解绑会话粘性'
      )
      expect(dialog?.open).toBe(true)
      expect(String(dialog?.desc)).toContain('sess-xyz')
      expect(openHtml.split('data-slot="alert-dialog-content"')[1]).toContain(
        '>解绑粘性<'
      )

      dialog?.handleConfirm?.()
      expect(deleteStickySpy).toHaveBeenCalledWith({
        pool_id: pool.id,
        scope_kind: 'session',
        model_family: 'claude',
        identity_id: 'sess-xyz',
      })

      poolsHarness.pendingPredicate = (opts) =>
        String(opts.mutationFn).includes('deleteSchedulerSticky')
      deleteStickySpy.mockClear()
      const pendingHtml = renderStickyTab()
      const pendingDialog = poolsHarness.confirmDialogs.find(
        (d) => d.title === '解绑会话粘性'
      )
      expect(pendingDialog?.isLoading).toBe(true)
      const dialogBtns =
        (pendingHtml.split('data-slot="alert-dialog-content"')[1] || '').match(
          /<button\b[^>]*>[\s\S]*?<\/button>/g
        ) || []
      const confirmBtn = dialogBtns.find((b) => b.includes('>解绑粘性<'))
      expect(confirmBtn).toContain('disabled=""')
      pendingDialog?.handleConfirm?.()
      expect(deleteStickySpy).not.toHaveBeenCalled()
    } finally {
      poolsHarness.hooks = null
      poolsHarness.pendingPredicate = null
      deleteStickySpy.mockRestore()
      qc.clear()
    }
  })

  it('normalizes pool intra_tier_strategy inherit/explicit values, preserves existing stored strategies, and shows the idle window for all strategies', () => {
    expect(normalizeIntraTierStrategy(undefined)).toBe('inherit')
    expect(normalizeIntraTierStrategy(null)).toBe('inherit')
    expect(normalizeIntraTierStrategy('')).toBe('inherit')
    expect(normalizeIntraTierStrategy('inherit')).toBe('inherit')
    expect(normalizeIntraTierStrategy(' INHERIT ')).toBe('inherit')
    expect(normalizeIntraTierStrategy('balanced')).toBe('balanced')
    const quota = poolToDraft(
      makePool({ intra_tier_strategy: 'quota_balanced' })
    )
    expect(buildPoolPayload(quota).intra_tier_strategy).toBe('quota_balanced')
    expect(INTRA_TIER_STRATEGY_LABELS.quota_balanced).toContain('剩余额度')
    expect(normalizeIntraTierStrategy('round_robin')).toBe('balanced')
    expect(normalizeIntraTierStrategy('least_inflight_swrr')).toBe(
      'least_inflight_swrr'
    )
    expect(normalizeIntraTierStrategy('fill')).toBe('fill')
    expect(normalizeIntraTierStrategy('cache_first')).toBe('cache_first')
    expect(normalizeIntraTierStrategy('cache-first')).toBe('cache_first')
    expect(normalizeIntraTierStrategy('ordered')).toBe('ordered')

    expect(
      poolToDraft(makePool({ intra_tier_strategy: 'least_inflight_swrr' }))
        .intra_tier_strategy
    ).toBe('least_inflight_swrr')
    expect(
      poolToDraft(makePool({ intra_tier_strategy: 'fill' })).intra_tier_strategy
    ).toBe('fill')
    expect(
      poolToDraft(makePool({ intra_tier_strategy: 'inherit' }))
        .intra_tier_strategy
    ).toBe('inherit')

    expect(INTRA_TIER_STRATEGY_LABELS.inherit).toBe(
      '跟随全局（inherit · 沿用全局或对应平台默认策略）'
    )

    const qc = new QueryClient()
    const inheritHtml = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: qc },
        createElement(PoolStickyTab, {
          pool: makePool({ intra_tier_strategy: 'inherit' }),
          allPools: [],
        })
      )
    )
    expect(inheritHtml).toContain('id="pool-intra-strategy"')
    expect(inheritHtml).toContain('id="pool-idle-first-window"')
    expect(inheritHtml).toContain('空闲会话不占执行位')

    const cacheFirstHtml = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: qc },
        createElement(PoolStickyTab, {
          pool: makePool({ intra_tier_strategy: 'cache_first' }),
          allPools: [],
        })
      )
    )
    expect(cacheFirstHtml).toContain('id="pool-idle-first-window"')

    for (const nonCacheStrat of [
      'balanced',
      'quota_balanced',
      'fill',
      'ordered',
      'least_inflight_swrr',
    ] as const) {
      const nonCacheHtml = renderToStaticMarkup(
        createElement(
          QueryClientProvider,
          { client: qc },
          createElement(PoolStickyTab, {
            pool: makePool({ intra_tier_strategy: nonCacheStrat }),
            allPools: [],
          })
        )
      )
      expect(nonCacheHtml).toContain('id="pool-idle-first-window"')
    }
  })

  it('v2_p7_pool_defaults_and_normalize_match_backend_safe_defaults', async () => {
    expect(POOL_LOCKED_DEFAULTS.session_overflow_policy).toBe('wait_then_spill')
    expect(POOL_LOCKED_DEFAULTS.session_busy_wait_ms).toBe(5000)

    const draft = createDefaultPoolDraft({ name: 'Safe Pool' })
    const payload = buildPoolPayload(draft)
    expect(payload.session_overflow_policy).toBe('wait_then_spill')
    expect(payload.session_busy_wait_ms).toBe(5000)

    const spy = vi.spyOn(apiModule, 'api').mockResolvedValueOnce({
      pools: [{ id: 'p-safe', name: 'Safe Pool' }],
    } as never)
    try {
      const pools = await poolsApiModule.listSchedulerPools()
      expect(pools).toHaveLength(1)
      expect(pools[0].session_overflow_policy).toBe('wait_then_spill')
      expect(pools[0].session_busy_wait_ms).toBe(5000)
    } finally {
      spy.mockRestore()
    }
  })
})
