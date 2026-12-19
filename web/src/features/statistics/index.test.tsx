import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import {
  activeSessionsQueryOptions as logsActiveSessionsQueryOptions,
  usageLogsOverviewQueryOptions,
} from '@/features/logs/queries'
import { StatisticsPage } from './index'
import {
  LEADERBOARD_DEFAULT_LIMIT,
  activeSessionsQueryOptions,
  statisticsQueryOptions,
  usageOverviewQueryOptions,
} from './queries'

type CapturedQuery = {
  queryKey: readonly unknown[]
  select?: (data: unknown) => unknown
}

const overviewState = vi.hoisted(() => ({
  role: 'admin' as 'admin' | 'user',
  todayAvgDurationMs: null as number | null,
  yesterdayAvgDurationMs: null as number | null,
  queries: [] as CapturedQuery[],
}))

const EMPTY_STATISTICS = {
  range: 'today',
  resolution: 'hour',
  dimension: 'user',
  tz: 'UTC',
  since: '2026-01-01T00:00:00.000Z',
  until: '2026-01-02T00:00:00.000Z',
  buckets: [],
  series: [],
  seriesTotals: {},
  totals: {
    requests: 0,
    errors: 0,
    cost: 0,
    actualCost: 0,
    tokens: 0,
    inputTokens: 0,
    outputTokens: 0,
    cacheReadTokens: 0,
    cacheCreationTokens: 0,
    cacheCreation5mTokens: 0,
    cacheCreation1hTokens: 0,
    cacheHitRate: 0,
    avgDurationMs: null,
    avgTtftMs: null,
  },
  deltas: { requests: null, cost: null, tokens: null },
  metrics: { cost: [], requests: [], tokens: [] },
}

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual =
    (await importOriginal()) as typeof import('@tanstack/react-query')
  return {
    ...actual,
    useQuery: (opts: CapturedQuery) => {
      overviewState.queries.push(opts)
      const { queryKey } = opts
      if (queryKey[0] === 'panel' && queryKey[1] === 'me') {
        return {
          data: { role: overviewState.role },
          isLoading: false,
          error: null,
        }
      }
      if (
        queryKey[0] === 'panel' &&
        queryKey[1] === 'statistics' &&
        queryKey[2] === 'overview'
      ) {
        return {
          data: {
            todayRequests: 0,
            todayErrors: 0,
            todayCost: 0,
            todayTokens: 0,
            todayInputTokens: 0,
            todayOutputTokens: 0,
            todayCacheCreationTokens: 0,
            todayCacheCreation5mTokens: 0,
            todayCacheCreation1hTokens: 0,
            todayCacheReadTokens: 0,
            todayCacheHitRate: 0,
            todayAvgTtftMs: null,
            todayAvgDurationMs: overviewState.todayAvgDurationMs,
            yesterdayAvgDurationMs: overviewState.yesterdayAvgDurationMs,
          },
          isLoading: false,
          error: null,
        }
      }
      if (queryKey[0] === 'panel' && queryKey[1] === 'statistics') {
        return { data: EMPTY_STATISTICS, isLoading: false, error: null }
      }
      return {
        data: { entries: [], active: [] },
        isLoading: false,
        error: null,
      }
    },
  }
})

beforeEach(() => {
  overviewState.role = 'admin'
  overviewState.queries = []
})

describe('statistics VM labels', () => {
  it('names the VM leaderboard as virtual machines', () => {
    const html = renderToStaticMarkup(<StatisticsPage />)

    expect(html).toContain('虚拟机排行')
    expect(html).toContain('>虚拟机<')
    expect(html).not.toContain('供应商排行')
    expect(html).not.toContain('>供应商<')
  })
})

function responseCard(html: string) {
  const start = html.indexOf('平均响应时间')
  expect(start).toBeGreaterThanOrEqual(0)
  return html.slice(start, start + 500)
}

describe('statistics duration card', () => {
  it('shows a dash when today has no duration sample', () => {
    overviewState.todayAvgDurationMs = null
    overviewState.yesterdayAvgDurationMs = null
    const card = responseCard(renderToStaticMarkup(<StatisticsPage />))
    expect(card).toContain('>—</p>')
    expect(card).not.toContain('0ms')
  })

  it('shows a measured zero duration', () => {
    overviewState.todayAvgDurationMs = 0
    overviewState.yesterdayAvgDurationMs = null
    const card = responseCard(renderToStaticMarkup(<StatisticsPage />))
    expect(card).toContain('>0ms<')
    expect(card).not.toContain('>—</p>')
  })

  it('keeps a real decrease pointed down', () => {
    overviewState.todayAvgDurationMs = 80
    overviewState.yesterdayAvgDurationMs = 100
    const html = renderToStaticMarkup(<StatisticsPage />)
    const start = html.indexOf('平均响应时间')
    const card = html.slice(start, start + 1200)
    expect(card).toContain('>−20%<')
    expect(card).toContain('较昨日同期')
    expect(card).toContain('lucide-arrow-down')
    expect(card).toContain('text-emerald-500')
    expect(card).not.toContain('>+20%<')
    expect(card).not.toContain('lucide-arrow-up')
  })
})

describe('statistics query polling and cache unification', () => {
  it('polls statistics only for today at 15s and pauses in background for all ranges', () => {
    const today = statisticsQueryOptions('today', 'user', 'UTC')
    expect(today.refetchInterval).toBe(15_000)
    expect(today.refetchIntervalInBackground).toBe(false)

    for (const range of ['7days', '30days', 'thisMonth'] as const) {
      const opts = statisticsQueryOptions(range, 'user', 'UTC')
      expect(opts.refetchInterval).toBe(false)
      expect(opts.refetchIntervalInBackground).toBe(false)
    }
  })

  it('uses independent overview and active-sessions queryKeys from logs/queries and slices active sessions to limit', () => {
    const statsOverview = usageOverviewQueryOptions('Asia/Shanghai')
    const logsOverview = usageLogsOverviewQueryOptions('Asia/Shanghai', 15_000)
    expect(statsOverview.queryKey).not.toEqual(logsOverview.queryKey)
    expect(statsOverview.refetchIntervalInBackground).toBe(false)

    const statsSessions = activeSessionsQueryOptions(5, 12)
    const logsSessions = logsActiveSessionsQueryOptions(true, 5000)
    expect(statsSessions.queryKey).not.toEqual(logsSessions.queryKey)
    expect(statsSessions.refetchIntervalInBackground).toBe(false)

    const select = statsSessions.select as
      | ((data: {
          minutes: number
          total: number
          oneOffTotal: number
          sessions: Array<{ sessionId: string }>
        }) => { total: number; sessions: Array<{ sessionId: string }> })
      | undefined
    expect(select).toBeTypeOf('function')
    const sliced = select!({
      minutes: 5,
      total: 20,
      oneOffTotal: 0,
      sessions: Array.from({ length: 20 }, (_, i) => ({
        sessionId: `s-${i}`,
      })),
    })
    expect(sliced.total).toBe(20)
    expect(sliced.sessions).toHaveLength(12)
  })

  it('reuses the LeaderboardSection query for the first LeaderboardCard (admin limit=50, user limit=100) and slices top 3', () => {
    const qc = new QueryClient()
    renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <StatisticsPage />
      </QueryClientProvider>
    )
    const adminBoards = overviewState.queries.filter(
      (q) =>
        q.queryKey[0] === 'panel' &&
        q.queryKey[1] === 'statistics' &&
        q.queryKey[2] === 'leaderboard'
    )
    expect(adminBoards).toHaveLength(4)
    expect(adminBoards.map((q) => [q.queryKey[4], q.queryKey[5]])).toEqual([
      ['user', LEADERBOARD_DEFAULT_LIMIT],
      ['vm', 3],
      ['model', 3],
      ['user', LEADERBOARD_DEFAULT_LIMIT],
    ])
    expect(
      new Set(adminBoards.map((q) => JSON.stringify(q.queryKey))).size
    ).toBe(3)
    const cardSelect = adminBoards[0]?.select
    expect(cardSelect).toBeTypeOf('function')
    const sliced = cardSelect!({
      entries: Array.from({ length: 5 }, (_, i) => ({ id: `u-${i}` })),
    }) as { entries: Array<{ id: string }> }
    expect(sliced.entries.map((e) => e.id)).toEqual(['u-0', 'u-1', 'u-2'])

    overviewState.queries = []
    overviewState.role = 'user'
    renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <StatisticsPage />
      </QueryClientProvider>
    )
    const userBoards = overviewState.queries.filter(
      (q) =>
        q.queryKey[0] === 'panel' &&
        q.queryKey[1] === 'statistics' &&
        q.queryKey[2] === 'leaderboard'
    )
    expect(userBoards.map((q) => [q.queryKey[4], q.queryKey[5]])).toEqual([
      ['vm', 100],
      ['key', 3],
      ['model', 3],
      ['vm', 100],
    ])
    expect(
      new Set(userBoards.map((q) => JSON.stringify(q.queryKey))).size
    ).toBe(3)
  })
})
