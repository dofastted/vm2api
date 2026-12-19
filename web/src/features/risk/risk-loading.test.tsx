import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { LS_TOKEN } from '@/lib/session'
import { RiskFeed } from './feed'
import { RiskLogsView } from './logs-view'
import { gateStatsQueryOptions, refusalGuardsQueryOptions } from './queries'

type MockQueryResult = {
  data?: unknown
  error?: unknown
  isLoading?: boolean
  isFetching?: boolean
  isPlaceholderData?: boolean
  refetch?: () => Promise<unknown>
}

const riskState = vi.hoisted(() => ({
  stats: {
    data: {
      since: '2026-12-19T00:00:00Z',
      total: 100,
      blocked: 5,
      passed: 95,
      upstreamRefusals: 1,
    },
    error: null,
    isLoading: false,
    isFetching: false,
  } as MockQueryResult,
  guards: {
    data: {
      enabled: true,
      devices: [],
      sessions: [],
      dynamic_rules: [],
    },
    error: null,
    isLoading: false,
    isFetching: false,
  } as MockQueryResult,
  aggregated: {
    data: undefined,
    error: null,
    isLoading: true,
    isFetching: true,
    isPlaceholderData: false,
    refetch: vi.fn(),
  } as MockQueryResult,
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
      const key = opts.queryKey
      if (key[0] === 'panel' && key[1] === 'protocol-entry') {
        return riskState.stats
      }
      if (key[0] === 'panel' && key[1] === 'refusal-guards') {
        return riskState.guards
      }
      if (key[0] === 'panel' && key[1] === 'risk-aggregated-logs') {
        return riskState.aggregated
      }
      return {
        data: undefined,
        error: null,
        isLoading: false,
        isFetching: false,
      }
    },
  }
})

beforeEach(() => {
  riskState.stats = {
    data: {
      since: '2026-12-19T00:00:00Z',
      total: 100,
      blocked: 5,
      passed: 95,
      upstreamRefusals: 1,
    },
    error: null,
    isLoading: false,
    isFetching: false,
  }
  riskState.guards = {
    data: {
      enabled: true,
      devices: [],
      sessions: [],
      dynamic_rules: [],
    },
    error: null,
    isLoading: false,
    isFetching: false,
  }
  riskState.aggregated = {
    data: undefined,
    error: null,
    isLoading: true,
    isFetching: true,
    isPlaceholderData: false,
    refetch: vi.fn(),
  }
})

describe('risk lazy LogDetailDialog (§4.6 ③)', () => {
  it('loads LogDetailDialog lazily instead of statically importing it into the /risk chunk', () => {
    const srcPath = fileURLToPath(new URL('./index.tsx', import.meta.url))
    const source = readFileSync(srcPath, 'utf8')
    expect(source).not.toMatch(
      /import\s*\{[^}]*\bLogDetailDialog\b[^}]*\}\s*from\s*['"]@\/features\/logs\/log-detail\/log-detail-dialog['"]/
    )
    expect(source).toMatch(/lazy\s*\(/)
    expect(source).toMatch(
      /import\s*\(\s*['"]@\/features\/logs\/log-detail\/log-detail-dialog['"]\s*\)/
    )
  })
})

describe('risk table skeletons and placeholder data (§4.6 ③)', () => {
  it('renders TableSkeleton while aggregated logs are loading and replaces it with rows once loaded', () => {
    const qc = new QueryClient()
    const loadingHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <RiskLogsView onOpen={() => {}} onNavigateBans={() => {}} />
      </QueryClientProvider>
    )
    expect(loadingHtml).toContain('data-slot="skeleton"')
    expect(loadingHtml).not.toContain('cluster-1')

    riskState.aggregated = {
      data: {
        since: '2026-12-19T00:00:00Z',
        total_events: 3,
        truncated: false,
        clusters: [
          {
            cluster_id: 'cluster-1',
            stage: 'tier2',
            category: 'hard_regex',
            category_label: '硬正则拦截',
            hit_count: 3,
            last_seen_at: '2026-12-19T08:00:00Z',
            first_seen_at: '2026-12-19T07:50:00Z',
            sample_request_id: 'req-1',
            content_preview: 'matched-pattern-preview',
          },
        ],
      },
      error: null,
      isLoading: false,
      isFetching: false,
      isPlaceholderData: false,
      refetch: vi.fn(),
    }
    const loadedHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <RiskLogsView onOpen={() => {}} onNavigateBans={() => {}} />
      </QueryClientProvider>
    )
    expect(loadedHtml).toContain('硬正则拦截')
    expect(loadedHtml).toContain('matched-pattern-preview')
    expect(loadedHtml).not.toContain('data-slot="skeleton"')

    riskState.aggregated = {
      ...riskState.aggregated,
      isPlaceholderData: true,
      isFetching: true,
    }
    const placeholderHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <RiskLogsView onOpen={() => {}} onNavigateBans={() => {}} />
      </QueryClientProvider>
    )
    expect(placeholderHtml).toContain('硬正则拦截')
    expect(placeholderHtml).toContain('opacity-60')
    expect(placeholderHtml).not.toContain('data-slot="skeleton"')
  })

  it('marks old aggregated data as stale and disables disposal write actions during filter switch (P2③)', () => {
    const qc = new QueryClient()
    riskState.aggregated = {
      data: {
        since: '2026-12-19T00:00:00Z',
        total_events: 99,
        truncated: false,
        clusters: [
          {
            cluster_id: 'cluster-stale-1',
            stage: 'tier2_auto',
            category: 'auto_rule',
            category_label: '自动规则拦截',
            hit_count: 5,
            last_seen_at: '2026-12-19T08:00:00Z',
            first_seen_at: '2026-12-19T07:50:00Z',
            sample_request_id: 'req-stale-1',
            device_id: 'dev-stale-1',
            session_id: 'sess-stale-1',
            auto_rule_id: 'rule-stale-1',
            auto_rule_status: 'active',
            content_preview: 'stale-preview',
          },
        ],
      },
      error: null,
      isLoading: false,
      isFetching: true,
      isPlaceholderData: true,
      refetch: vi.fn(),
    }

    const html = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <RiskLogsView onOpen={() => {}} onNavigateBans={() => {}} />
      </QueryClientProvider>
    )

    // Must not pair stale total_events ("共 99 条原始事件") with an in-flight filter change
    expect(html).not.toContain('共 99 条原始事件')
    expect(html).toContain('data-stale="true"')
    // All write / disposal action buttons inside the stale cluster row must be disabled
    expect(html).toMatch(
      /<button[^>]*disabled=""[^>]*><span class="contents">停用自动规则<\/span><\/button>/
    )
    expect(html).toMatch(/<button[^>]*disabled=""[^>]*>永久<\/button>/)
    expect(html).toMatch(/<button[^>]*disabled=""[^>]*>10分钟<\/button>/)
  })

  it('silences background polling and prefetch errors while allowing foreground user-facing errors (P2⑦)', async () => {
    const {
      aggregatedRiskLogsQueryOptions,
      gateStatsQueryOptions,
      riskFeedQueryOptions,
      upstream400QueryOptions,
    } = await import('./queries')
    expect(aggregatedRiskLogsQueryOptions({}).meta).toMatchObject({
      silent: true,
    })
    expect(gateStatsQueryOptions().meta).toMatchObject({ silent: true })
    expect(riskFeedQueryOptions('2026-12-19T00:00:00Z').meta).toMatchObject({
      silent: true,
    })
    expect(upstream400QueryOptions('2026-12-19T00:00:00Z').meta).toMatchObject({
      silent: true,
    })

    const { shouldNotifyQueryError } = await import('@/lib/query-error-policy')
    const err = new Error('network hiccup')

    // Prefetch (no active observers) -> silent
    expect(
      shouldNotifyQueryError(err, {
        meta: undefined,
        state: { data: undefined },
        getObserversCount: () => 0,
      })
    ).toBe(false)

    // Background refresh / polling with existing cached data -> silent
    expect(
      shouldNotifyQueryError(err, {
        meta: undefined,
        state: { data: { ok: true } },
        getObserversCount: () => 1,
      })
    ).toBe(false)

    // Explicit meta.silent -> silent
    expect(
      shouldNotifyQueryError(err, {
        meta: { silent: true },
        state: { data: undefined },
        getObserversCount: () => 1,
      })
    ).toBe(false)

    // Active foreground query without cached data and without silent -> notify
    expect(
      shouldNotifyQueryError(err, {
        meta: undefined,
        state: { data: undefined },
        getObserversCount: () => 1,
      })
    ).toBe(true)
  })

  it('uses TableSkeleton in RiskFeed while loading', () => {
    const html = renderToStaticMarkup(
      <RiskFeed
        rows={[]}
        loading={true}
        error={null}
        empty='空'
        onOpen={() => {}}
      />
    )
    expect(html).toContain('data-slot="skeleton"')
  })
})

describe('risk route loader (§4.4, §4.6 ③)', () => {
  it('prefetches gateStatsQueryOptions and refusalGuardsQueryOptions', async () => {
    const storage = new Map([[LS_TOKEN, 'panel-token']])
    vi.stubGlobal('localStorage', {
      getItem: (k: string) => storage.get(k) ?? null,
      setItem: (k: string, v: string) => storage.set(k, v),
      removeItem: (k: string) => storage.delete(k),
    })

    const { Route } = await import('@/routes/_authenticated/risk')
    const opts = Route.options as {
      loader?: (ctx: { context: { queryClient: QueryClient } }) => unknown
    }
    expect(opts.loader).toBeTypeOf('function')

    const qc = new QueryClient()
    qc.setQueryData(['panel', 'me'], {
      role: 'admin',
      user: 'alice',
      views: ['risk'],
    })
    const ensureSpy = vi
      .spyOn(qc, 'ensureQueryData')
      .mockResolvedValue({} as never)

    await opts.loader!({ context: { queryClient: qc } })
    const keys = ensureSpy.mock.calls.map((c) => c[0].queryKey)
    expect(keys).toContainEqual(gateStatsQueryOptions().queryKey)
    expect(keys).toContainEqual(refusalGuardsQueryOptions().queryKey)

    vi.unstubAllGlobals()
  })
})
