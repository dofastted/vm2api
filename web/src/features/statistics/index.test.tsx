import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import {
  activeSessionsQueryOptions as logsActiveSessionsQueryOptions,
  usageLogsOverviewQueryOptions,
} from '@/features/logs/queries'
import { StatisticsPage } from './index'
import {
  activeSessionsQueryOptions,
  statisticsQueryOptions,
  usageOverviewQueryOptions,
} from './queries'

const overviewState = vi.hoisted(() => ({
  todayAvgDurationMs: null as number | null,
  yesterdayAvgDurationMs: null as number | null,
}))

const EMPTY_STATISTICS = {
  range: 'today',
  dimension: 'user',
  tz: 'UTC',
  buckets: [],
  series: [],
  totals: { cost: [], requests: [], tokens: [] },
  metrics: { cost: [], requests: [], tokens: [] },
}

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual =
    (await importOriginal()) as typeof import('@tanstack/react-query')
  return {
    ...actual,
    useQuery: ({ queryKey }: { queryKey: readonly unknown[] }) => {
      if (queryKey[0] === 'panel' && queryKey[1] === 'me') {
        return { data: { role: 'admin' }, isLoading: false, error: null }
      }
      if (queryKey[0] === 'panel' && queryKey[1] === 'statistics') {
        return { data: EMPTY_STATISTICS, isLoading: false, error: null }
      }
      if (
        queryKey[0] === 'panel' &&
        queryKey[1] === 'usage-logs' &&
        queryKey[2] === 'overview'
      ) {
        return {
          data: {
            todayAvgDurationMs: overviewState.todayAvgDurationMs,
            yesterdayAvgDurationMs: overviewState.yesterdayAvgDurationMs,
          },
          isLoading: false,
          error: null,
        }
      }
      return {
        data: { entries: [], active: [] },
        isLoading: false,
        error: null,
      }
    },
  }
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
    expect(card).toContain('>—</h3>')
    expect(card).not.toContain('0ms')
  })

  it('shows a measured zero duration', () => {
    overviewState.todayAvgDurationMs = 0
    overviewState.yesterdayAvgDurationMs = null
    const card = responseCard(renderToStaticMarkup(<StatisticsPage />))
    expect(card).toContain('>0ms<')
    expect(card).not.toContain('>—</h3>')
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

  it('shares overview and active-sessions queryKeys with logs/queries and slices active sessions to limit', () => {
    const statsOverview = usageOverviewQueryOptions('Asia/Shanghai')
    const logsOverview = usageLogsOverviewQueryOptions('Asia/Shanghai', 15_000)
    expect(statsOverview.queryKey).toEqual(logsOverview.queryKey)
    expect(statsOverview.refetchIntervalInBackground).toBe(false)

    const statsSessions = activeSessionsQueryOptions(5, 12)
    const logsSessions = logsActiveSessionsQueryOptions(true, 5000)
    expect(statsSessions.queryKey).toEqual(logsSessions.queryKey)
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
})
