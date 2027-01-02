import {
  QueryCache,
  QueryClient,
  QueryClientProvider,
  QueryObserver,
  useQuery,
  type UseQueryOptions,
} from '@tanstack/react-query'
import type * as ReactQueryModule from '@tanstack/react-query'
import {
  Outlet,
  RouterProvider,
  createMemoryHistory,
  createRootRouteWithContext,
  createRoute,
  createRouter,
} from '@tanstack/react-router'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { LS_TOKEN } from '@/lib/session'
import { FleetActions } from '@/features/fleet/fleet-actions'
import {
  GEMINI_INVENTORY_KEY,
  geminiInventoryOptions,
} from '@/features/import/gemini-operations'
import { OverviewPage } from './index'
import { dashboardQueryOptions } from './queries'
import { refreshOverviewGemini } from './refresh'

vi.mock('@tanstack/react-router', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-router')>()
  return {
    ...actual,
    Link: ({ children }: { children?: React.ReactNode }) => <a>{children}</a>,
  }
})

vi.mock('@/components/layout/authenticated-layout', async () => {
  const { Outlet: RouterOutlet } = await import('@tanstack/react-router')
  return {
    AuthenticatedLayout: ({
      headerActions,
    }: {
      headerActions?: React.ReactNode
    }) => (
      <div>
        <header>{headerActions}</header>
        <RouterOutlet />
      </div>
    ),
  }
})

const mockQueryState = vi.hoisted(() => ({
  useRealQuery: false,
  reconciliation: { pending: 0, uncertain: 0, uncertain_ready: 0 },
  role: 'user' as 'admin' | 'super' | 'user',
  geminiEnvironments: [] as Array<Record<string, unknown>>,
  geminiCalls: [] as Array<{ enabled?: boolean; refetchInterval?: unknown }>,
  dashOptions: null as null | UseQueryOptions<unknown>,
  geminiOptions: null as null | UseQueryOptions<unknown>,
  refreshClick: null as null | (() => void),
  probeClick: null as null | (() => void),
  lastOnRefresh: undefined as
    undefined | ((qc: QueryClient) => Promise<void> | void),
  toastSuccess: vi.fn(),
  toastError: vi.fn(),
}))

vi.mock('@/features/fleet/fleet-actions', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/features/fleet/fleet-actions')>()
  return {
    ...actual,
    FleetActions: (props: React.ComponentProps<typeof actual.FleetActions>) => {
      mockQueryState.lastOnRefresh = props?.onRefresh
      return actual.FleetActions(props)
    },
  }
})

vi.mock('sonner', () => ({
  toast: {
    success: mockQueryState.toastSuccess,
    error: mockQueryState.toastError,
  },
}))

vi.mock('@/components/ui/button', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/button')>()
  return {
    ...actual,
    Button: (props: React.ComponentProps<typeof actual.Button>) => {
      if (props['aria-label'] === '刷新' && props.onClick) {
        mockQueryState.refreshClick = props.onClick as () => void
      }
      if (props.children === '额度探测' && props.onClick) {
        mockQueryState.probeClick = props.onClick as () => void
      }
      return actual.Button(props)
    },
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof ReactQueryModule>()
  return {
    ...actual,
    useQuery: (options?: {
      queryKey?: readonly unknown[]
      enabled?: boolean
      refetchInterval?: unknown
    }) => {
      const key = Array.isArray(options?.queryKey) ? options.queryKey : []
      if (key.includes('gemini-environments')) {
        mockQueryState.geminiCalls.push({
          enabled: options?.enabled,
          refetchInterval: options?.refetchInterval,
        })
        mockQueryState.geminiOptions = options as UseQueryOptions<unknown>
      }
      if (key.includes('dashboard')) {
        mockQueryState.dashOptions = options as UseQueryOptions<unknown>
      }
      if (mockQueryState.useRealQuery) {
        return actual.useQuery(options as UseQueryOptions<unknown>)
      }
      if (key.includes('quota-reconciliation')) {
        return { data: mockQueryState.reconciliation }
      }
      if (key.includes('me')) {
        return {
          data: { user: 'u1', role: mockQueryState.role },
          isLoading: false,
          error: null,
        }
      }
      if (key.includes('gemini-environments')) {
        if (options?.enabled === false) {
          return { data: undefined, isLoading: false, error: null }
        }
        return {
          data: {
            available: true,
            environments: mockQueryState.geminiEnvironments,
          },
          isLoading: false,
          error: null,
        }
      }
      return {
        data: {
          vms: [
            { id: 'a', has_token: true },
            { id: 'b', has_token: false },
          ],
          summary: {},
          totals: {},
          ops: {},
        },
        isLoading: false,
        error: null,
      }
    },
  }
})

it('alerts only administrators to pending and aged uncertain quota holds', () => {
  mockQueryState.role = 'admin'
  try {
    mockQueryState.reconciliation = {
      pending: 0,
      uncertain: 3,
      uncertain_ready: 0,
    }
    expect(renderToStaticMarkup(<OverviewPage />)).not.toContain(
      '请求次数待核对'
    )
    mockQueryState.reconciliation.uncertain_ready = 2
    expect(renderToStaticMarkup(<OverviewPage />)).toContain(
      '请求次数待核对 2 条'
    )
    mockQueryState.reconciliation.pending = 2
    expect(renderToStaticMarkup(<OverviewPage />)).toContain(
      '请求次数待核对 4 条'
    )
    mockQueryState.role = 'user'
    expect(renderToStaticMarkup(<OverviewPage />)).not.toContain(
      '请求次数待核对'
    )
  } finally {
    mockQueryState.reconciliation = {
      pending: 0,
      uncertain: 0,
      uncertain_ready: 0,
    }
    mockQueryState.role = 'user'
  }
})

describe('overview denominator wording', () => {
  it('names the different denominators beside the two ratios', () => {
    const html = renderToStaticMarkup(<OverviewPage />)
    expect(html).toContain('分母：有凭证的账号')
    expect(html).toContain('分母：全部虚拟机')
  })
})

describe('OverviewPage Google main-pool counter', () => {
  const sampleGeminiEnv = {
    id: 'gem-01',
    name: 'Gemini Env 01',
    proxy_id: 'px-1',
    proxy_ready: true,
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: true,
    billing_ready: true,
    availability_state: 'available',
    restricted: false,
    kernel_version: '0.6.13',
    created_at: '2026-12-08T00:00:00Z',
    updated_at: '2026-12-08T00:00:00Z',
    models: [],
    account: null,
  }

  it('includes authorized Gemini environments for admins without high-frequency polling', () => {
    mockQueryState.role = 'admin'
    mockQueryState.geminiCalls = []
    mockQueryState.geminiEnvironments = [sampleGeminiEnv]
    try {
      const html = renderToStaticMarkup(<OverviewPage />)
      const googleIdx = html.indexOf('Google')
      expect(googleIdx).toBeGreaterThan(-1)
      expect(html.slice(googleIdx, googleIdx + 240)).toContain('可用 1')
      expect(mockQueryState.geminiCalls).toEqual([
        { enabled: true, refetchInterval: false },
      ])
    } finally {
      mockQueryState.role = 'user'
      mockQueryState.geminiCalls = []
      mockQueryState.geminiEnvironments = []
    }
  })

  it('does not query gemini-environments for super role', () => {
    mockQueryState.role = 'super'
    mockQueryState.geminiCalls = []
    mockQueryState.geminiEnvironments = [sampleGeminiEnv]
    try {
      const html = renderToStaticMarkup(<OverviewPage />)
      const googleIdx = html.indexOf('Google')
      expect(googleIdx).toBeGreaterThan(-1)
      expect(html.slice(googleIdx, googleIdx + 240)).toContain('仅管理员可见')
      expect(html.slice(googleIdx, googleIdx + 240)).not.toContain('可用 0')
      expect(mockQueryState.geminiCalls).toEqual([
        { enabled: false, refetchInterval: false },
      ])
    } finally {
      mockQueryState.role = 'user'
      mockQueryState.geminiCalls = []
      mockQueryState.geminiEnvironments = []
    }
  })
})

describe('Overview manual refresh with FleetActions', () => {
  const sampleGeminiEnv = {
    id: 'gem-01',
    name: 'Gemini Env 01',
    proxy_id: 'px-1',
    proxy_ready: true,
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: true,
    billing_ready: true,
    availability_state: 'available',
    restricted: false,
    kernel_version: '0.6.13',
    created_at: '2026-12-08T00:00:00Z',
    updated_at: '2026-12-08T00:00:00Z',
    models: [],
    account: null,
  }

  afterEach(() => {
    mockQueryState.useRealQuery = false
    mockQueryState.geminiCalls = []
    mockQueryState.dashOptions = null
    mockQueryState.geminiOptions = null
    mockQueryState.refreshClick = null
    mockQueryState.probeClick = null
    mockQueryState.lastOnRefresh = undefined
    mockQueryState.toastSuccess.mockReset()
    mockQueryState.toastError.mockReset()
    vi.unstubAllGlobals()
  })

  function stubSession() {
    const store = new Map([[LS_TOKEN, 'panel-token']])
    vi.stubGlobal('self', globalThis)
    vi.stubGlobal('window', {
      origin: 'https://console.example',
      location: { hostname: 'console.example' },
    })
    vi.stubGlobal('location', { hostname: 'console.example' })
    vi.stubGlobal('document', { cookie: '' })
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => store.get(key) ?? null,
      setItem: (key: string, value: string) => store.set(key, value),
      removeItem: (key: string) => store.delete(key),
    })
  }

  function jsonResponse(body: unknown) {
    return new Response(JSON.stringify(body), {
      status: 200,
      headers: { 'Content-Type': 'application/json' },
    })
  }

  async function createAuthenticatedTestRouter({
    initialEntry,
    client,
    billingComponent,
  }: {
    initialEntry: string
    client: QueryClient
    billingComponent?: () => React.ReactNode
  }) {
    const { Route: AuthenticatedRoute } =
      await import('@/routes/_authenticated/route')
    const rootRoute = createRootRouteWithContext<{
      queryClient: QueryClient
    }>()({
      component: () => <Outlet />,
    })
    const authRoute = createRoute({
      getParentRoute: () => rootRoute,
      id: '/_authenticated',
      beforeLoad: AuthenticatedRoute.options.beforeLoad,
      component: AuthenticatedRoute.options.component,
    })
    const overviewRoute = createRoute({
      getParentRoute: () => authRoute,
      path: '/overview',
      component: OverviewPage,
    })
    const billingRoute = createRoute({
      getParentRoute: () => authRoute,
      path: '/billing',
      component: billingComponent ?? (() => <div>billing</div>),
    })
    const routeTree = rootRoute.addChildren([
      authRoute.addChildren([overviewRoute, billingRoute]),
    ])
    const router = createRouter({
      routeTree,
      history: createMemoryHistory({ initialEntries: [initialEntry] }),
      context: { queryClient: client },
    })
    await router.load()
    return router
  }

  it('invalidates and awaits GEMINI_INVENTORY_KEY on admin refresh so Google count updates in one click', async () => {
    stubSession()
    mockQueryState.useRealQuery = true

    let dashCount = 0
    let geminiCount = 0
    let resolveSecondGemini!: (res: Response) => void
    const secondGeminiPending = new Promise<Response>((resolve) => {
      resolveSecondGemini = resolve
    })

    const fetchMock = vi.fn((input: RequestInfo | URL) => {
      const url = String(input)
      if (url.includes('/api/panel/dashboard')) {
        dashCount += 1
        return Promise.resolve(
          jsonResponse({
            vms: [],
            summary: { active_vm: `dash-${dashCount}` },
            ops: {},
          })
        )
      }
      if (url.includes('/api/panel/gemini')) {
        geminiCount += 1
        if (geminiCount === 1) {
          return Promise.resolve(
            jsonResponse({ available: true, environments: [] })
          )
        }
        return secondGeminiPending
      }
      return Promise.resolve(jsonResponse({}))
    })
    vi.stubGlobal('fetch', fetchMock)

    const client = new QueryClient({
      defaultOptions: { queries: { staleTime: 30_000 } },
    })
    client.setQueryData(['panel', 'me'], {
      user: 'root',
      role: 'admin',
      views: ['overview', 'vm'],
    })

    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <FleetActions onRefresh={(qc) => refreshOverviewGemini(qc, true)} />
        <OverviewPage />
      </QueryClientProvider>
    )

    expect(mockQueryState.dashOptions).not.toBeNull()
    expect(mockQueryState.geminiOptions).not.toBeNull()
    expect(mockQueryState.geminiOptions?.refetchInterval).toBe(false)
    expect(mockQueryState.geminiOptions?.enabled).toBe(true)

    const dashSub = new QueryObserver(
      client,
      mockQueryState.dashOptions!
    ).subscribe(() => {})
    const geminiSub = new QueryObserver(
      client,
      mockQueryState.geminiOptions!
    ).subscribe(() => {})

    await vi.waitFor(() => {
      expect(dashCount).toBe(1)
      expect(geminiCount).toBe(1)
      expect(client.getQueryState(['panel', 'dashboard'])?.status).toBe(
        'success'
      )
      expect(client.getQueryState(GEMINI_INVENTORY_KEY)?.status).toBe('success')
    })

    const initialHtml = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <OverviewPage />
      </QueryClientProvider>
    )
    const initialGoogleIdx = initialHtml.indexOf('Google')
    expect(initialGoogleIdx).toBeGreaterThan(-1)
    expect(
      initialHtml.slice(initialGoogleIdx, initialGoogleIdx + 240)
    ).toContain('可用 0')

    expect(mockQueryState.refreshClick).toBeTypeOf('function')
    mockQueryState.refreshClick!()

    await vi.waitFor(() => {
      expect(dashCount).toBe(2)
      expect(geminiCount).toBe(2)
    })
    await new Promise((resolve) => setTimeout(resolve, 0))
    expect(mockQueryState.toastSuccess).not.toHaveBeenCalled()

    resolveSecondGemini(
      jsonResponse({ available: true, environments: [sampleGeminiEnv] })
    )

    await vi.waitFor(() => {
      expect(mockQueryState.toastSuccess).toHaveBeenCalledWith('已刷新')
    })

    const refreshedHtml = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <OverviewPage />
      </QueryClientProvider>
    )
    const refreshedGoogleIdx = refreshedHtml.indexOf('Google')
    expect(refreshedGoogleIdx).toBeGreaterThan(-1)
    expect(
      refreshedHtml.slice(refreshedGoogleIdx, refreshedGoogleIdx + 240)
    ).toContain('可用 1')

    dashSub()
    geminiSub()
  })

  it.each(['/overview', '/overview/'])(
    'refreshes both dashboard and Gemini inventory when admin clicks header refresh on %s',
    async (entry) => {
      stubSession()
      mockQueryState.useRealQuery = true

      let dashCount = 0
      let geminiCount = 0
      let resolveSecondGemini!: (res: Response) => void
      const secondGeminiPending = new Promise<Response>((resolve) => {
        resolveSecondGemini = resolve
      })

      const fetchMock = vi.fn((input: RequestInfo | URL) => {
        const url = String(input)
        if (url.includes('/api/panel/dashboard')) {
          dashCount += 1
          return Promise.resolve(
            jsonResponse({
              vms: [],
              summary: { active_vm: `dash-${dashCount}` },
              ops: {},
            })
          )
        }
        if (url.includes('/api/panel/gemini')) {
          geminiCount += 1
          if (geminiCount === 1) {
            return Promise.resolve(
              jsonResponse({ available: true, environments: [] })
            )
          }
          return secondGeminiPending
        }
        return Promise.resolve(jsonResponse({}))
      })
      vi.stubGlobal('fetch', fetchMock)

      const client = new QueryClient({
        defaultOptions: { queries: { staleTime: 30_000 } },
      })
      client.setQueryData(['panel', 'me'], {
        user: 'root',
        role: 'admin',
        views: ['overview', 'vm'],
      })

      const router = await createAuthenticatedTestRouter({
        initialEntry: entry,
        client,
      })
      expect(router.state.location.pathname).toBe(entry)

      renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <RouterProvider router={router} />
        </QueryClientProvider>
      )

      const dashSub = new QueryObserver(
        client,
        mockQueryState.dashOptions!
      ).subscribe(() => {})
      const geminiSub = new QueryObserver(
        client,
        mockQueryState.geminiOptions!
      ).subscribe(() => {})

      await vi.waitFor(() => {
        expect(dashCount).toBe(1)
        expect(geminiCount).toBe(1)
        expect(client.getQueryState(['panel', 'dashboard'])?.status).toBe(
          'success'
        )
        expect(client.getQueryState(GEMINI_INVENTORY_KEY)?.status).toBe(
          'success'
        )
      })

      const beforeHtml = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <RouterProvider router={router} />
        </QueryClientProvider>
      )
      const beforeGoogleIdx = beforeHtml.indexOf('Google')
      expect(beforeGoogleIdx).toBeGreaterThan(-1)
      expect(
        beforeHtml.slice(beforeGoogleIdx, beforeGoogleIdx + 240)
      ).toContain('可用 0')

      expect(mockQueryState.refreshClick).toBeTypeOf('function')
      mockQueryState.refreshClick!()

      await vi.waitFor(() => {
        expect(dashCount).toBe(2)
        expect(geminiCount).toBe(2)
      })
      await new Promise((resolve) => setTimeout(resolve, 0))
      expect(mockQueryState.toastSuccess).not.toHaveBeenCalled()

      resolveSecondGemini(
        jsonResponse({ available: true, environments: [sampleGeminiEnv] })
      )

      await vi.waitFor(() => {
        expect(mockQueryState.toastSuccess).toHaveBeenCalledWith('已刷新')
      })

      const refreshedHtml = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <RouterProvider router={router} />
        </QueryClientProvider>
      )
      const refreshedGoogleIdx = refreshedHtml.indexOf('Google')
      expect(refreshedGoogleIdx).toBeGreaterThan(-1)
      expect(
        refreshedHtml.slice(refreshedGoogleIdx, refreshedGoogleIdx + 240)
      ).toContain('可用 1')

      dashSub()
      geminiSub()
    }
  )

  it('sends zero Gemini requests and skips refresh chunk when super clicks refresh on overview', async () => {
    stubSession()
    mockQueryState.useRealQuery = true

    let dashCount = 0
    let geminiCount = 0
    const fetchMock = vi.fn((input: RequestInfo | URL) => {
      const url = String(input)
      if (url.includes('/api/panel/dashboard')) {
        dashCount += 1
        return Promise.resolve(
          jsonResponse({
            vms: [],
            summary: { active_vm: `dash-${dashCount}` },
            ops: {},
          })
        )
      }
      if (url.includes('/api/panel/gemini')) {
        geminiCount += 1
        return Promise.resolve(
          jsonResponse({ available: true, environments: [sampleGeminiEnv] })
        )
      }
      return Promise.resolve(jsonResponse({}))
    })
    vi.stubGlobal('fetch', fetchMock)

    const client = new QueryClient({
      defaultOptions: { queries: { staleTime: 30_000 } },
    })
    client.setQueryData(['panel', 'me'], {
      user: 'ops',
      role: 'super',
      views: ['overview', 'vm'],
    })

    const router = await createAuthenticatedTestRouter({
      initialEntry: '/overview',
      client,
    })

    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <RouterProvider router={router} />
      </QueryClientProvider>
    )

    expect(mockQueryState.lastOnRefresh).toBeUndefined()
    expect(mockQueryState.geminiOptions?.enabled).toBe(false)
    expect(mockQueryState.geminiOptions?.refetchInterval).toBe(false)

    const dashSub = new QueryObserver(
      client,
      mockQueryState.dashOptions!
    ).subscribe(() => {})
    const geminiSub = new QueryObserver(
      client,
      mockQueryState.geminiOptions!
    ).subscribe(() => {})

    await vi.waitFor(() => {
      expect(dashCount).toBe(1)
      expect(client.getQueryState(['panel', 'dashboard'])?.status).toBe(
        'success'
      )
    })
    expect(geminiCount).toBe(0)

    mockQueryState.refreshClick!()

    await vi.waitFor(() => {
      expect(dashCount).toBe(2)
      expect(mockQueryState.toastSuccess).toHaveBeenCalledWith('已刷新')
    })
    expect(geminiCount).toBe(0)

    dashSub()
    geminiSub()
  })

  it('does not refetch active gemini-environments when admin clicks refresh outside overview', async () => {
    stubSession()
    mockQueryState.useRealQuery = true

    let dashCount = 0
    let geminiCount = 0
    const fetchMock = vi.fn((input: RequestInfo | URL) => {
      const url = String(input)
      if (url.includes('/api/panel/dashboard')) {
        dashCount += 1
        return Promise.resolve(
          jsonResponse({
            vms: [],
            summary: { active_vm: `dash-${dashCount}` },
            ops: {},
          })
        )
      }
      if (url.includes('/api/panel/gemini')) {
        geminiCount += 1
        return Promise.resolve(
          jsonResponse({ available: true, environments: [sampleGeminiEnv] })
        )
      }
      return Promise.resolve(jsonResponse({}))
    })
    vi.stubGlobal('fetch', fetchMock)

    const client = new QueryClient({
      defaultOptions: { queries: { staleTime: 30_000 } },
    })
    client.setQueryData(['panel', 'me'], {
      user: 'root',
      role: 'admin',
      views: ['overview', 'billing', 'logs'],
    })

    function BillingInventoryHarness() {
      useQuery(dashboardQueryOptions())
      useQuery({
        ...geminiInventoryOptions(),
        enabled: true,
        refetchInterval: false,
      })
      return <div>billing</div>
    }

    const router = await createAuthenticatedTestRouter({
      initialEntry: '/billing',
      client,
      billingComponent: BillingInventoryHarness,
    })

    const html = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <RouterProvider router={router} />
      </QueryClientProvider>
    )
    expect(html).toContain('billing')

    const dashSub = new QueryObserver(
      client,
      mockQueryState.dashOptions!
    ).subscribe(() => {})
    const geminiSub = new QueryObserver(
      client,
      mockQueryState.geminiOptions!
    ).subscribe(() => {})

    await vi.waitFor(() => {
      expect(dashCount).toBe(1)
      expect(geminiCount).toBe(1)
      expect(client.getQueryState(['panel', 'dashboard'])?.status).toBe(
        'success'
      )
      expect(client.getQueryState(GEMINI_INVENTORY_KEY)?.status).toBe('success')
    })

    expect(mockQueryState.refreshClick).toBeTypeOf('function')
    mockQueryState.refreshClick!()

    await vi.waitFor(() => {
      expect(dashCount).toBe(2)
      expect(mockQueryState.toastSuccess).toHaveBeenCalledWith('已刷新')
    })
    await new Promise((resolve) => setTimeout(resolve, 0))
    expect(geminiCount).toBe(1)

    dashSub()
    geminiSub()
  })

  it('does not refetch gemini-environments when admin triggers quota probe on overview', async () => {
    stubSession()
    mockQueryState.useRealQuery = true

    let dashCount = 0
    let geminiCount = 0
    let probeCount = 0
    const fetchMock = vi.fn((input: RequestInfo | URL) => {
      const url = String(input)
      if (url.includes('/api/panel/dashboard')) {
        dashCount += 1
        return Promise.resolve(
          jsonResponse({
            vms: [],
            summary: { active_vm: `dash-${dashCount}` },
            ops: {},
          })
        )
      }
      if (url.includes('/api/panel/gemini')) {
        geminiCount += 1
        return Promise.resolve(
          jsonResponse({ available: true, environments: [sampleGeminiEnv] })
        )
      }
      if (url.includes('/api/panel/probe')) {
        probeCount += 1
        return Promise.resolve(
          jsonResponse({ items: [{ vm_id: 'vm-1', ok: true }] })
        )
      }
      return Promise.resolve(jsonResponse({}))
    })
    vi.stubGlobal('fetch', fetchMock)

    const client = new QueryClient({
      defaultOptions: { queries: { staleTime: 30_000 } },
    })
    client.setQueryData(['panel', 'me'], {
      user: 'root',
      role: 'admin',
      views: ['overview', 'vm'],
    })

    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <FleetActions onRefresh={(qc) => refreshOverviewGemini(qc, true)} />
        <OverviewPage />
      </QueryClientProvider>
    )

    const dashSub = new QueryObserver(
      client,
      mockQueryState.dashOptions!
    ).subscribe(() => {})
    const geminiSub = new QueryObserver(
      client,
      mockQueryState.geminiOptions!
    ).subscribe(() => {})

    await vi.waitFor(() => {
      expect(dashCount).toBe(1)
      expect(geminiCount).toBe(1)
    })

    expect(mockQueryState.probeClick).toBeTypeOf('function')
    mockQueryState.probeClick!()

    await vi.waitFor(() => {
      expect(probeCount).toBe(1)
      expect(dashCount).toBe(2)
      expect(mockQueryState.toastSuccess).toHaveBeenCalledWith('探测完成 1/1')
    })
    expect(geminiCount).toBe(1)

    dashSub()
    geminiSub()
  })

  it('does not show refresh success toast when Gemini inventory refetch fails on admin refresh', async () => {
    stubSession()
    mockQueryState.useRealQuery = true

    let dashCount = 0
    let geminiCount = 0
    const cacheErrors: unknown[] = []
    const fetchMock = vi.fn((input: RequestInfo | URL) => {
      const url = String(input)
      if (url.includes('/api/panel/dashboard')) {
        dashCount += 1
        return Promise.resolve(
          jsonResponse({
            vms: [],
            summary: { active_vm: `dash-${dashCount}` },
            ops: {},
          })
        )
      }
      if (url.includes('/api/panel/gemini')) {
        geminiCount += 1
        if (geminiCount === 1) {
          return Promise.resolve(
            jsonResponse({ available: true, environments: [sampleGeminiEnv] })
          )
        }
        return Promise.resolve(
          new Response(JSON.stringify({ message: 'gemini down' }), {
            status: 500,
            headers: { 'Content-Type': 'application/json' },
          })
        )
      }
      return Promise.resolve(jsonResponse({}))
    })
    vi.stubGlobal('fetch', fetchMock)

    const client = new QueryClient({
      defaultOptions: { queries: { staleTime: 30_000 } },
      queryCache: new QueryCache({
        onError: (error) => {
          cacheErrors.push(error)
        },
      }),
    })
    client.setQueryData(['panel', 'me'], {
      user: 'root',
      role: 'admin',
      views: ['overview', 'vm'],
    })

    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <FleetActions onRefresh={(qc) => refreshOverviewGemini(qc, true)} />
        <OverviewPage />
      </QueryClientProvider>
    )

    const dashSub = new QueryObserver(
      client,
      mockQueryState.dashOptions!
    ).subscribe(() => {})
    const geminiSub = new QueryObserver(
      client,
      mockQueryState.geminiOptions!
    ).subscribe(() => {})

    await vi.waitFor(() => {
      expect(dashCount).toBe(1)
      expect(geminiCount).toBe(1)
      expect(client.getQueryState(GEMINI_INVENTORY_KEY)?.status).toBe('success')
    })

    expect(mockQueryState.refreshClick).toBeTypeOf('function')
    mockQueryState.refreshClick!()

    await vi.waitFor(() => {
      expect(dashCount).toBe(2)
      expect(geminiCount).toBe(2)
      expect(cacheErrors).toHaveLength(1)
    })
    await new Promise((resolve) => setTimeout(resolve, 0))

    expect(mockQueryState.toastSuccess).not.toHaveBeenCalled()
    const retainedHtml = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <OverviewPage />
      </QueryClientProvider>
    )
    const retainedGoogleIdx = retainedHtml.indexOf('Google')
    expect(retainedGoogleIdx).toBeGreaterThan(-1)
    expect(
      retainedHtml.slice(retainedGoogleIdx, retainedGoogleIdx + 240)
    ).toContain('可用 1')

    dashSub()
    geminiSub()
  })
})
