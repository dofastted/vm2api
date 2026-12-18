import {
  QueryCache,
  QueryClient,
  QueryClientProvider,
  QueryObserver,
  type UseQueryOptions,
} from '@tanstack/react-query'
import { Route as OverviewRoute } from '@/routes/_authenticated/overview'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { LS_TOKEN } from '@/lib/session'
import { OverviewPage } from './index'
import { OverviewSkeleton } from './overview-skeleton'

const overviewState = vi.hoisted(() => ({
  current: null as null | Record<string, unknown>,
  queryKeys: [] as Array<readonly unknown[]>,
  dashOptions: null as null | UseQueryOptions<unknown>,
}))

vi.mock('@tanstack/react-router', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-router')>()
  return {
    ...actual,
    Link: ({ children }: { children?: React.ReactNode }) => <a>{children}</a>,
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: (options: UseQueryOptions<unknown>) => {
      overviewState.queryKeys.push(options.queryKey)
      if (
        Array.isArray(options.queryKey) &&
        options.queryKey[1] === 'dashboard'
      ) {
        overviewState.dashOptions = options
      }
      if (overviewState.current === null) {
        return actual.useQuery(options)
      }
      return overviewState.current
    },
  }
})

function renderOverview(summary: Record<string, unknown>) {
  overviewState.queryKeys = []
  overviewState.current = {
    data: { summary, ops: {} },
    isLoading: false,
    error: null,
  }
  return renderToStaticMarkup(<OverviewPage />)
}

describe('overview cache wording', () => {
  it('names the measured cache hit rate and token order without querying /usage', () => {
    const html = renderOverview({
      cache_hit_rate: 0.25,
      tokens_in: 10,
      tokens_out: 20,
      requests: 7,
      peak_5h: 0.42,
    })
    expect(html).toContain('请求 · 缓存命中率 25%')
    expect(html).toContain('输入 10 / 输出 20 Token')
    expect(overviewState.queryKeys).toContainEqual(['panel', 'dashboard'])
    expect(overviewState.queryKeys).not.toContainEqual(['panel', 'usage'])
  })

  it('keeps a dash when no cache rate can be calculated', () => {
    const html = renderOverview({ tokens_in: 0, tokens_out: 0 })
    expect(html).toContain('请求 · 缓存命中率 —')
  })

  it('renders static overview skeleton without pulse animation and matches responsive grids', () => {
    const html = renderToStaticMarkup(<OverviewSkeleton />)
    expect(html).not.toContain('animate-pulse')
    expect(html).toContain('sm:grid-cols-3')
    expect(html).toContain('grid-cols-2 gap-3 lg:grid-cols-4')
    expect(html).toContain('grid-cols-2 gap-px bg-border/60 xl:grid-cols-5')
  })
})

describe('/overview route loader', () => {
  afterEach(() => {
    overviewState.current = null
    overviewState.dashOptions = null
    vi.unstubAllGlobals()
  })

  function stubSession(hasToken: boolean) {
    const store = new Map(hasToken ? [[LS_TOKEN, 'panel-token']] : [])
    vi.stubGlobal('location', { hostname: 'console.example' })
    vi.stubGlobal('document', { cookie: '' })
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => store.get(key) ?? null,
      setItem: (key: string, value: string) => store.set(key, value),
      removeItem: (key: string) => store.delete(key),
    })
  }

  function runOverviewLoader(queryClient: QueryClient) {
    const loader = OverviewRoute.options.loader as unknown as (arg: {
      context: { queryClient: QueryClient }
    }) => Promise<unknown>
    return loader({ context: { queryClient } })
  }

  it('skips dashboard prefetch when session is absent or role lacks overview view', async () => {
    const fetchMock = vi.fn()
    vi.stubGlobal('fetch', fetchMock)

    stubSession(false)
    await runOverviewLoader(new QueryClient())
    expect(fetchMock).not.toHaveBeenCalled()

    stubSession(true)
    const tenantClient = new QueryClient()
    tenantClient.setQueryData(['panel', 'me'], {
      user: 'u1',
      role: 'user',
      views: ['vm', 'logs'],
    })
    await runOverviewLoader(tenantClient)
    expect(fetchMock).not.toHaveBeenCalled()
  })

  it('starts non-blocking dashboard prefetch for authorized roles and reuses in-flight/cached query', async () => {
    stubSession(true)
    let resolveDashboard!: (res: Response) => void
    const fetchMock = vi.fn(
      (_input: RequestInfo | URL) =>
        new Promise<Response>((resolve) => {
          resolveDashboard = resolve
        })
    )
    vi.stubGlobal('fetch', fetchMock)

    const queryClient = new QueryClient({
      defaultOptions: { queries: { staleTime: 30_000 } },
    })
    queryClient.setQueryData(['panel', 'me'], {
      user: 'ops',
      role: 'super',
      views: ['overview', 'vm'],
    })

    const loaderResult = runOverviewLoader(queryClient)
    expect(loaderResult).toBeUndefined()
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(String(fetchMock.mock.calls[0]?.[0])).toContain(
      '/api/panel/dashboard'
    )

    // 仍在请求中时再次触发 loader，应复用在途请求而不重发。
    await runOverviewLoader(queryClient)
    expect(fetchMock).toHaveBeenCalledTimes(1)

    resolveDashboard(
      new Response(JSON.stringify({ vms: [], summary: {}, ops: {} }), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      })
    )
    await queryClient.getQueryCache().find({ queryKey: ['panel', 'dashboard'] })
      ?.promise

    await runOverviewLoader(queryClient)
    expect(fetchMock).toHaveBeenCalledTimes(1)
  })

  it('shares a single retry round, one error notification, and failure UI on cold-start 503', async () => {
    stubSession(true)
    const fetchMock = vi.fn(
      async (_input: RequestInfo | URL) =>
        new Response(JSON.stringify({ message: 'service unavailable' }), {
          status: 503,
          headers: { 'Content-Type': 'application/json' },
        })
    )
    vi.stubGlobal('fetch', fetchMock)

    const onError = vi.fn()
    const createClient = () => {
      const client = new QueryClient({
        defaultOptions: {
          queries: {
            retry: (failureCount) => failureCount < 1,
            retryDelay: 0,
            staleTime: 30_000,
          },
        },
        queryCache: new QueryCache({ onError }),
      })
      client.setQueryData(['panel', 'me'], {
        user: 'ops',
        role: 'super',
        views: ['overview', 'vm'],
      })
      return client
    }

    // 场景 1：loader 启动后页面立即挂载（仍在请求中），随后连续 503 失败。
    const inFlightClient = createClient()
    overviewState.current = null
    runOverviewLoader(inFlightClient)

    const pendingHtml = renderToStaticMarkup(
      <QueryClientProvider client={inFlightClient}>
        <OverviewPage />
      </QueryClientProvider>
    )
    expect(pendingHtml).not.toContain('加载失败')
    expect(overviewState.dashOptions).not.toBeNull()

    const observer1 = new QueryObserver(
      inFlightClient,
      overviewState.dashOptions!
    )
    const unsubscribe1 = observer1.subscribe(() => {})
    await inFlightClient
      .getQueryCache()
      .find({ queryKey: ['panel', 'dashboard'] })
      ?.promise?.catch(() => undefined)

    expect(fetchMock).toHaveBeenCalledTimes(2)
    expect(onError).toHaveBeenCalledTimes(1)
    const failedHtml1 = renderToStaticMarkup(
      <QueryClientProvider client={inFlightClient}>
        <OverviewPage />
      </QueryClientProvider>
    )
    expect(failedHtml1).toContain('加载失败')
    expect(failedHtml1).toContain('service unavailable')
    unsubscribe1()

    // 场景 2：预取已整轮 503 失败后页面才挂载，不再发起第二轮重试。
    fetchMock.mockClear()
    onError.mockClear()
    const settledClient = createClient()
    runOverviewLoader(settledClient)
    await settledClient
      .getQueryCache()
      .find({ queryKey: ['panel', 'dashboard'] })
      ?.promise?.catch(() => undefined)

    expect(fetchMock).toHaveBeenCalledTimes(2)
    expect(onError).toHaveBeenCalledTimes(1)

    renderToStaticMarkup(
      <QueryClientProvider client={settledClient}>
        <OverviewPage />
      </QueryClientProvider>
    )
    const observer2 = new QueryObserver(
      settledClient,
      overviewState.dashOptions!
    )
    const unsubscribe2 = observer2.subscribe(() => {})
    await Promise.resolve()

    expect(fetchMock).toHaveBeenCalledTimes(2)
    expect(onError).toHaveBeenCalledTimes(1)
    const failedHtml2 = renderToStaticMarkup(
      <QueryClientProvider client={settledClient}>
        <OverviewPage />
      </QueryClientProvider>
    )
    expect(failedHtml2).toContain('加载失败')
    unsubscribe2()
  })
})
