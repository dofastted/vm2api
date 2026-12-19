import type { ReactNode } from 'react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError } from '@/lib/api'

const routeTestState = vi.hoisted(() => ({
  effects: [] as Array<() => void>,
  hasSessionValue: false,
  navigateMock: vi.fn(),
  signOutMock: vi.fn(),
  setMeMock: vi.fn(),
  resetPanelQuerySessionMock: vi.fn(() => Promise.resolve()),
  meQueryResult: {
    data: undefined as unknown,
    error: null as unknown,
  },
}))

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

vi.mock('@/lib/session', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/session')>()),
  hasSession: () => routeTestState.hasSessionValue,
}))

vi.mock('@/lib/query-session', () => ({
  resetPanelQuerySession: routeTestState.resetPanelQuerySessionMock,
}))

vi.mock('@/stores/auth-store', () => ({
  useAuthStore: (selector: (s: Record<string, unknown>) => unknown) =>
    selector({
      setMe: routeTestState.setMeMock,
      signOut: routeTestState.signOutMock,
    }),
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

describe('P2: _authenticated route avoids duplicate signOut when session is already cleared', () => {
  beforeEach(() => {
    routeTestState.effects = []
    routeTestState.hasSessionValue = false
    routeTestState.navigateMock.mockReset()
    routeTestState.signOutMock.mockReset()
    routeTestState.setMeMock.mockReset()
    routeTestState.resetPanelQuerySessionMock.mockClear()
    routeTestState.meQueryResult = {
      data: undefined,
      error: new ApiError('登录已过期', 401),
    }
  })

  afterEach(() => {
    vi.restoreAllMocks()
  })

  it('does not call signOut again on meQuery 401 when session is already absent', async () => {
    const Authenticated = await loadAuthenticatedComponent()

    routeTestState.hasSessionValue = false
    Authenticated()
    for (const effect of routeTestState.effects) effect()

    expect(routeTestState.signOutMock).not.toHaveBeenCalled()
    expect(routeTestState.navigateMock).toHaveBeenCalledWith({ to: '/login' })
  })

  it('calls signOut once on meQuery 401 when a session is still active', async () => {
    const Authenticated = await loadAuthenticatedComponent()

    routeTestState.hasSessionValue = true
    Authenticated()
    for (const effect of routeTestState.effects) effect()

    expect(routeTestState.signOutMock).toHaveBeenCalledTimes(1)
    expect(routeTestState.resetPanelQuerySessionMock).toHaveBeenCalledTimes(1)
    expect(routeTestState.navigateMock).toHaveBeenCalledWith({ to: '/login' })
  })
})
