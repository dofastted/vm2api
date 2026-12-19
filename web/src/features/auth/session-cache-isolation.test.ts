import { QueryClient } from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { clearSession, LS_TOKEN, LS_USER, setSession } from '@/lib/session'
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
})

type ChannelMessageEvent = { data: unknown }

class MockBroadcastChannelHub {
  private channels = new Map<string, Set<MockBroadcastChannel>>()
  readonly posted: Array<{ channel: string; data: unknown }> = []

  create = (name: string) => new MockBroadcastChannel(this, name)

  register(channel: MockBroadcastChannel) {
    let group = this.channels.get(channel.name)
    if (!group) {
      group = new Set()
      this.channels.set(channel.name, group)
    }
    group.add(channel)
  }

  unregister(channel: MockBroadcastChannel) {
    this.channels.get(channel.name)?.delete(channel)
  }

  broadcast(sender: MockBroadcastChannel, data: unknown) {
    this.posted.push({ channel: sender.name, data })
    const group = this.channels.get(sender.name)
    if (!group) return
    for (const peer of group) {
      if (peer === sender || peer.closed) continue
      peer.onmessage?.({ data } as MessageEvent<unknown>)
    }
  }
}

class MockBroadcastChannel {
  onmessage: ((event: ChannelMessageEvent) => void) | null = null
  closed = false

  constructor(
    private hub: MockBroadcastChannelHub,
    readonly name: string
  ) {
    this.hub.register(this)
  }

  postMessage(data: unknown) {
    if (this.closed) return
    this.hub.broadcast(this, data)
  }

  close() {
    this.closed = true
    this.hub.unregister(this)
  }
}

describe('P1 (Round-2): cross-tab session isolation via BroadcastChannel and storage fallback', () => {
  it('clears tab A cache, aborts tab A in-flight requests, refreshes me, and re-fetches /keys when tab B logs in as another account', async () => {
    const hub = new MockBroadcastChannelHub()
    const sessionMod = await import('@/lib/session')
    const querySessionMod = await import('@/lib/query-session')

    const tabASession = sessionMod.createPanelSessionController({
      createBroadcastChannel: hub.create,
    })
    const tabBSession = sessionMod.createPanelSessionController({
      createBroadcastChannel: hub.create,
    })

    const queryClientA = new QueryClient({
      defaultOptions: { queries: { retry: false, staleTime: 30_000 } },
    })
    const queryClientB = new QueryClient({
      defaultOptions: { queries: { retry: false, staleTime: 30_000 } },
    })

    let tabAUser = 'alice'
    let tabARefreshedTo: string | null = null
    const tabANavigateLogin = vi.fn()

    const stopA = querySessionMod.bindPanelQuerySession({
      session: tabASession,
      queryClient: queryClientA,
      getCurrentUser: () => tabAUser,
      onSyncAuthStore: ({ user, me }) => {
        tabAUser = me?.user ?? user
      },
      onIdentityRefreshed: ({ nextMe, userChanged }) => {
        if (userChanged) tabARefreshedTo = nextMe.user
      },
      onSignedOut: tabANavigateLogin,
    })
    const stopB = querySessionMod.bindPanelQuerySession({
      session: tabBSession,
      queryClient: queryClientB,
    })

    let capturedInFlightSignalA: AbortSignal | undefined
    const keysRequests: Array<{ auth: string | null }> = []

    const fetchMock = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      const auth = new Headers(init?.headers).get('Authorization')
      if (url.includes('/api/panel/api-keys')) {
        keysRequests.push({ auth })
        if (auth === 'Bearer token-account-a') {
          return Promise.resolve(
            jsonResponse({
              keys: [{ id: 'fixture-a', name: 'Fixture-A Secret Key' }],
            })
          )
        }
        if (auth === 'Bearer token-account-b') {
          return Promise.resolve(
            jsonResponse({
              keys: [{ id: 'fixture-b', name: 'Fixture-B Key' }],
            })
          )
        }
      }
      if (url.includes('/api/panel/dashboard')) {
        capturedInFlightSignalA = init?.signal ?? undefined
        return new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener('abort', () => {
            reject(new DOMException('Aborted', 'AbortError'))
          })
        })
      }
      if (url.includes('/api/panel/me')) {
        if (auth === 'Bearer token-account-a') {
          return Promise.resolve(
            jsonResponse({ user: 'alice', role: 'admin', views: ['keys'] })
          )
        }
        if (auth === 'Bearer token-account-b') {
          return Promise.resolve(
            jsonResponse({ user: 'bob', role: 'user', views: ['keys'] })
          )
        }
      }
      return Promise.resolve(jsonResponse({}))
    })
    vi.stubGlobal('fetch', fetchMock)

    try {
      // 1. Tab A signs in as Alice and caches /keys (Fixture-A) + has an in-flight request
      tabASession.setSession('token-account-a', 'alice')
      const cachedKeysA = await queryClientA.ensureQueryData(
        apiKeysQueryOptions()
      )
      expect(cachedKeysA.keys?.[0]?.name).toBe('Fixture-A Secret Key')
      expect(keysRequests).toEqual([{ auth: 'Bearer token-account-a' }])

      const inFlightA = queryClientA
        .fetchQuery({
          queryKey: ['panel', 'dashboard'],
          queryFn: ({ signal }) =>
            import('@/lib/api').then(({ api }) =>
              api('/api/panel/dashboard', { signal })
            ),
        })
        .catch(() => undefined)

      await vi.waitFor(() => {
        expect(capturedInFlightSignalA).toBeDefined()
      })

      // 2. Tab B logs in as Bob (updates shared localStorage + broadcasts over BroadcastChannel)
      hub.posted.length = 0
      tabBSession.setSession('token-account-b', 'bob')

      // Broadcast payload MUST only carry type & epoch — never token or user info
      expect(hub.posted).toHaveLength(1)
      const sent = hub.posted[0]?.data as Record<string, unknown>
      expect(Object.keys(sent).sort()).toEqual(['epoch', 'type'])
      expect(sent.type).toBe('login')
      expect(typeof sent.epoch).toBe('number')
      expect(JSON.stringify(sent)).not.toContain('token-account-b')
      expect(JSON.stringify(sent)).not.toContain('bob')

      // Tab A in-flight request must be aborted and its /keys cache must be cleared
      await vi.waitFor(() => {
        expect(capturedInFlightSignalA?.aborted).toBe(true)
        expect(tabARefreshedTo).toBe('bob')
      })
      await inFlightA

      expect(
        queryClientA.getQueryData(apiKeysQueryOptions().queryKey)
      ).toBeUndefined()
      expect(tabANavigateLogin).not.toHaveBeenCalled()

      // 3. Returning to Tab A and opening /keys MUST issue a fresh request for Bob (no Fixture-A)
      const keysAfterSwitch = await queryClientA.ensureQueryData(
        apiKeysQueryOptions()
      )
      expect(keysAfterSwitch.keys).toEqual([
        { id: 'fixture-b', name: 'Fixture-B Key' },
      ])
      expect(JSON.stringify(keysAfterSwitch)).not.toContain('Fixture-A')
      expect(keysRequests).toEqual([
        { auth: 'Bearer token-account-a' },
        { auth: 'Bearer token-account-b' },
      ])
    } finally {
      stopA()
      stopB()
    }
  })

  it('redirects tab A to login and clears cache when tab B logs out', async () => {
    const hub = new MockBroadcastChannelHub()
    const sessionMod = await import('@/lib/session')
    const querySessionMod = await import('@/lib/query-session')

    const tabASession = sessionMod.createPanelSessionController({
      createBroadcastChannel: hub.create,
    })
    const tabBSession = sessionMod.createPanelSessionController({
      createBroadcastChannel: hub.create,
    })

    const queryClientA = new QueryClient({
      defaultOptions: { queries: { retry: false, staleTime: 30_000 } },
    })
    const tabANavigateLogin = vi.fn()
    const stopA = querySessionMod.bindPanelQuerySession({
      session: tabASession,
      queryClient: queryClientA,
      onSignedOut: tabANavigateLogin,
    })
    const stopB = querySessionMod.bindPanelQuerySession({
      session: tabBSession,
      queryClient: new QueryClient(),
    })

    vi.stubGlobal(
      'fetch',
      vi.fn(() =>
        Promise.resolve(
          jsonResponse({ keys: [{ id: 'a1', name: 'Alice Key' }] })
        )
      )
    )

    try {
      tabASession.setSession('token-account-a', 'alice')
      await queryClientA.ensureQueryData(apiKeysQueryOptions())
      expect(
        queryClientA.getQueryData(apiKeysQueryOptions().queryKey)
      ).toBeDefined()

      hub.posted.length = 0
      tabBSession.clearSession()

      expect(hub.posted).toHaveLength(1)
      const sent = hub.posted[0]?.data as Record<string, unknown>
      expect(Object.keys(sent).sort()).toEqual(['epoch', 'type'])
      expect(sent.type).toBe('logout')

      await vi.waitFor(() => {
        expect(tabANavigateLogin).toHaveBeenCalledTimes(1)
      })
      expect(
        queryClientA.getQueryData(apiKeysQueryOptions().queryKey)
      ).toBeUndefined()
    } finally {
      stopA()
      stopB()
    }
  })

  it('falls back to window storage events when BroadcastChannel is unavailable', async () => {
    const sessionMod = await import('@/lib/session')
    const querySessionMod = await import('@/lib/query-session')

    type StorageListener = (event: {
      key: string | null
      newValue: string | null
    }) => void
    const tabAStorageListeners = new Set<StorageListener>()
    const tabAWindow = {
      addEventListener: (type: string, fn: StorageListener) => {
        if (type === 'storage') tabAStorageListeners.add(fn)
      },
      removeEventListener: (type: string, fn: StorageListener) => {
        if (type === 'storage') tabAStorageListeners.delete(fn)
      },
    }

    // Intercept localStorage writes from Tab B to dispatch a cross-tab storage event to Tab A
    const baseSetItem = localStorage.setItem.bind(localStorage)
    let dispatchingFromTabB = false
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => storage.get(key) ?? null,
      setItem: (key: string, value: string) => {
        baseSetItem(key, value)
        if (dispatchingFromTabB) {
          for (const listener of tabAStorageListeners) {
            listener({ key, newValue: value })
          }
        }
      },
      removeItem: (key: string) => storage.delete(key),
    })

    const tabASession = sessionMod.createPanelSessionController({
      createBroadcastChannel: () => null,
      storageEventTarget: tabAWindow,
    })
    const tabBSession = sessionMod.createPanelSessionController({
      createBroadcastChannel: () => null,
      storageEventTarget: {
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      },
    })

    const queryClientA = new QueryClient({
      defaultOptions: { queries: { retry: false, staleTime: 30_000 } },
    })

    let tabARefreshedTo: string | null = null
    const stopA = querySessionMod.bindPanelQuerySession({
      session: tabASession,
      queryClient: queryClientA,
      getCurrentUser: () => 'alice',
      onIdentityRefreshed: ({ nextMe }) => {
        tabARefreshedTo = nextMe.user
      },
    })
    const stopB = querySessionMod.bindPanelQuerySession({
      session: tabBSession,
      queryClient: new QueryClient(),
    })

    vi.stubGlobal(
      'fetch',
      vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input)
        const auth = new Headers(init?.headers).get('Authorization')
        if (url.includes('/api/panel/api-keys')) {
          return Promise.resolve(
            jsonResponse({
              keys: [
                auth === 'Bearer token-account-b'
                  ? { id: 'b1', name: 'Bob Key' }
                  : { id: 'a1', name: 'Alice Key' },
              ],
            })
          )
        }
        if (url.includes('/api/panel/me')) {
          return Promise.resolve(
            jsonResponse({ user: 'bob', role: 'user', views: ['keys'] })
          )
        }
        return Promise.resolve(jsonResponse({}))
      })
    )

    try {
      tabASession.setSession('token-account-a', 'alice')
      const before = await queryClientA.ensureQueryData(apiKeysQueryOptions())
      expect(before.keys?.[0]?.name).toBe('Alice Key')

      dispatchingFromTabB = true
      tabBSession.setSession('token-account-b', 'bob')
      dispatchingFromTabB = false

      // Sync storage payload must never contain token or user info
      const rawSync = storage.get(sessionMod.LS_SESSION_SYNC)
      expect(rawSync).toBeDefined()
      const parsed = JSON.parse(rawSync!) as Record<string, unknown>
      expect(Object.keys(parsed).sort()).toEqual(['epoch', 'type'])
      expect(rawSync).not.toContain('token-account-b')
      expect(rawSync).not.toContain('bob')

      await vi.waitFor(() => {
        expect(tabARefreshedTo).toBe('bob')
      })
      expect(
        queryClientA.getQueryData(apiKeysQueryOptions().queryKey)
      ).toBeUndefined()

      const after = await queryClientA.ensureQueryData(apiKeysQueryOptions())
      expect(after.keys?.[0]?.name).toBe('Bob Key')
    } finally {
      stopA()
      stopB()
    }
  })
})
