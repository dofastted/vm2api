import { QueryClient } from '@tanstack/react-query'
import { isRedirect } from '@tanstack/react-router'
import type { MeResponse } from '@/types/panel-auth'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError } from '@/lib/api'
import { LS_TOKEN, LS_USER, setSession } from '@/lib/session'
import { meQueryOptions, normalizeMe } from './queries'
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
// 从 `/api/panel/me` 取回时按角色归一（lifecycles 跟随 vm）；缓存里预置的保持原样。
const FETCHED_TENANT = normalizeMe(TENANT)
const FETCHED_SUPER = normalizeMe(SUPER)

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

  // P2-4：viewer 没有 `/api/panel/vms/:id`，直达 `/vm/<id>` 在守卫里就退回列表，不发详情请求。
  it('redirects viewer roles from /vm/<id> back to /vm before the detail loads', async () => {
    for (const role of ['gemini_viewer', 'pool_viewer'] as const) {
      const viewer: MeResponse = { user: 'cust', role, views: ['vm', 'logs'] }
      const options = await redirectOf(guard(client(viewer), '/vm/vm-01'))
      expect(options).toMatchObject({ to: '/vm', replace: true })
      await expect(guard(client(viewer), '/vm')).resolves.toEqual(viewer)
    }
  })

  // Round 2 P1-1：路由大小写不敏感，守卫也按规范路径判断，在任何 loader 之前拦下。
  it.each(['gemini_viewer', 'pool_viewer'] as const)(
    '%s is stopped on mixed-case and trailing-slash paths before any loader',
    async (role) => {
      const viewer: MeResponse = { user: 'cust', role, views: ['vm', 'logs'] }
      for (const path of ['/VM/one', '/Vm/One/', '/vm/one/', '//vm//one']) {
        const options = await redirectOf(guard(client(viewer), path))
        expect(options).toMatchObject({ to: '/vm', replace: true })
      }
      for (const path of [
        '/Slot-Lifecycle',
        '/SLOT-LIFECYCLE/',
        '/Gemini-Audit',
        '/gemini-audit/',
        '/Users',
      ]) {
        const options = await redirectOf(guard(client(viewer), path))
        expect(options).toMatchObject({ to: '/vm', replace: true })
      }
      await expect(guard(client(viewer), '/VM')).resolves.toEqual(viewer)
      await expect(guard(client(viewer), '/Logs/')).resolves.toEqual(viewer)
    }
  )

  it('keeps mixed-case paths working for roles allowed there', async () => {
    const admin: MeResponse = {
      user: 'root',
      role: 'admin',
      views: ['overview', 'vm', 'slots', 'gemini-audit'],
    }
    await expect(guard(client(admin), '/VM/one')).resolves.toEqual(admin)
    await expect(guard(client(admin), '/Slot-Lifecycle')).resolves.toEqual(
      admin
    )
    await expect(guard(client(admin), '/Gemini-Audit/')).resolves.toEqual(admin)
    // 规范后等于 /overview 的入口照样不弹「无权访问」。
    const options = await redirectOf(guard(client(TENANT), '/Overview/'))
    expect(options).toMatchObject({ to: '/vm' })
    expect(toastError).not.toHaveBeenCalled()
  })

  // Round 2 P2-1：角色缺失或不认识又没有 views，不能当成「全部放行」。
  it.each([undefined, '', 'guest'])(
    'fails closed for role %j without views',
    async (role) => {
      const me = { user: 'x', role } as unknown as MeResponse
      for (const path of [
        '/slot-lifecycle',
        '/gemini-audit',
        '/users',
        '/settings/about',
        '/overview',
        '/vm',
      ]) {
        const options = await redirectOf(guard(client(me), path))
        expect(options).toMatchObject({ to: '/welcome', replace: true })
      }
      // 不在控制台表里的页面（欢迎页、未知路径）照旧放行，不会循环跳转。
      await expect(guard(client(me), '/welcome')).resolves.toEqual(me)
    }
  )

  it('fails closed for an unknown role fetched from /me without views', async () => {
    const fetchMock = vi.fn(() =>
      Promise.resolve(meResponse(200, { user: 'g', role: 'guest' }))
    )
    vi.stubGlobal('fetch', fetchMock)
    const queryClient = client()
    const options = await redirectOf(guard(queryClient, '/slot-lifecycle'))
    expect(options).toMatchObject({ to: '/welcome' })
    expect(queryClient.getQueryData(meQueryOptions().queryKey)).toEqual({
      user: 'g',
      role: 'guest',
      views: [],
    })
  })

  // Round 3 P2：缺角色或未知角色带显式管理视图，也不能进管理页（守卫在 loader 之前拦下）。
  it.each([undefined, '', 'guest'])(
    'fails closed for role %j even with explicit admin views',
    async (role) => {
      for (const views of [
        ['slots'],
        ['slots', 'gemini-audit'],
        ['/gemini-audit'],
        ['overview', 'vm', 'logs', 'users'],
      ]) {
        const me = { user: 'x', role, views } as unknown as MeResponse
        for (const path of [
          '/slot-lifecycle',
          '/gemini-audit',
          '/Gemini-Audit',
          '/users',
          '/vm',
          '/vm/one',
        ]) {
          const options = await redirectOf(guard(client(me), path))
          expect(options).toMatchObject({ to: '/welcome', replace: true })
        }
      }
    }
  )

  it('fails closed for a role-less /me with admin views fetched from the server', async () => {
    const fetchMock = vi.fn(() =>
      Promise.resolve(
        meResponse(200, { user: 'mock', views: ['slots', 'gemini-audit'] })
      )
    )
    vi.stubGlobal('fetch', fetchMock)
    const queryClient = client()
    const options = await redirectOf(guard(queryClient, '/slot-lifecycle'))
    expect(options).toMatchObject({ to: '/welcome' })
    expect(queryClient.getQueryData(meQueryOptions().queryKey)).toEqual({
      user: 'mock',
      views: [],
    })
    expect(fetchMock).toHaveBeenCalledTimes(1)
  })

  // Round 3 P2：views 里混了 null 等非字符串，`/me` 不能失败，只丢掉非法元素。
  it.each(['gemini_viewer', 'pool_viewer'] as const)(
    '%s with views ["vm",null,"logs"] still opens /vm',
    async (role) => {
      const fetchMock = vi.fn(() =>
        Promise.resolve(
          meResponse(200, { user: 'mock', role, views: ['vm', null, 'logs'] })
        )
      )
      vi.stubGlobal('fetch', fetchMock)
      const queryClient = client()
      await expect(guard(queryClient, '/vm')).resolves.toEqual({
        user: 'mock',
        role,
        views: ['vm', 'logs'],
      })
      const blocked = await redirectOf(guard(queryClient, '/users'))
      expect(blocked).toMatchObject({ to: '/vm' })
    }
  )

  it('an all-invalid explicit view list fails closed, not unrestricted', async () => {
    const fetchMock = vi.fn(() =>
      Promise.resolve(
        meResponse(200, { user: 'root', role: 'admin', views: [null, 7] })
      )
    )
    vi.stubGlobal('fetch', fetchMock)
    const queryClient = client()
    const options = await redirectOf(guard(queryClient, '/users'))
    expect(options).toMatchObject({ to: '/welcome' })
    expect(queryClient.getQueryData(meQueryOptions().queryKey)).toMatchObject({
      views: [],
    })
  })

  // Round 2 P2-2：带前导斜杠的视图 ID 与裸 ID 同样生效。
  it('accepts slashed view IDs for viewers and legacy admins', async () => {
    const viewer = {
      user: 'cust',
      role: 'pool_viewer',
      views: ['/vm', '/logs'],
    } as MeResponse
    await expect(guard(client(viewer), '/vm')).resolves.toEqual(viewer)
    const blocked = await redirectOf(guard(client(viewer), '/users'))
    expect(blocked).toMatchObject({ to: '/vm' })
    const legacy = {
      user: 'root',
      role: 'admin',
      views: ['/overview', '/vm', '/logs'],
    } as MeResponse
    await expect(guard(client(legacy), '/lifecycles')).resolves.toEqual(legacy)
  })

  it('redirects a viewer whose /me omits views off privileged pages', async () => {
    const fetchMock = vi.fn(() =>
      Promise.resolve(meResponse(200, { user: 'pv', role: 'pool_viewer' }))
    )
    vi.stubGlobal('fetch', fetchMock)
    const queryClient = client()
    const options = await redirectOf(guard(queryClient, '/lifecycles/slots'))
    expect(options).toMatchObject({ to: '/vm' })
    expect(queryClient.getQueryData(meQueryOptions().queryKey)).toEqual({
      user: 'pv',
      role: 'pool_viewer',
      views: ['vm', 'logs'],
    })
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
    await expect(pending).resolves.toEqual(FETCHED_TENANT)
    await expect(guard(queryClient, '/proxies')).resolves.toEqual(
      FETCHED_TENANT
    )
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
    await expect(guard(queryClient, '/vm')).resolves.toEqual(FETCHED_TENANT)
    await expect(guard(queryClient, '/keys')).resolves.toEqual(FETCHED_TENANT)
    expect(fetchMock).toHaveBeenCalledTimes(1)

    // Login, logout, and 401 expiry clear `['panel', 'me']` directly so staleTime does not linger.
    queryClient.removeQueries({ queryKey: meQueryOptions().queryKey })
    await expect(guard(queryClient, '/overview')).resolves.toEqual(
      FETCHED_SUPER
    )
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

    await expect(pending).resolves.toEqual(FETCHED_TENANT)
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(storage.get(LS_TOKEN)).toBe('token-b')
  })

  it('redirects to login immediately on 401 even when token rotated in another tab (dev semantics)', async () => {
    setSession('token-a', 'tenant')

    let resolveFirstMe!: (response: Response) => void
    const fetchMock = vi.fn(
      () =>
        new Promise<Response>((resolve) => {
          resolveFirstMe = resolve
        })
    )
    vi.stubGlobal('fetch', fetchMock)

    const queryClient = client()
    const pending = guard(queryClient, '/keys')

    // Another tab logs in and rotates the token; stale /me returns 401.
    storage.set(LS_TOKEN, 'token-b')
    storage.set(LS_USER, 'tenant')

    resolveFirstMe(meResponse(401, { error: { message: 'token rotated' } }))

    const options = await redirectOf(pending)
    expect(options).toMatchObject({
      to: '/login',
      search: { redirect: '/keys' },
    })
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(storage.has(LS_TOKEN)).toBe(false)
  })

  it('redirects to login instead of error state when session clears while /me is pending and returns 401', async () => {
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

    resolveMe(meResponse(401, { error: { message: 'expired' } }))

    const options = await redirectOf(pending)
    expect(options).toMatchObject({
      to: '/login',
      search: { redirect: '/keys?page=2' },
    })
    expect(fetchMock).toHaveBeenCalledTimes(1)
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

    await expect(pending).resolves.toEqual(FETCHED_TENANT)
    expect(fetchMock).toHaveBeenCalledTimes(2)
  })

  it('redirects to login when in-flight /me is cancelled and no session remains', async () => {
    storage.set(LS_TOKEN, 'token-a')
    storage.set(LS_USER, 'tenant')

    const fetchMock = vi.fn((_input: RequestInfo | URL, init?: RequestInit) => {
      return new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener('abort', () => {
          reject(new DOMException('Aborted', 'AbortError'))
        })
      })
    })
    vi.stubGlobal('fetch', fetchMock)

    const queryClient = client()
    const pending = guard(queryClient, '/keys?page=2')

    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))
    storage.delete(LS_TOKEN)
    storage.delete(LS_USER)
    await queryClient.cancelQueries({ queryKey: meQueryOptions().queryKey })

    const options = await redirectOf(pending)
    expect(options).toMatchObject({
      to: '/login',
      search: { redirect: '/keys?page=2' },
    })
    expect(fetchMock).toHaveBeenCalledTimes(1)
  })

  it('bounds CancelledError revalidation to a single retry and never loops infinitely', async () => {
    storage.set(LS_TOKEN, 'token-a')
    storage.set(LS_USER, 'tenant')

    const fetchMock = vi.fn((_input: RequestInfo | URL, init?: RequestInit) => {
      return new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener('abort', () => {
          reject(new DOMException('Aborted', 'AbortError'))
        })
      })
    })
    vi.stubGlobal('fetch', fetchMock)

    const queryClient = client()
    const pending = guard(queryClient, '/keys')

    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))
    await queryClient.cancelQueries({ queryKey: meQueryOptions().queryKey })

    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2))
    await queryClient.cancelQueries({ queryKey: meQueryOptions().queryKey })

    const thrown = await pending.then(
      () => null,
      (error: unknown) => error
    )
    expect(thrown).not.toBeNull()
    expect(isRedirect(thrown)).toBe(false)
    expect(fetchMock).toHaveBeenCalledTimes(2)
  })
})

describe('panel route guard fails closed', () => {
  it('adds lifecycles for roles with vm when /me is fetched', () => {
    expect(FETCHED_TENANT.views).toContain('lifecycles')
    expect(normalizeMe({ user: 'a', role: 'admin' })).toEqual({
      user: 'a',
      role: 'admin',
    })
  })

  it.each([undefined, '', 'guest'])(
    'sends role %j to the welcome page with an empty view list',
    async (role) => {
      const me = {
        user: 'x',
        role,
        views: ['overview', 'users', 'settings'],
      } as unknown as MeResponse
      const options = await redirectOf(guard(client(me), '/users'))
      expect(options).toMatchObject({ to: '/welcome', replace: true })
      expect(toastError).toHaveBeenCalledTimes(1)
    }
  )

  it('lets an unknown role still open pages that need no view', async () => {
    const me = { user: 'x', role: 'guest' } as unknown as MeResponse
    await expect(guard(client(me), '/account')).resolves.toBe(me)
  })

  it('compares case-folded paths so /USERS cannot bypass the table', async () => {
    const options = await redirectOf(guard(client(TENANT), '/USERS'))
    expect(options).toMatchObject({ to: '/vm', replace: true })
  })

  it('does not warn on a case-variant console entry', async () => {
    await redirectOf(guard(client(TENANT), '/Overview/'))
    expect(toastError).not.toHaveBeenCalled()
  })
})
