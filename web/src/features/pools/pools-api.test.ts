import { createElement, type ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { SchedulerPool } from '@/types/panel-pools'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError } from '@/lib/api'
import { listSchedulerPools, POOLS_BACKEND_NOT_READY } from './api'
import {
  PoolMembersTab,
  isPoolMemberUnavailable,
  shouldResetPoolMembersDraft,
  toPercentUsed,
} from './members-tab'
import {
  SCHEDULER_POOLS_KEY,
  SCHEDULER_STICKY_KEY,
  schedulerPoolDetailKey,
  schedulerPoolDetailQueryOptions,
  schedulerPoolsQueryOptions,
  schedulerStickyQueryOptions,
} from './queries'

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children, to }: { children?: ReactNode; to?: string }) =>
    createElement('a', { href: String(to || '#') }, children),
  useNavigate: () => vi.fn(),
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
  })
})
