import type { ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError } from '@/lib/api'
import { expirePanelSession, hasSession, setSession } from '@/lib/session'

const routeTestState = vi.hoisted(() => {
  const values = new Map<string, string>()
  vi.stubGlobal('location', { hostname: 'console.example', protocol: 'https:' })
  vi.stubGlobal('document', { cookie: '' })
  vi.stubGlobal('localStorage', {
    getItem: (key: string) => values.get(key) ?? null,
    setItem: (key: string, value: string) => values.set(key, value),
    removeItem: (key: string) => values.delete(key),
    clear: () => values.clear(),
  })
  return {
    storage: values,
    effects: [] as Array<() => void>,
    navigateMock: vi.fn(),
    resetPanelQuerySessionMock: vi.fn(() => Promise.resolve()),
    meQueryResult: {
      data: undefined as unknown,
      error: null as unknown,
    },
  }
})

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useEffect: (fn: () => void) => {
      routeTestState.effects.push(fn)
    },
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-query')>()),
  useQuery: () => routeTestState.meQueryResult,
  useQueryClient: () => ({}),
}))

vi.mock('@tanstack/react-router', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-router')>()),
  createFileRoute: () => (options: unknown) => ({ options }),
  lazyRouteComponent: (
    importer: () => Promise<Record<string, unknown>>,
    exportName?: string
  ) => ({
    __importer: importer,
    __exportName: exportName ?? 'default',
  }),
  redirect: (options: unknown) => ({ isRedirect: true, options }),
  useNavigate: () => routeTestState.navigateMock,
  useRouterState: () => false,
}))

vi.mock('sonner', () => ({
  toast: { error: vi.fn(), success: vi.fn() },
}))

vi.mock('@/lib/query-session', () => ({
  resetPanelQuerySession: routeTestState.resetPanelQuerySessionMock,
}))

vi.mock('@/components/layout/authenticated-layout', () => ({
  AuthenticatedLayout: ({ children }: { children?: ReactNode }) => (
    <div data-shell='authenticated-layout'>{children}</div>
  ),
}))

async function loadAuthenticatedComponent() {
  const { Route } = await import('@/routes/_authenticated/route')
  const comp = (Route.options as { component: unknown }).component
  if (typeof comp === 'function') return comp as () => ReactNode
  const lazy = comp as {
    __importer: () => Promise<Record<string, unknown>>
    __exportName: string
  }
  const mod = await lazy.__importer()
  return mod[lazy.__exportName] as () => ReactNode
}

describe('P2: _authenticated route 401 effect aligns with dev semantics and avoids duplicate logout', () => {
  beforeEach(async () => {
    routeTestState.storage.clear()
    vi.stubGlobal('location', {
      hostname: 'console.example',
      protocol: 'https:',
    })
    vi.stubGlobal('document', { cookie: '' })
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => routeTestState.storage.get(key) ?? null,
      setItem: (key: string, value: string) =>
        routeTestState.storage.set(key, value),
      removeItem: (key: string) => routeTestState.storage.delete(key),
      clear: () => routeTestState.storage.clear(),
    })
    routeTestState.effects = []
    routeTestState.navigateMock.mockReset()
    routeTestState.resetPanelQuerySessionMock.mockClear()
    routeTestState.meQueryResult = {
      data: undefined,
      error: new ApiError('登录已过期', 401),
    }
    const { useAuthStore } = await import('@/stores/auth-store')
    useAuthStore.setState({
      token: 'tok-alice',
      user: 'alice',
      me: { user: 'alice', role: 'user', views: ['keys'] },
    })
  })

  afterEach(() => {
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
  })

  it('clears auth store and sends no /api/panel/logout when panelFetch already expired session on meQuery 401', async () => {
    const { useAuthStore } = await import('@/stores/auth-store')
    const fetchMock = vi.fn(async () => new Response('{}', { status: 200 }))
    vi.stubGlobal('fetch', fetchMock)

    setSession('tok-alice', 'alice')
    // panelFetch calls expirePanelSession() before throwing 401 to meQuery.
    expirePanelSession()
    expect(hasSession()).toBe(false)

    const Authenticated = await loadAuthenticatedComponent()
    renderToStaticMarkup(<Authenticated />)
    for (const effect of routeTestState.effects) effect()

    expect(useAuthStore.getState()).toMatchObject({
      token: '',
      user: '',
      me: null,
    })
    expect(fetchMock).not.toHaveBeenCalled()
    expect(routeTestState.resetPanelQuerySessionMock).toHaveBeenCalledTimes(1)
    expect(routeTestState.navigateMock).toHaveBeenCalledWith({ to: '/login' })
  })

  it('sends /api/panel/logout at most once when signOut runs before meQuery 401 effect', async () => {
    const { useAuthStore } = await import('@/stores/auth-store')
    const fetchMock = vi.fn(
      async (_input: RequestInfo | URL, _init?: RequestInit) =>
        new Response('{}', { status: 200 })
    )
    vi.stubGlobal('fetch', fetchMock)

    setSession('tok-alice', 'alice')
    useAuthStore.getState().signOut()
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(String(fetchMock.mock.calls[0]?.[0])).toContain('/api/panel/logout')

    const Authenticated = await loadAuthenticatedComponent()
    renderToStaticMarkup(<Authenticated />)
    for (const effect of routeTestState.effects) effect()

    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(useAuthStore.getState()).toMatchObject({
      token: '',
      user: '',
      me: null,
    })
    expect(routeTestState.resetPanelQuerySessionMock).toHaveBeenCalledTimes(1)
    expect(routeTestState.navigateMock).toHaveBeenCalledWith({ to: '/login' })
  })
})
