import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { LS_TOKEN } from '@/lib/session'
import { StatisticsPage } from './index'
import {
  LEADERBOARD_DEFAULT_LIMIT,
  leaderboardQueryOptions,
  statisticsQueryOptions,
  usageOverviewQueryOptions,
} from './queries'
import { StatisticsChartCard } from './statistics-chart-card'

const statsTestState = vi.hoisted(() => ({
  meLoading: true,
  meRole: 'admin' as 'admin' | 'user',
  overviewLoading: true,
  chartLoading: true,
  capturedKeys: [] as Array<readonly unknown[]>,
}))

vi.mock('@tanstack/react-router', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-router')>()),
  createFileRoute: () => (options: unknown) => ({ options }),
}))

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: (opts: { queryKey: readonly unknown[] }) => {
      statsTestState.capturedKeys.push(opts.queryKey)
      const key = opts.queryKey
      if (key[0] === 'panel' && key[1] === 'me') {
        return statsTestState.meLoading
          ? { data: undefined, isLoading: true, error: null }
          : {
              data: { role: statsTestState.meRole },
              isLoading: false,
              error: null,
            }
      }
      if (
        key[0] === 'panel' &&
        key[1] === 'usage-logs' &&
        key[2] === 'overview'
      ) {
        return statsTestState.overviewLoading
          ? { data: undefined, isLoading: true, error: null }
          : {
              data: {
                activeSessions: 2,
                rpm: 10,
                todayRequests: 42,
                todayCost: 1.5,
                todayAvgDurationMs: 120,
              },
              isLoading: false,
              error: null,
            }
      }
      if (key[0] === 'panel' && key[1] === 'statistics' && key[2] === 'chart') {
        return statsTestState.chartLoading
          ? {
              data: undefined,
              isLoading: true,
              isPlaceholderData: false,
              error: null,
            }
          : {
              data: {
                range: 'today',
                resolution: 'hour',
                dimension: 'model',
                tz: 'UTC',
                since: '2026-12-19T00:00:00Z',
                until: '2026-12-20T00:00:00Z',
                series: [],
                seriesTotals: {},
                metrics: { cost: [], requests: [], tokens: [] },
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
              },
              isLoading: false,
              isPlaceholderData: false,
              error: null,
            }
      }
      return {
        data: {
          entries: [],
          sessions: [],
          total: 0,
          oneOffTotal: 0,
          minutes: 5,
        },
        isLoading: false,
        error: null,
      }
    },
  }
})

beforeEach(() => {
  statsTestState.meLoading = true
  statsTestState.meRole = 'admin'
  statsTestState.overviewLoading = true
  statsTestState.chartLoading = true
  statsTestState.capturedKeys = []
})

describe('statistics concurrent queries with me (§4.6 ④)', () => {
  it('starts overview and active-sessions queries concurrently while me is still loading', () => {
    const qc = new QueryClient()
    const html = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <StatisticsPage />
      </QueryClientProvider>
    )

    expect(
      statsTestState.capturedKeys.some((k) => k[0] === 'panel' && k[1] === 'me')
    ).toBe(true)
    expect(
      statsTestState.capturedKeys.some(
        (k) => k[0] === 'panel' && k[1] === 'usage-logs' && k[2] === 'overview'
      )
    ).toBe(true)
    expect(
      statsTestState.capturedKeys.some(
        (k) =>
          k[0] === 'panel' &&
          k[1] === 'usage-logs' &&
          k[2] === 'active-sessions'
      )
    ).toBe(true)

    // Shows structured chart + card skeletons instead of the old 2-bar QueryGate default
    expect(html).toContain('data-slot="chart-skeleton"')
    expect(html).toContain('data-slot="skeleton"')
  })
})

describe('statistics chart skeleton and lazy recharts (§4.2 ③, §4.6 ④)', () => {
  it('renders ChartSkeleton with horizontal gridlines while chart data is loading', () => {
    const html = renderToStaticMarkup(
      <StatisticsChartCard dimensions={['model']} tz='UTC' />
    )
    expect(html).toContain('data-slot="chart-skeleton"')
    expect(html.match(/data-chart-gridline/g)).toHaveLength(4)
    expect(html.match(/data-chart-xtick/g)).toHaveLength(5)
  })

  it('lazy-loads recharts instead of statically importing it in statistics-chart-card.tsx', () => {
    const cardPath = fileURLToPath(
      new URL('./statistics-chart-card.tsx', import.meta.url)
    )
    const loaderPath = fileURLToPath(
      new URL('./statistics-area-chart-loader.ts', import.meta.url)
    )
    const cardSource = readFileSync(cardPath, 'utf8')
    const loaderSource = readFileSync(loaderPath, 'utf8')
    expect(cardSource).not.toMatch(/from\s+['"]recharts['"]/)
    expect(loaderSource).not.toMatch(/from\s+['"]recharts['"]/)
    expect(loaderSource).toMatch(
      /import\s*\(\s*['"]\.\/statistics-area-chart['"]\s*\)/
    )
  })
})

describe('statistics route loader (§4.6 ④)', () => {
  it('prefetches overview, chart, and leaderboard queries for the cached role', async () => {
    const storage = new Map([[LS_TOKEN, 'panel-token']])
    vi.stubGlobal('localStorage', {
      getItem: (k: string) => storage.get(k) ?? null,
      setItem: (k: string, v: string) => storage.set(k, v),
      removeItem: (k: string) => storage.delete(k),
    })

    const { Route } = await import('@/routes/_authenticated/statistics')
    const opts = Route.options as {
      loader?: (ctx: { context: { queryClient: QueryClient } }) => unknown
    }
    expect(opts.loader).toBeTypeOf('function')

    const qc = new QueryClient()
    qc.setQueryData(['panel', 'me'], {
      role: 'admin',
      user: 'alice',
      views: ['statistics'],
    })
    const ensureSpy = vi
      .spyOn(qc, 'ensureQueryData')
      .mockResolvedValue({} as never)

    await opts.loader!({ context: { queryClient: qc } })
    const keys = ensureSpy.mock.calls.map((c) => c[0].queryKey)
    expect(
      keys.some(
        (k) =>
          k[0] === usageOverviewQueryOptions('UTC').queryKey[0] &&
          k[2] === 'overview'
      )
    ).toBe(true)
    expect(
      keys.some(
        (k) =>
          k[0] === statisticsQueryOptions('today', 'user', 'UTC').queryKey[0] &&
          k[2] === 'chart' &&
          k[4] === 'user'
      )
    ).toBe(true)
    expect(
      keys.some(
        (k) =>
          k[0] ===
            leaderboardQueryOptions(
              'today',
              'user',
              LEADERBOARD_DEFAULT_LIMIT,
              'UTC'
            ).queryKey[0] &&
          k[2] === 'leaderboard' &&
          k[4] === 'user'
      )
    ).toBe(true)

    vi.unstubAllGlobals()
  })
})

describe('statistics chunk loader failure recovery & fallback UI (P2⑤)', () => {
  it('clears cached promise on dynamic import failure so retry succeeds, and warm preload catches silently', async () => {
    const loader = await import('./statistics-area-chart-loader')
    let calls = 0
    const FakeChart = () => null
    loader.setStatisticsAreaChartImporterForTest(async () => {
      calls += 1
      if (calls === 1) throw new Error('chunk 404')
      return { default: FakeChart as never }
    })

    // Silent preload must not cause unhandled rejection
    await expect(loader.warmStatisticsAreaChart()).resolves.toBeUndefined()
    expect(calls).toBe(1)
    expect(loader.getResolvedStatisticsAreaChart()).toBeNull()

    // Second attempt retries instead of reusing rejected promise
    const mod = await loader.preloadStatisticsAreaChart()
    expect(calls).toBe(2)
    expect(mod.default).toBe(FakeChart)
    expect(loader.getResolvedStatisticsAreaChart()).toBe(FakeChart)

    loader.resetStatisticsAreaChartLoaderForTest()
  })

  it('renders error fallback UI with retry button when chart chunk fails to load', async () => {
    const { ChartChunkFallback } = await import('./statistics-chart-card')
    const html = renderToStaticMarkup(
      <ChartChunkFallback height={240} onRetry={() => {}} />
    )
    expect(html).toContain('图表组件加载失败')
    expect(html).toContain('重试')
  })
})

describe('statistics skeleton layout alignment and aria-busy forwarding (P2⑧)', () => {
  it('forwards aria-busy on BentoCard and aligns overview skeleton grid columns with BentoGrid (lg:grid-cols-4)', async () => {
    const { BentoCard, BentoGrid } = await import('./bento')
    const cardHtml = renderToStaticMarkup(
      <BentoCard aria-busy='true'>
        <span>loading</span>
      </BentoCard>
    )
    expect(cardHtml).toContain('aria-busy="true"')

    const gridHtml = renderToStaticMarkup(
      <BentoGrid aria-busy='true'>
        <div>cell</div>
      </BentoGrid>
    )
    expect(gridHtml).toContain('aria-busy="true"')
    expect(gridHtml).toContain('lg:grid-cols-4')

    const qc = new QueryClient()
    statsTestState.meLoading = true
    statsTestState.overviewLoading = true
    const pageHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <StatisticsPage />
      </QueryClientProvider>
    )
    // Overview card skeleton must match BentoGrid lg:grid-cols-4 and expose aria-busy="true"
    expect(pageHtml).toContain('lg:grid-cols-4')
    expect(
      pageHtml.match(/aria-busy="true"/g)?.length ?? 0
    ).toBeGreaterThanOrEqual(5)
  })
})
