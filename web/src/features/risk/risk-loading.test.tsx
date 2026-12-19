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
