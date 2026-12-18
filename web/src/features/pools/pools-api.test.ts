import { createElement, type ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { SchedulerPool } from '@/types/panel-pools'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError } from '@/lib/api'
import { listSchedulerPools, POOLS_BACKEND_NOT_READY } from './api'
import { PoolDetailPage } from './detail-page'
import {
  PoolMembersTab,
  isPoolMemberUnavailable,
  shouldResetPoolMembersDraft,
  toPercentUsed,
} from './members-tab'
import { shouldResetPoolDraft } from './pool-rules'
import {
  SCHEDULER_POOLS_KEY,
  SCHEDULER_STICKY_KEY,
  schedulerPoolDetailKey,
  schedulerPoolDetailQueryOptions,
  schedulerPoolsQueryOptions,
  schedulerStickyQueryOptions,
} from './queries'

const detailMock = vi.hoisted(() => ({
  enabled: false,
  values: [] as unknown[],
  cursor: 0,
  effects: [] as Array<() => void | (() => void)>,
  blocker: undefined as
    { enableBeforeUnload?: boolean; shouldBlockFn?: () => boolean } | undefined,
  dirtyCallbacks: [] as Array<(dirty: boolean) => void>,
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!detailMock.enabled) return actual.useState(initial)
      const index = detailMock.cursor++
      if (index >= detailMock.values.length) {
        detailMock.values[index] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        detailMock.values[index],
        (next: unknown) => {
          detailMock.values[index] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(detailMock.values[index])
              : next
        },
      ]
    },
    useEffect: (effect: () => void | (() => void)) => {
      if (!detailMock.enabled) return actual.useEffect(effect)
      detailMock.effects.push(effect)
    },
  }
})

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children, to }: { children?: ReactNode; to?: string }) =>
    createElement('a', { href: String(to || '#') }, children),
  useNavigate: () => vi.fn(),
  useParams: () => ({ poolId: 'pool-draft-1' }),
  useBlocker: (opts: {
    enableBeforeUnload?: boolean
    shouldBlockFn?: () => boolean
  }) => {
    detailMock.blocker = opts
  },
  useRouter: () => ({ history: { go: vi.fn() } }),
}))
const calls: string[] = []
let next: () => unknown = () => ({ pools: [] })

vi.mock('@/lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/lib/api')>()
  return {
    ...actual,
    api: vi.fn(async (path: string) => {
      calls.push(path)
      return next()
    }),
  }
})

describe('listSchedulerPools', () => {
  beforeEach(() => {
    calls.length = 0
  })

  it('reads only /api/panel/pools (single source of truth) and normalizes provider-aware prompt defaults', async () => {
    next = () => ({
      pools: [
        { id: 'p1', provider_scope: 'anthropic' },
        { id: 'p2', provider_scope: 'openai' },
        { id: 'p3', provider_scope: 'gemini' },
      ],
    })
    const pools = await listSchedulerPools()
    expect(pools.map((p) => p.provider_scope)).toEqual([
      'anthropic',
      'openai',
      'google',
    ])
    expect(pools.map((p) => p.system_prompt_mode)).toEqual([
      'inherit_global',
      'passthrough',
      'passthrough',
    ])
    expect(calls).toEqual(['/api/panel/pools'])
  })

  it('surfaces 404 as backend-not-ready instead of falling back to /vm-pools', async () => {
    next = () => {
      throw new ApiError('not found', 404)
    }
    await expect(listSchedulerPools()).rejects.toThrow(POOLS_BACKEND_NOT_READY)
    expect(calls).toEqual(['/api/panel/pools'])
  })

  it('disables background polling when interval is enabled and keeps query key helpers consistent', () => {
    const listPoll = schedulerPoolsQueryOptions(10_000)
    expect(listPoll.queryKey).toEqual(SCHEDULER_POOLS_KEY)
    expect(listPoll.refetchInterval).toBe(10_000)
    expect(listPoll.refetchIntervalInBackground).toBe(false)
    expect(listPoll.refetchOnWindowFocus).toBe(false)

    const detailPoll = schedulerPoolDetailQueryOptions('pool-1', 8_000)
    expect(detailPoll.queryKey).toEqual(schedulerPoolDetailKey('pool-1'))
    expect(detailPoll.refetchInterval).toBe(8_000)
    expect(detailPoll.refetchIntervalInBackground).toBe(false)
    expect(detailPoll.refetchOnWindowFocus).toBe(false)

    const sticky = schedulerStickyQueryOptions({ pool_id: 'pool-1' })
    expect(sticky.queryKey.slice(0, 2)).toEqual(SCHEDULER_STICKY_KEY)
  })
})

describe('PoolMembersTab member quota ratios, restricted state, and draft preservation', () => {
  it('converts 0..1 quota_util ratios to integer percents and keeps restricted slots out of unavailable', () => {
    expect(toPercentUsed(0.42)).toBe(42)
    expect(toPercentUsed(0.07)).toBe(7)
    expect(toPercentUsed(85)).toBe(85)
    expect(toPercentUsed(null)).toBeNull()

    expect(
      isPoolMemberUnavailable(
        { enabled: true, availability_state: 'available' },
        false
      )
    ).toBe(false)
    expect(
      isPoolMemberUnavailable(
        { enabled: true, availability_state: 'unavailable' },
        false
      )
    ).toBe(true)

    const qc = new QueryClient({
      defaultOptions: {
        queries: { retry: false, staleTime: Number.POSITIVE_INFINITY },
      },
    })
    const pool = {
      id: 'pool-claude',
      slug: 'claude-main',
      name: 'Claude Main',
      main_pool: 'anthropic',
      enabled: true,
      members: [
        {
          node_type: 'claude_vm',
          node_id: 'vm-rest-1',
          node_key: 'claude_vm:vm-rest-1',
          member_role: 'active',
          member_order: 0,
          weight_tier_override: null,
          sub_weight_override: null,
          enabled: true,
          healthy: false,
          availability_state: 'available',
          restricted: true,
          restrict_reasons: ['rate_limit'],
          quota_util_5h_pct: 0.42,
          quota_util_7d_pct: 0.07,
          inflight: 1,
          max_concurrency: 5,
          effective_weight_tier: 5,
          effective_sub_weight: 10,
        },
      ],
    } as unknown as SchedulerPool

    const html = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: qc },
        createElement(PoolMembersTab, { pool, allPools: [pool] })
      )
    )

    expect(html).toContain('5H 42%')
    expect(html).toContain('7D 7%')
    expect(html).not.toContain('5H 0.42%')
    expect(html).not.toContain('不可用（已隔离，不接流量）')
  })

  it('preserves unsaved member edits across same-pool live refetches while resetting on pool switch', () => {
    expect(
      shouldResetPoolMembersDraft({
        dirty: true,
        syncedPoolId: 'pool-a',
        nextPoolId: 'pool-a',
      })
    ).toBe(false)
    expect(
      shouldResetPoolMembersDraft({
        dirty: true,
        syncedPoolId: 'pool-a',
        nextPoolId: 'pool-b',
      })
    ).toBe(true)
    expect(
      shouldResetPoolMembersDraft({
        dirty: false,
        syncedPoolId: 'pool-a',
        nextPoolId: 'pool-a',
      })
    ).toBe(true)
    expect(
      shouldResetPoolDraft({
        dirty: true,
        syncedPoolId: 'pool-a',
        nextPoolId: 'pool-a',
      })
    ).toBe(false)
  })

  it('keeps draft tabs force-mounted with hidden state, shows unsaved dot, and blocks leaving when dirty', () => {
    const pool = {
      id: 'pool-draft-1',
      slug: 'pool-draft-1',
      name: 'Draft Pool',
      description: '',
      enabled: true,
      exclusive_members: false,
      provider_scope: 'anthropic',
      plan_tags: [],
      pool_role: 'standard',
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
      system_prompt_mode: 'inherit_global',
      system_prompt_preset: 'official_full',
      system_prompt_text: '',
      client_system_policy: 'prepend_pool',
      jev_profile: 'inherit_global',
      prompt_mask_mode: 'inherit',
      allowed_models: [],
      members: [],
    } as unknown as SchedulerPool

    const qc = new QueryClient()
    qc.setQueryData(SCHEDULER_POOLS_KEY, [pool])
    qc.setQueryData(schedulerPoolDetailKey('pool-draft-1'), pool)

    const initialHtml = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: qc },
        createElement(PoolDetailPage)
      )
    )
    // 三个有草稿的页签全部保持挂载，未激活项带 hidden 与 data-[state=inactive]:hidden
    expect(initialHtml).toContain('成员与权重等级编排')
    expect(initialHtml).toContain('L2 设备粘性')
    expect(initialHtml).toContain('选择 Anthropic 池级 System Prompt 策略')
    expect(initialHtml).toMatch(
      /data-state="inactive"[^>]*hidden=""[^>]*data-slot="tabs-content"[^>]*data-\[state=inactive\]:hidden/
    )
    expect(initialHtml).not.toContain('（有未保存修改）')
    expect(detailMock.blocker?.enableBeforeUnload).toBe(false)

    // 模拟任一页签存在未保存修改：页签标题旁显示语义色圆点且离开页面会被拦截
    detailMock.enabled = true
    detailMock.values = [
      'members',
      false,
      false,
      { members: false, sticky: true, prompt: false },
    ]
    const confirmMock = vi.fn(() => false)
    vi.stubGlobal('window', { confirm: confirmMock })
    try {
      detailMock.cursor = 0
      detailMock.effects = []
      const dirtyHtml = renderToStaticMarkup(
        createElement(
          QueryClientProvider,
          { client: qc },
          createElement(PoolDetailPage)
        )
      )
      expect(dirtyHtml).toContain('bg-warn-4')
      expect(dirtyHtml).toContain('（有未保存修改）')
      expect(detailMock.blocker?.enableBeforeUnload).toBe(true)
      expect(detailMock.blocker?.shouldBlockFn?.()).toBe(true)
      expect(confirmMock).toHaveBeenCalledOnce()
    } finally {
      vi.unstubAllGlobals()
      detailMock.enabled = false
      detailMock.values = []
    }
  })
})
