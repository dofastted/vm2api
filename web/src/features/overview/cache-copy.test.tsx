import { QueryClient } from '@tanstack/react-query'
import { Route as OverviewRoute } from '@/routes/_authenticated/overview'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { LS_TOKEN } from '@/lib/session'
import { OverviewPage } from './index'

const overviewState = vi.hoisted(() => ({
  current: null as null | Record<string, unknown>,
  queryKeys: [] as Array<readonly unknown[]>,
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
    useQuery: (options: { queryKey: readonly unknown[] }) => {
      overviewState.queryKeys.push(options.queryKey)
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
})

describe('/overview route loader', () => {
  afterEach(() => {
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
})
