import { QueryClient } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import {
  clearSession,
  hasSession,
  LS_TOKEN,
  LS_USER,
  onPanelSessionExpired,
  sessionToken,
  setSession,
} from '@/lib/session'
import { meQueryOptions } from '@/features/auth/queries'
import { apiKeysQueryOptions } from '@/features/keys/queries'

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

function jsonResponse(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  })
}

describe('P1: account switch isolates query cache and cancels in-flight prefetches', () => {
  it('cancels A in-flight /keys prefetch on logout and never serves A cached or late data to B', async () => {
    // 1. Account A signs in
    setSession('token-account-a', 'alice')
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false, staleTime: 30_000 } },
    })

    // Seed A's /api/panel/me cache and simulate an in-flight hover prefetch of /keys
    queryClient.setQueryData(['panel', 'me'], {
      user: 'alice',
      role: 'user',
      views: ['keys', 'statistics'],
    })

    const deferred: { resolve?: (res: Response) => void } = {}
    let capturedSignalA: AbortSignal | undefined
    const fetchMock = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      const auth = new Headers(init?.headers).get('Authorization')
      if (
        url.includes('/api/panel/api-keys') &&
        auth === 'Bearer token-account-a'
      ) {
        capturedSignalA = init?.signal ?? undefined
        return new Promise<Response>((resolve, reject) => {
          deferred.resolve = resolve
          init?.signal?.addEventListener('abort', () => {
            reject(new DOMException('Aborted', 'AbortError'))
          })
        })
      }
      if (
        url.includes('/api/panel/api-keys') &&
        auth === 'Bearer token-account-b'
      ) {
        return Promise.resolve(
          jsonResponse({
            keys: [{ id: 'key-b-1', name: 'Account B Secret Key' }],
          })
        )
      }
      if (url.includes('/api/panel/me') && auth === 'Bearer token-account-b') {
        return Promise.resolve(
          jsonResponse({
            user: 'bob',
            role: 'user',
            views: ['keys', 'statistics'],
          })
        )
      }
      return Promise.resolve(jsonResponse({}))
    })
    vi.stubGlobal('fetch', fetchMock)

    // Hover prefetch /keys as A (slow request stays in-flight)
    const { Route: KeysRoute } = await import('@/routes/_authenticated/keys')
    const keysLoader = (
      KeysRoute.options as {
        loader?: (ctx: { context: { queryClient: QueryClient } }) => unknown
      }
    ).loader!
    void keysLoader({ context: { queryClient } })

    // Wait a tick so dynamic import in keys loader triggers the /api/panel/api-keys fetch
    await vi.waitFor(() => {
      expect(
        fetchMock.mock.calls.some(([u]) =>
          String(u).includes('/api/panel/api-keys')
        )
      ).toBe(true)
    })

    // 2. Account A logs out and resets query session
    const { resetPanelQuerySession } = await import('@/lib/query-session')
    clearSession()
    await resetPanelQuerySession(queryClient)

    // A's in-flight request must be aborted immediately
    expect(capturedSignalA?.aborted).toBe(true)

    // Even if A's late response tries to settle after logout, it must not poison cache
    deferred.resolve?.(
      jsonResponse({
        keys: [{ id: 'key-a-1', name: 'Account A Secret Key' }],
      })
    )
    await new Promise((r) => setTimeout(r, 10))
    expect(
      queryClient.getQueryData(apiKeysQueryOptions().queryKey)
    ).toBeUndefined()

    // 3. Account B logs in
    setSession('token-account-b', 'bob')
    await resetPanelQuerySession(queryClient)

    const keysB = await queryClient.fetchQuery(apiKeysQueryOptions())
    expect(keysB.keys).toEqual([
      { id: 'key-b-1', name: 'Account B Secret Key' },
    ])
    expect(JSON.stringify(keysB)).not.toContain('Account A')
    expect(storage.get(LS_TOKEN)).toBe('token-account-b')
    expect(storage.get(LS_USER)).toBe('bob')
  })

  it('evicts already-cached prefetched /keys data when switching from A to B', async () => {
    setSession('token-account-a', 'alice')
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false, staleTime: 30_000 } },
    })

    const fetchMock = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      const auth = new Headers(init?.headers).get('Authorization')
      if (
        url.includes('/api/panel/api-keys') &&
        auth === 'Bearer token-account-a'
      ) {
        return Promise.resolve(
          jsonResponse({ keys: [{ id: 'a1', name: 'Alice Key' }] })
        )
      }
      if (
        url.includes('/api/panel/api-keys') &&
        auth === 'Bearer token-account-b'
      ) {
        return Promise.resolve(
          jsonResponse({ keys: [{ id: 'b1', name: 'Bob Key' }] })
        )
      }
      return Promise.resolve(jsonResponse({}))
    })
    vi.stubGlobal('fetch', fetchMock)

    const dataA = await queryClient.ensureQueryData(apiKeysQueryOptions())
    expect(dataA.keys?.[0]?.name).toBe('Alice Key')

    // Switch account via resetPanelQuerySession
    const { resetPanelQuerySession } = await import('@/lib/query-session')
    clearSession()
    await resetPanelQuerySession(queryClient)
    setSession('token-account-b', 'bob')
    await resetPanelQuerySession(queryClient)

    // Cache must be completely empty for B before fetching
    expect(
      queryClient.getQueryData(apiKeysQueryOptions().queryKey)
    ).toBeUndefined()

    const dataB = await queryClient.ensureQueryData(apiKeysQueryOptions())
    expect(dataB.keys?.[0]?.name).toBe('Bob Key')
  })

  it('aborts pending prefetch and /me on same-tab account switch so no late 401 reaches panelFetch', async () => {
    setSession('token-account-a', 'alice')
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false, staleTime: 30_000 } },
    })

    const expired = vi.fn()
    const unsubscribe = onPanelSessionExpired(expired)
    let prefetchSignal: AbortSignal | undefined
    let meSignal: AbortSignal | undefined
    let resolveLatePrefetch: ((res: Response) => void) | undefined
    let resolveLateMe: ((res: Response) => void) | undefined

    const fetchMock = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      if (url.includes('/api/panel/api-keys')) {
        prefetchSignal = init?.signal ?? undefined
        return new Promise<Response>((resolve, reject) => {
          resolveLatePrefetch = resolve
          init?.signal?.addEventListener('abort', () => {
            reject(new DOMException('Aborted', 'AbortError'))
          })
        })
      }
      if (url.includes('/api/panel/me')) {
        meSignal = init?.signal ?? undefined
        return new Promise<Response>((resolve, reject) => {
          resolveLateMe = resolve
          init?.signal?.addEventListener('abort', () => {
            reject(new DOMException('Aborted', 'AbortError'))
          })
        })
      }
      return Promise.resolve(jsonResponse({}))
    })
    vi.stubGlobal('fetch', fetchMock)

    try {
      const pendingMe = queryClient
        .fetchQuery(meQueryOptions())
        .catch(() => undefined)
      const pendingPrefetch = queryClient
        .fetchQuery(apiKeysQueryOptions())
        .catch(() => undefined)

      await vi.waitFor(() => {
        expect(prefetchSignal).toBeDefined()
        expect(meSignal).toBeDefined()
      })

      // Same-tab account switch: logout A and login B
      const { resetPanelQuerySession } = await import('@/lib/query-session')
      clearSession()
      await resetPanelQuerySession(queryClient)
      setSession('token-account-b', 'bob')
      await resetPanelQuerySession(queryClient)

      // Both in-flight requests were aborted before any 401 response could be processed by panelFetch
      expect(prefetchSignal?.aborted).toBe(true)
      expect(meSignal?.aborted).toBe(true)

      // Late 401 settlement attempts after abort are no-ops and cannot expire B's session
      resolveLatePrefetch?.(
        jsonResponse({ error: { message: 'expired' } }, 401)
      )
      resolveLateMe?.(jsonResponse({ error: { message: 'expired' } }, 401))
      await Promise.all([pendingMe, pendingPrefetch])

      expect(expired).not.toHaveBeenCalled()
      expect(hasSession()).toBe(true)
      expect(sessionToken()).toBe('token-account-b')
    } finally {
      unsubscribe()
    }
  })
})
