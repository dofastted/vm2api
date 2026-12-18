import type {
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { SettingsPage } from './index'
import {
  PoolLivePanel,
  formatScheduleRankBadge,
  isNextScheduledSeat,
  liveSeatRows,
  resolvePoolLiveQueueDepth,
} from './pool-live-panel'

type ReactQuery = {
  useQueryClient: typeof useQueryClient
  useMutation: typeof useMutation
  useQuery: typeof useQuery
}

const queryMockState = {
  tab: 'logs',
  isLoading: false,
  data: { logging: { mode: 'normal', retain_days: 7 } } as unknown,
}

vi.mock('@tanstack/react-router', () => ({
  useParams: () => ({ tab: queryMockState.tab }),
  Link: ({ children }: { children?: React.ReactNode }) => <a>{children}</a>,
}))

vi.mock('@/features/vm/use-pool-seat-stream', () => ({
  usePoolSeatStream: () => {},
}))

vi.mock('@tanstack/react-query', async (importOriginal) => ({
  ...((await importOriginal()) as ReactQuery),
  useQueryClient: () => ({ invalidateQueries: vi.fn() }),
  useMutation: () => ({ isPending: false, mutate: vi.fn() }),
  useQuery: () => ({
    data: queryMockState.data,
    isLoading: queryMockState.isLoading,
    isError: false,
    error: null,
  }),
}))

vi.mock('@/features/settings/settings-nav', () => ({
  SettingsNav: () => <nav>设置导航</nav>,
}))

async function renderSettingsAfterLazy(node: React.ReactElement) {
  return vi.waitFor(
    () => {
      const html = renderToStaticMarkup(node)
      expect(html).not.toContain('data-slot="skeleton"')
      return html
    },
    { timeout: 5000 }
  )
}

describe('settings log boundary', () => {
  it('describes retention settings separately from the request log page', async () => {
    const html = await renderSettingsAfterLazy(<SettingsPage />)

    expect(html).toContain(
      '设置请求日志的记录模式、保留天数与 Debug 载荷上限。逐条记录在日志页查看。'
    )
    expect(html).toContain('日志保留')
  })

  it('does not block non-routing tabs like socks5 behind routing QueryGate', async () => {
    queryMockState.tab = 'socks5'
    queryMockState.isLoading = true
    queryMockState.data = undefined
    try {
      const html = await renderSettingsAfterLazy(<SettingsPage />)
      expect(html).toContain('bind_limit')
      expect(html).not.toContain('data-slot="skeleton"')
    } finally {
      queryMockState.tab = 'logs'
      queryMockState.isLoading = false
      queryMockState.data = { logging: { mode: 'normal', retain_days: 7 } }
    }
  })

  it('uses static skeleton wrapper without 2s pulse animation while routing is loading', () => {
    queryMockState.tab = 'sticky'
    queryMockState.isLoading = true
    queryMockState.data = undefined
    try {
      const html = renderToStaticMarkup(<SettingsPage />)
      expect(html).toContain('data-slot="skeleton"')
      expect(html).toContain(
        '[&amp;_[data-slot=&#x27;skeleton&#x27;]]:animate-none'
      )
    } finally {
      queryMockState.tab = 'logs'
      queryMockState.isLoading = false
      queryMockState.data = { logging: { mode: 'normal', retain_days: 7 } }
    }
  })
})

describe('PoolLivePanel queue depth deduplication and 0-based schedule_rank', () => {
  it('does not multiply pool queue depth across every VM row and splits default vs named pool queues', () => {
    const vms = [
      {
        id: 'vm-1',
        name: 'Claude 01',
        seats_used: 2,
        seats_max: 2,
        queue_depth: 3,
        schedule_rank: 0,
        availability_state: 'available' as const,
      },
      {
        id: 'vm-2',
        name: 'Claude 02',
        seats_used: 2,
        seats_max: 2,
        queue_depth: 3,
        schedule_rank: 1,
        availability_state: 'available' as const,
      },
      {
        id: 'vm-3',
        name: 'Claude VIP',
        seats_used: 2,
        seats_max: 2,
        queue_depth: 2,
        schedule_rank: 2,
        availability_state: 'available' as const,
      },
    ]
    queryMockState.data = {
      items: vms,
      pool_queue: {
        global_queue_depth: 3,
        claude_queue_depth: 5,
        queue_max: 50,
      },
      main_pools: {
        anthropic: {
          available_count: 3,
          restricted_count: 0,
          unavailable_count: 0,
          queue_depth: 3,
          queue_max: 50,
          strategy: 'balanced',
        },
      },
    }
    try {
      const html = renderToStaticMarkup(<PoolLivePanel queueMax={50} />)
      expect(html).toContain('排队 5/50')
      expect(html).not.toContain('排队 11/50')

      const rows = liveSeatRows(vms)
      expect(
        resolvePoolLiveQueueDepth({
          rows,
          mainPools: {
            anthropic: {
              available_count: 3,
              restricted_count: 0,
              unavailable_count: 0,
              queue_depth: 3,
              queue_max: 50,
            },
          },
          poolQueue: { global_queue_depth: 3, claude_queue_depth: 5 },
        })
      ).toEqual({
        defaultPoolDepth: 3,
        namedPoolDepth: 2,
        queuedAll: 5,
      })

      expect(formatScheduleRankBadge(rows[0].rank)).toBe('1')
      expect(isNextScheduledSeat(rows[0].rank)).toBe(true)
      expect(formatScheduleRankBadge(rows[1].rank)).toBe('2')
      expect(isNextScheduledSeat(rows[1].rank)).toBe(false)
      expect(formatScheduleRankBadge(null)).toBe('—')
    } finally {
      queryMockState.data = { logging: { mode: 'normal', retain_days: 7 } }
    }
  })
})
