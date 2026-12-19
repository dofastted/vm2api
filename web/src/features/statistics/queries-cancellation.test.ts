import { QueryClient } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { resetPanelQuerySession } from '@/lib/query-session'
import { clearSession, setSession } from '@/lib/session'
import {
  activeSessionsQueryOptions as logsActiveSessionsQueryOptions,
  usageLogsOverviewQueryOptions,
} from '@/features/logs/queries'
import {
  activeSessionsQueryOptions,
  usageOverviewQueryOptions,
} from './queries'

let storage: Map<string, string>

beforeEach(() => {
  storage = new Map()
  vi.stubGlobal('location', { hostname: 'console.example', hash: '' })
  vi.stubGlobal('document', { cookie: '' })
  vi.stubGlobal('localStorage', {
    getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => storage.set(key, value),
    removeItem: (key: string) => storage.delete(key),
  })
})

afterEach(() => {
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

describe('P2: statistics overview & active-sessions queries propagate AbortSignal on session reset', () => {
  it('aborts in-flight overview and active-sessions fetch signals when resetPanelQuerySession runs', async () => {
    setSession('token-stats-a', 'alice')
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })

    let overviewSignal: AbortSignal | undefined
    let activeSessionsSignal: AbortSignal | undefined

    const fetchMock = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (url.includes('/api/panel/usage-logs/overview')) {
        overviewSignal = init?.signal ?? undefined
      } else if (url.includes('/api/panel/usage-logs/active-sessions')) {
        activeSessionsSignal = init?.signal ?? undefined
      }
      return new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener('abort', () => {
          reject(new DOMException('Aborted', 'AbortError'))
        })
      })
    })
    vi.stubGlobal('fetch', fetchMock)

    const overviewPromise = queryClient
      .fetchQuery(usageOverviewQueryOptions('Asia/Shanghai'))
      .catch(() => undefined)
    const activeSessionsPromise = queryClient
      .fetchQuery(activeSessionsQueryOptions(5, 12))
      .catch(() => undefined)

    await vi.waitFor(() => {
      expect(fetchMock).toHaveBeenCalledTimes(2)
    })

    clearSession()
    await resetPanelQuerySession(queryClient)
    await Promise.all([overviewPromise, activeSessionsPromise])

    expect(overviewSignal).toBeDefined()
    expect(overviewSignal?.aborted).toBe(true)
    expect(activeSessionsSignal).toBeDefined()
    expect(activeSessionsSignal?.aborted).toBe(true)
  })

  it('uses independent query keys from logs so switching from /logs does not reuse signal-less cache entries', async () => {
    setSession('token-stats-b', 'alice')
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })

    const statsOverview = usageOverviewQueryOptions('Asia/Shanghai')
    const logsOverview = usageLogsOverviewQueryOptions('Asia/Shanghai', 15_000)
    const statsActive = activeSessionsQueryOptions(5, 12)
    const logsActive = logsActiveSessionsQueryOptions(true, 5000)

    expect(statsOverview.queryKey).not.toEqual(logsOverview.queryKey)
    expect(statsActive.queryKey).not.toEqual(logsActive.queryKey)

    const overviewSignals: Array<AbortSignal | undefined> = []
    const activeSignals: Array<AbortSignal | undefined> = []

    const fetchMock = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (url.includes('/api/panel/usage-logs/overview')) {
        overviewSignals.push(init?.signal ?? undefined)
      } else if (url.includes('/api/panel/usage-logs/active-sessions')) {
        activeSignals.push(init?.signal ?? undefined)
      }
      return new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener('abort', () => {
          reject(new DOMException('Aborted', 'AbortError'))
        })
      })
    })
    vi.stubGlobal('fetch', fetchMock)

    // 1. Start signal-less queries from /logs first
    const logsOverviewP = queryClient
      .fetchQuery(logsOverview)
      .catch(() => undefined)
    const logsActiveP = queryClient
      .fetchQuery(logsActive)
      .catch(() => undefined)

    await vi.waitFor(() => {
      expect(fetchMock).toHaveBeenCalledTimes(2)
    })

    // 2. Switch to /statistics: must NOT reuse the signal-less logs cache entries
    const statsOverviewP = queryClient
      .fetchQuery(statsOverview)
      .catch(() => undefined)
    const statsActiveP = queryClient
      .fetchQuery(statsActive)
      .catch(() => undefined)

    await vi.waitFor(() => {
      expect(fetchMock).toHaveBeenCalledTimes(4)
    })

    clearSession()
    await resetPanelQuerySession(queryClient)
    await Promise.all([statsOverviewP, statsActiveP])
    // Avoid dangling promises in test cleanup
    void logsOverviewP
    void logsActiveP

    const statsOverviewSignal = overviewSignals.find(Boolean)
    const statsActiveSignal = activeSignals.find(Boolean)
    expect(statsOverviewSignal).toBeDefined()
    expect(statsOverviewSignal?.aborted).toBe(true)
    expect(statsActiveSignal).toBeDefined()
    expect(statsActiveSignal?.aborted).toBe(true)
  })
})
