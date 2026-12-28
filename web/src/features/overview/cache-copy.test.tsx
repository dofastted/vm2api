import {
  QueryClient,
  QueryClientProvider,
  QueryObserver,
  type UseQueryOptions,
} from '@tanstack/react-query'
import { Route as OverviewRoute } from '@/routes/_authenticated/overview'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { ApiError } from '@/lib/api'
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

function renderOverview(
  summary: Record<string, unknown>,
  rest: Record<string, unknown> = { ops: {} }
) {
  overviewState.queryKeys = []
  overviewState.current = {
    data: { summary, ...rest },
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
    expect(html).toContain('累计请求 · 缓存命中率 25%')
    expect(html).toContain('输入 10 / 输出 20 Token')
    expect(overviewState.queryKeys).toContainEqual(['panel', 'dashboard'])
    expect(overviewState.queryKeys).not.toContainEqual(['panel', 'usage'])
  })

  it('keeps a dash when no cache rate can be calculated', () => {
    const html = renderOverview({ tokens_in: 0, tokens_out: 0 })
    expect(html).toContain('缓存命中率 —')
  })

  it('shows unknown totals as a dash instead of zero', () => {
    const html = renderOverview({
      requests: null,
      tokens_in: null,
      tokens_out: null,
      cache_hit_rate: null,
    })
    expect(html).toContain('累计用量暂不可用')
    expect(html).not.toContain('输入 0 / 输出 0 Token')
  })

  it('alerts on errors of the last hour and never reads a failed query as zero', () => {
    expect(renderOverview({}, { ops: { requests: 9, errors: 3 } })).toContain(
      '近 1 小时错误 3'
    )
    const clean = renderOverview({}, { ops: { requests: 9, errors: 0 } })
    expect(clean).not.toContain('近 1 小时错误')
    const failed = renderOverview({}, { ops: null })
    expect(failed).toContain('近 1 小时错误数暂不可用')
    expect(failed).toContain('近 1 小时统计暂不可用')
    expect(failed).not.toContain('0 样本')
  })

  it('takes the 5h peak from every usable credential, Codex included', () => {
    const vms = [
      { id: 'c', has_token: true, utilization_5h: 0.2 },
      {
        id: 'x',
        has_token: true,
        platform: 'openai',
        codex_usage: { windows: [{ id: '5h', used_percent: 91 }] },
      },
    ]
    const html = renderOverview({ peak_5h: 0.2 }, { vms, ops: {} })
    expect(html.slice(html.indexOf('5h 额度使用率'))).toMatch(
      /^5h 额度使用率<\/div><div[^>]*>91</
    )
  })

  it('measures the process bar against machine memory', () => {
    const html = renderOverview(
      {},
      {
        ops: {},
        host: { rss: 25, mem_total: 100, heap_used: 25, heap_total: 25 },
      }
    )
    expect(html.slice(html.indexOf('>进程<'))).toMatch(
      /^>进程<\/span><div[^>]*><div[^>]*scaleX\(0\.25\)/
    )
  })

  it('renders static overview skeleton without pulse animation and matches responsive grids', () => {
    const html = renderToStaticMarkup(<OverviewSkeleton />)
    expect(html).not.toContain('animate-pulse')
    expect(html).toContain('min-w-[min(100%,15rem)]')
    expect(html).toContain('min-[440px]:h-24')
    expect(html).toContain('lg:w-55')
    expect(html.match(/mt-2 h-9 w-full/g)).toHaveLength(3)
    expect(html).toContain('sm:grid-cols-3')
    expect(html).toContain(
      'grid-cols-1 gap-3 min-[420px]:grid-cols-2 xl:grid-cols-4'
    )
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
    }) => void | Promise<void>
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

  it('recovers and refetches dashboard after a 401 error followed by re-login', async () => {
    stubSession(true)
    const fetchMock = vi
      .fn()
      .mockImplementationOnce(
        async (_input: RequestInfo | URL) =>
          new Response(JSON.stringify({ message: 'unauthorized' }), {
            status: 401,
            headers: { 'Content-Type': 'application/json' },
          })
      )
      .mockImplementationOnce(
        async (_input: RequestInfo | URL) =>
          new Response(
            JSON.stringify({
              vms: [{ id: 'vm-1', has_token: true }],
              summary: { active_vm: 'vm-1', requests: 12 },
              ops: {},
            }),
            {
              status: 200,
              headers: { 'Content-Type': 'application/json' },
            }
          )
      )
    vi.stubGlobal('fetch', fetchMock)

    const client = new QueryClient({
      defaultOptions: {
        queries: {
          retry: (failureCount, error) => {
            if (error instanceof ApiError && error.status === 401) return false
            return failureCount < 1
          },
          staleTime: 30_000,
        },
      },
    })
    client.setQueryData(['panel', 'me'], {
      user: 'ops',
      role: 'super',
      views: ['overview', 'vm'],
    })

    // 旧会话首次进入总览触发 401，session 被清理。
    overviewState.current = null
    runOverviewLoader(client)
    await client
      .getQueryCache()
      .find({ queryKey: ['panel', 'dashboard'] })
      ?.promise?.catch(() => undefined)
    expect(fetchMock).toHaveBeenCalledTimes(1)

    // 模拟在登录页完成重新登录：写入新会话 token，清理并刷新 me 缓存，未手动清理 dashboard 缓存。
    stubSession(true)
    client.removeQueries({ queryKey: ['panel', 'me'] })
    client.setQueryData(['panel', 'me'], {
      user: 'ops',
      role: 'super',
      views: ['overview', 'vm'],
    })

    // 重新进入总览：loader 立即重发 dashboard 请求，页面自动恢复渲染。
    runOverviewLoader(client)
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <OverviewPage />
      </QueryClientProvider>
    )
    expect(overviewState.dashOptions).not.toBeNull()
    expect(overviewState.dashOptions?.retryOnMount).not.toBe(false)

    const observer = new QueryObserver(client, overviewState.dashOptions!)
    const unsubscribe = observer.subscribe(() => {})
    await client
      .getQueryCache()
      .find({ queryKey: ['panel', 'dashboard'] })
      ?.promise?.catch(() => undefined)

    expect(fetchMock).toHaveBeenCalledTimes(2)
    const recoveredHtml = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <OverviewPage />
      </QueryClientProvider>
    )
    expect(recoveredHtml).toContain('vm-1')
    expect(recoveredHtml).not.toContain('加载失败')
    unsubscribe()
  })
})
