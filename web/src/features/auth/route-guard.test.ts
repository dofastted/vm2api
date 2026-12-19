import { QueryClient } from '@tanstack/react-query'
import { isRedirect } from '@tanstack/react-router'
import type { MeResponse } from '@/types/panel-auth'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError } from '@/lib/api'
import { LS_TOKEN, LS_USER } from '@/lib/session'
import { meQueryOptions } from './queries'
import { guardPanelRoute } from './route-guard'

const toastError = vi.hoisted(() => vi.fn())
vi.mock('sonner', () => ({ toast: { error: toastError } }))

const TENANT: MeResponse = {
  user: 'tenant',
  role: 'user',
  views: ['vm', 'proxies', 'keys', 'billing', 'logs', 'statistics'],
}
const SUPER: MeResponse = {
  user: 'ops',
  role: 'super',
  views: ['overview', 'cluster', 'logs', 'statistics', 'vm'],
}

let storage: Map<string, string>

beforeEach(() => {
  storage = new Map([[LS_TOKEN, 'panel-token']])
  vi.stubGlobal('location', { hostname: 'console.example' })
  vi.stubGlobal('document', { cookie: '' })
  vi.stubGlobal('localStorage', {
    getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => storage.set(key, value),
    removeItem: (key: string) => storage.delete(key),
  })
})

afterEach(() => {
  vi.unstubAllGlobals()
  toastError.mockReset()
})

function client(me?: MeResponse) {
  const queryClient = new QueryClient()
  if (me) queryClient.setQueryData(['panel', 'me'], me)
  return queryClient
}

function guard(queryClient: QueryClient, href: string, preload = false) {
  const pathname = href.split('?')[0]
  return guardPanelRoute({ queryClient, location: { pathname, href }, preload })
}

async function redirectOf(pending: Promise<unknown>) {
  const thrown = await pending.then(
    () => null,
    (error: unknown) => error
  )
  expect(isRedirect(thrown)).toBe(true)
  return (thrown as { options: Record<string, unknown> }).options
}

function meResponse(status: number, body: unknown) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  })
}

describe('panel route guard', () => {
  it('lets a role into its pages and their sub-routes', async () => {
    const queryClient = client(TENANT)
    await expect(guard(queryClient, '/vm')).resolves.toEqual(TENANT)
    await expect(guard(queryClient, '/vm/vm-01?tab=usage')).resolves.toEqual(
      TENANT
    )
    expect(toastError).not.toHaveBeenCalled()
  })

  it('sends a blocked page to the role home with one warning', async () => {
    const options = await redirectOf(guard(client(TENANT), '/users'))
    expect(options).toMatchObject({ to: '/vm', replace: true })
    expect(toastError).toHaveBeenCalledTimes(1)
    expect(toastError).toHaveBeenCalledWith('无权访问该页面', {
      id: 'panel-route-forbidden',
    })
  })

  it('blocks sub-routes of a blocked parent', async () => {
    const options = await redirectOf(guard(client(SUPER), '/settings/about'))
    expect(options).toMatchObject({ to: '/overview' })
  })

  it('stays quiet while preloading a link', async () => {
    const options = await redirectOf(guard(client(TENANT), '/wrap', true))
    expect(options).toMatchObject({ to: '/vm' })
    expect(toastError).not.toHaveBeenCalled()
  })

  it('moves roles without 总览 from the console entry without a warning', async () => {
    const options = await redirectOf(guard(client(TENANT), '/overview'))
    expect(options).toMatchObject({ to: '/vm' })
    expect(toastError).not.toHaveBeenCalled()
    await expect(guard(client(SUPER), '/overview')).resolves.toEqual(SUPER)
  })

  it('holds the page until /api/panel/me answers, then reuses it', async () => {
    let answer: (response: Response) => void = () => undefined
    const fetchMock = vi.fn(
      () =>
        new Promise<Response>((resolve) => {
          answer = resolve
        })
    )
    vi.stubGlobal('fetch', fetchMock)
    const queryClient = client()
    let settled = false
    const pending = guard(queryClient, '/keys').finally(() => {
      settled = true
    })
    await new Promise((resolve) => setTimeout(resolve, 10))
    expect(settled).toBe(false)

    answer(meResponse(200, TENANT))
    await expect(pending).resolves.toEqual(TENANT)
    await expect(guard(queryClient, '/proxies')).resolves.toEqual(TENANT)
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(String(fetchMock.mock.calls[0])).toContain('/api/panel/me')
  })

  it('sends an expired session to sign-in and back afterwards', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => meResponse(401, { error: { message: 'expired' } }))
    )
    const options = await redirectOf(guard(client(), '/keys?page=2'))
    expect(options).toMatchObject({
      to: '/login',
      search: { redirect: '/keys?page=2' },
    })
    expect(storage.has(LS_TOKEN)).toBe(false)
  })

  it('does not open the page when /api/panel/me fails otherwise', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async () => meResponse(502, { error: { message: 'down' } }))
    )
    const thrown = await guard(client(), '/keys').then(
      () => null,
      (error: unknown) => error
    )
    expect(thrown).toBeInstanceOf(ApiError)
    expect((thrown as ApiError).status).toBe(502)
    expect(storage.has(LS_TOKEN)).toBe(true)
  })

  it('caches /api/panel/me for 5 minutes and refetches immediately after removal', async () => {
    expect(meQueryOptions().staleTime).toBe(5 * 60_000)

    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(meResponse(200, TENANT))
      .mockResolvedValueOnce(meResponse(200, SUPER))
    vi.stubGlobal('fetch', fetchMock)

    const queryClient = client()
    await expect(guard(queryClient, '/vm')).resolves.toEqual(TENANT)
    await expect(guard(queryClient, '/keys')).resolves.toEqual(TENANT)
    expect(fetchMock).toHaveBeenCalledTimes(1)

    // Login, logout, and 401 expiry clear `['panel', 'me']` directly so staleTime does not linger.
    queryClient.removeQueries({ queryKey: meQueryOptions().queryKey })
    await expect(guard(queryClient, '/overview')).resolves.toEqual(SUPER)
    expect(fetchMock).toHaveBeenCalledTimes(2)
  })

  it('enters the page directly when same account rotates token while /me is pending and returns 200', async () => {
    storage.set(LS_TOKEN, 'token-a')
    storage.set(LS_USER, 'tenant')

    let resolveMe!: (response: Response) => void
    const fetchMock = vi.fn(
      () =>
        new Promise<Response>((resolve) => {
          resolveMe = resolve
        })
    )
    vi.stubGlobal('fetch', fetchMock)

    const queryClient = client()
    const pending = guard(queryClient, '/keys')

    // Another tab logs in as the same account and rotates the token.
    storage.set(LS_TOKEN, 'token-b')
    storage.set(LS_USER, 'tenant')

    resolveMe(meResponse(200, TENANT))

    await expect(pending).resolves.toEqual(TENANT)
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(storage.get(LS_TOKEN)).toBe('token-b')
  })

  it('revalidates /me once and enters the page when same account rotates token and stale /me returns 401', async () => {
    storage.set(LS_TOKEN, 'token-a')
    storage.set(LS_USER, 'tenant')

    let resolveFirstMe!: (response: Response) => void
    const fetchMock = vi.fn((_input: RequestInfo | URL, init?: RequestInit) => {
      const auth = new Headers(init?.headers).get('Authorization')
      if (auth === 'Bearer token-a') {
        return new Promise<Response>((resolve) => {
          resolveFirstMe = resolve
        })
      }
      if (auth === 'Bearer token-b') {
        return Promise.resolve(meResponse(200, TENANT))
      }
      return Promise.resolve(meResponse(500, {}))
    })
    vi.stubGlobal('fetch', fetchMock)

    const queryClient = client()
    const pending = guard(queryClient, '/keys')

    // Another tab logs in as the same account; old token-a gets 401.
    storage.set(LS_TOKEN, 'token-b')
    storage.set(LS_USER, 'tenant')

    resolveFirstMe(meResponse(401, { error: { message: 'token rotated' } }))

    await expect(pending).resolves.toEqual(TENANT)
    expect(fetchMock).toHaveBeenCalledTimes(2)
    expect(storage.get(LS_TOKEN)).toBe('token-b')
  })

  it('revalidates /me once and enforces the new account ACL when principal switches while /me is pending', async () => {
    storage.set(LS_TOKEN, 'token-a')
    storage.set(LS_USER, 'tenant')

    let resolveFirstMe!: (response: Response) => void
    const fetchMock = vi.fn((_input: RequestInfo | URL, init?: RequestInit) => {
      const auth = new Headers(init?.headers).get('Authorization')
      if (auth === 'Bearer token-a') {
        return new Promise<Response>((resolve) => {
          resolveFirstMe = resolve
        })
      }
      if (auth === 'Bearer token-b') {
        return Promise.resolve(meResponse(200, SUPER))
      }
      return Promise.resolve(meResponse(500, {}))
    })
    vi.stubGlobal('fetch', fetchMock)

    const queryClient = client()
    const pending = guard(queryClient, '/keys')

    // Another tab switches to a different principal (ops/SUPER, who has no /keys view).
    storage.set(LS_TOKEN, 'token-b')
    storage.set(LS_USER, 'ops')

    resolveFirstMe(meResponse(200, TENANT))

    const options = await redirectOf(pending)
    expect(options).toMatchObject({ to: '/overview', replace: true })
    expect(fetchMock).toHaveBeenCalledTimes(2)
  })

  it('redirects to login instead of error state when session clears while /me is pending (200 or 401)', async () => {
    for (const status of [200, 401] as const) {
      storage.set(LS_TOKEN, 'token-a')
      storage.set(LS_USER, 'tenant')

      let resolveMe!: (response: Response) => void
      const fetchMock = vi.fn(
        () =>
          new Promise<Response>((resolve) => {
            resolveMe = resolve
          })
      )
      vi.stubGlobal('fetch', fetchMock)

      const pending = guard(client(), '/keys?page=2')

      // Another tab signs out while /me is in flight.
      storage.delete(LS_TOKEN)
      storage.delete(LS_USER)

      resolveMe(
        status === 200
          ? meResponse(200, TENANT)
          : meResponse(401, { error: { message: 'expired' } })
      )

      const options = await redirectOf(pending)
      expect(options).toMatchObject({
        to: '/login',
        search: { redirect: '/keys?page=2' },
      })
      expect(fetchMock).toHaveBeenCalledTimes(1)
    }
  })

  it('bounds session-change revalidation to a single retry and never loops infinitely', async () => {
    storage.set(LS_TOKEN, 'token-a')
    storage.set(LS_USER, 'tenant')

    const resolvers: Array<(response: Response) => void> = []
    const fetchMock = vi.fn(
      () =>
        new Promise<Response>((resolve) => {
          resolvers.push(resolve)
        })
    )
    vi.stubGlobal('fetch', fetchMock)

    const queryClient = client()
    const pending = guard(queryClient, '/keys')

    await vi.waitFor(() => expect(resolvers.length).toBe(1))
    storage.set(LS_TOKEN, 'token-b')
    resolvers[0](meResponse(401, { error: { message: 'rotated 1' } }))

    await vi.waitFor(() => expect(resolvers.length).toBe(2))
    storage.set(LS_TOKEN, 'token-c')
    resolvers[1](meResponse(401, { error: { message: 'rotated 2' } }))

    const thrown = await pending.then(
      () => null,
      (error: unknown) => error
    )
    expect(thrown).toMatchObject({
      name: 'AbortError',
      message: 'Session changed',
    })
    expect(fetchMock).toHaveBeenCalledTimes(2)
  })

  it('recovers once when in-flight /me is cancelled by query session reset while a valid session remains', async () => {
    storage.set(LS_TOKEN, 'token-a')
    storage.set(LS_USER, 'tenant')

    let callCount = 0
    const fetchMock = vi.fn((_input: RequestInfo | URL, init?: RequestInit) => {
      callCount += 1
      if (callCount === 1) {
        return new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener('abort', () => {
            reject(new DOMException('Aborted', 'AbortError'))
          })
        })
      }
      return Promise.resolve(meResponse(200, TENANT))
    })
    vi.stubGlobal('fetch', fetchMock)

    const queryClient = client()
    const pending = guard(queryClient, '/keys')

    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))
    storage.set(LS_TOKEN, 'token-b')
    await queryClient.cancelQueries({ queryKey: meQueryOptions().queryKey })

    await expect(pending).resolves.toEqual(TENANT)
    expect(fetchMock).toHaveBeenCalledTimes(2)
  })
})
