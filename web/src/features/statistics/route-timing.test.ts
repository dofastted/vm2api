import { QueryClient } from '@tanstack/react-query'
import { createMemoryHistory, createRouter } from '@tanstack/react-router'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { LS_TOKEN, setSession } from '@/lib/session'
import {
  resetStatisticsAreaChartLoaderForTest,
  setStatisticsAreaChartImporterForTest,
} from '@/features/statistics/statistics-area-chart-loader'

vi.mock('sonner', () => ({
  toast: { error: vi.fn(), success: vi.fn(), info: vi.fn(), warning: vi.fn() },
}))

let storage: Map<string, string>

beforeEach(() => {
  storage = new Map()
  const loc = { hostname: 'console.example', hash: '' }
  const win = {
    location: loc,
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    scrollTo: vi.fn(),
  }
  vi.stubGlobal('location', loc)
  vi.stubGlobal('window', win)
  vi.stubGlobal('self', win)
  vi.stubGlobal('document', { cookie: '' })
  vi.stubGlobal('localStorage', {
    getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => storage.set(key, value),
    removeItem: (key: string) => storage.delete(key),
  })
  setSession('token-timing-test', 'alice')
})

afterEach(() => {
  resetStatisticsAreaChartLoaderForTest()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

function jsonResponse(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  })
}

describe('real TanStack Router timing: parent _authenticated beforeLoad vs child statistics loader (P2②)', () => {
  it('waits for parent beforeLoad /api/panel/me before firing statistics API queries (preserving ACL), while warming public chart chunk concurrently', async () => {
    const events: string[] = []
    const meDeferred: { resolve?: (res: Response) => void } = {}

    setStatisticsAreaChartImporterForTest(async () => {
      events.push('chart-chunk-import')
      return { default: (() => null) as never }
    })

    const fetchMock = vi.fn((input: RequestInfo | URL) => {
      const url = String(input)
      if (url.includes('/api/panel/me')) {
        events.push('fetch:me:start')
        return new Promise<Response>((resolve) => {
          meDeferred.resolve = (res) => {
            events.push('fetch:me:resolve')
            resolve(res)
          }
        })
      }
      if (url.includes('/api/panel/usage-logs/overview')) {
        events.push('fetch:overview')
        return Promise.resolve(jsonResponse({ activeSessions: 1 }))
      }
      if (url.includes('/api/panel/usage-logs/active-sessions')) {
        events.push('fetch:active-sessions')
        return Promise.resolve(jsonResponse({ sessions: [] }))
      }
      if (url.includes('/api/panel/statistics/leaderboard')) {
        events.push('fetch:leaderboard')
        return Promise.resolve(jsonResponse({ entries: [] }))
      }
      if (url.includes('/api/panel/statistics')) {
        events.push('fetch:chart')
        return Promise.resolve(jsonResponse({ series: [] }))
      }
      return Promise.resolve(jsonResponse({}))
    })
    vi.stubGlobal('fetch', fetchMock)

    const { routeTree } = await import('@/routeTree.gen')
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const router = createRouter({
      routeTree,
      history: createMemoryHistory({ initialEntries: ['/statistics'] }),
      context: { queryClient },
    })

    const loadPromise = router.load()

    await vi.waitFor(() => {
      expect(events).toContain('fetch:me:start')
    })

    // While /api/panel/me is still in-flight:
    // 1. Public chart chunk preload SHOULD already have started concurrently with me.
    expect(events).toContain('chart-chunk-import')
    // 2. Protected statistics API queries MUST NOT fire before ACL (me) resolves.
    expect(events).not.toContain('fetch:overview')
    expect(events).not.toContain('fetch:active-sessions')
    expect(events).not.toContain('fetch:chart')
    expect(events).not.toContain('fetch:leaderboard')

    meDeferred.resolve?.(
      jsonResponse({
        user: 'alice',
        role: 'admin',
        views: ['overview', 'statistics'],
      })
    )
    await loadPromise

    // After me resolves, child statistics loader fires all 4 API queries in parallel
    await vi.waitFor(() => {
      expect(events).toContain('fetch:overview')
      expect(events).toContain('fetch:active-sessions')
      expect(events).toContain('fetch:chart')
      expect(events).toContain('fetch:leaderboard')
    })

    const meResolveIdx = events.indexOf('fetch:me:resolve')
    expect(events.indexOf('chart-chunk-import')).toBeLessThan(meResolveIdx)
    expect(events.indexOf('fetch:overview')).toBeGreaterThan(meResolveIdx)
    expect(events.indexOf('fetch:chart')).toBeGreaterThan(meResolveIdx)
    expect(storage.get(LS_TOKEN)).toBe('token-timing-test')
  })

  it('redirects and never fires statistics API queries when me.views denies /statistics', async () => {
    const requestedUrls: string[] = []
    const fetchMock = vi.fn((input: RequestInfo | URL) => {
      const url = String(input)
      requestedUrls.push(url)
      if (url.includes('/api/panel/me')) {
        return Promise.resolve(
          jsonResponse({
            user: 'restricted',
            role: 'user',
            views: ['vm'],
          })
        )
      }
      return Promise.resolve(jsonResponse({ items: [] }))
    })
    vi.stubGlobal('fetch', fetchMock)

    const { routeTree } = await import('@/routeTree.gen')
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const router = createRouter({
      routeTree,
      history: createMemoryHistory({ initialEntries: ['/statistics'] }),
      context: { queryClient },
    })

    await router.load()

    expect(router.state.location.pathname).toBe('/vm')
    expect(
      requestedUrls.some(
        (u) =>
          u.includes('/api/panel/usage-logs/overview') ||
          u.includes('/api/panel/statistics')
      )
    ).toBe(false)
  })
})
