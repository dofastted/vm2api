import type { ReactNode } from 'react'
import {
  QueryClient,
  QueryClientProvider,
  QueryObserver,
  type UseMutationOptions,
  type useMutation as UseMutationFn,
} from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { LS_TOKEN, LS_USER, setSession } from '@/lib/session'
import { KeysPage } from './index'
import { keyDraftOf, type KeyDraft } from './key-payload'
import type { RevealedKey } from './key-reveal-dialog'
import { apiKeysQueryOptions } from './queries'

const harness = vi.hoisted(() => ({
  hooks: null as null | { values: unknown[]; cursor: number },
  toastSuccess: vi.fn(),
  toastWarning: vi.fn(),
  toastError: vi.fn(),
  createDialogProps: null as null | {
    open: boolean
    onSubmit: (draft: KeyDraft) => void
  },
  revealedValue: null as RevealedKey | null,
  mutations: [] as Array<{
    options: UseMutationOptions<unknown, Error, unknown, unknown>
    run: (vars: unknown) => Promise<void>
  }>,
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!harness.hooks) return actual.useState(initial as never)
      const idx = harness.hooks.cursor++
      if (idx >= harness.hooks.values.length) {
        harness.hooks.values[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        harness.hooks.values[idx],
        (next: unknown) => {
          harness.hooks!.values[idx] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(harness.hooks!.values[idx])
              : next
        },
      ]
    },
    useEffect: (
      effect: () => void | (() => void),
      deps?: readonly unknown[]
    ) => {
      if (harness.hooks) return
      return actual.useEffect(effect, deps)
    },
  }
})

vi.mock('sonner', () => ({
  toast: {
    success: harness.toastSuccess,
    warning: harness.toastWarning,
    error: harness.toastError,
  },
}))

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
}))

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: (opts: { queryKey: readonly unknown[] }) => {
      const key = opts.queryKey
      if (key[0] === 'panel' && key[1] === 'me') {
        return {
          data: { role: 'user', user: 'alice', views: ['keys'] },
          isLoading: false,
          error: null,
        }
      }
      if (key[0] === 'panel' && key[1] === 'api-keys') {
        return {
          data: { keys: [] },
          isLoading: false,
          error: null,
          refetch: vi.fn(),
        }
      }
      return {
        data: undefined,
        isLoading: false,
        isPending: false,
        isFetching: false,
        isSuccess: true,
        isError: false,
        error: null,
      }
    },
    useMutation: ((
      options: UseMutationOptions<unknown, Error, unknown, unknown>,
      qc?: QueryClient
    ) => {
      const result = (actual.useMutation as typeof UseMutationFn)(options, qc)
      const run = async (vars: unknown) => {
        try {
          const data = await options.mutationFn?.(vars, {} as never)
          await options.onSuccess?.(data, vars, undefined, {} as never)
          await options.onSettled?.(data, null, vars, undefined, {} as never)
        } catch (err) {
          await options.onError?.(err as Error, vars, undefined, {} as never)
          await options.onSettled?.(
            undefined,
            err as Error,
            vars,
            undefined,
            {} as never
          )
        }
      }
      harness.mutations.push({ options, run })
      return {
        ...result,
        mutate: (vars: unknown) => {
          void run(vars)
        },
      }
    }) as typeof UseMutationFn,
  }
})

vi.mock('./key-limits-dialog', () => ({
  KeyLimitsDialog: (props: {
    open: boolean
    onSubmit: (draft: KeyDraft) => void
  }) => {
    harness.createDialogProps = { open: props.open, onSubmit: props.onSubmit }
    return null
  },
}))

vi.mock('./key-reveal-dialog', () => ({
  KeyRevealDialog: (props: { value: RevealedKey | null }) => {
    harness.revealedValue = props.value
    return null
  },
}))

function installBrowser() {
  const values = new Map<string, string>()
  vi.stubGlobal('location', { hostname: 'console.example', protocol: 'https:' })
  vi.stubGlobal('document', { cookie: '' })
  vi.stubGlobal('localStorage', {
    getItem: (key: string) => values.get(key) ?? null,
    setItem: (key: string, value: string) => values.set(key, value),
    removeItem: (key: string) => values.delete(key),
    clear: () => values.clear(),
  })
  return values
}

/** KeysPage 的第一个 useState：编辑窗口。 */
const CREATING = { seq: 1, open: true, item: null, image: false, name: '' }

function makeDraft(name = 'Prod Key'): KeyDraft {
  return { ...keyDraftOf(), name }
}

describe('P2①: KeysPage create mutation during cross-tab session changes', () => {
  beforeEach(() => {
    harness.hooks = { values: [], cursor: 0 }
    harness.toastSuccess.mockReset()
    harness.toastWarning.mockReset()
    harness.toastError.mockReset()
    harness.createDialogProps = null
    harness.revealedValue = null
    harness.mutations = []
  })

  afterEach(() => {
    vi.unstubAllGlobals()
    vi.restoreAllMocks()
  })

  it('reveals the created key, refreshes list, shows no error, and posts once when same account rotates token', async () => {
    const storage = installBrowser()
    setSession('token-a', 'alice')

    let resolvePost!: (res: Response) => void
    const fetchMock = vi.fn(
      () =>
        new Promise<Response>((resolve) => {
          resolvePost = resolve
        })
    )
    vi.stubGlobal('fetch', fetchMock)

    const qc = new QueryClient()
    const invalidateSpy = vi
      .spyOn(qc, 'invalidateQueries')
      .mockResolvedValue(undefined)

    const renderPage = () => {
      harness.hooks!.cursor = 0
      harness.mutations = []
      renderToStaticMarkup(
        <QueryClientProvider client={qc}>
          <KeysPage />
        </QueryClientProvider>
      )
    }

    renderPage()
    // Open create dialog (index 0 in KeysPage useState is createOpen)
    harness.hooks!.values[0] = CREATING
    // 窗口按需加载，等它加载完再断言。
    await vi.waitFor(() => {
      renderPage()
      expect(harness.createDialogProps?.open).toBe(true)
    })

    // Submit create mutation (0th useMutation in KeysPage is `create`)
    const createMutation = harness.mutations[0]
    expect(createMutation).toBeDefined()
    const inflight = createMutation.run(makeDraft('Prod Key'))

    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))

    // Another tab logs in as the SAME account and rotates localStorage token.
    storage.set(LS_TOKEN, 'token-b')
    storage.set(LS_USER, 'alice')

    resolvePost(
      Response.json({
        ok: true,
        data: { id: 'k-new', name: 'Prod Key', key: 'sk-vm-created-123' },
      })
    )
    await inflight

    renderPage()

    expect(harness.createDialogProps?.open).toBe(false)
    expect(harness.revealedValue).toEqual({
      title: '密钥已创建',
      name: 'Prod Key',
      key: 'sk-vm-created-123',
    })
    expect(harness.toastError).not.toHaveBeenCalled()
    expect(harness.toastWarning).not.toHaveBeenCalled()
    expect(invalidateSpy).toHaveBeenCalledWith({
      queryKey: apiKeysQueryOptions().queryKey,
    })
    expect(fetchMock).toHaveBeenCalledTimes(1)
  })

  it('reveals the created key normally when same account rotates token even if stored username is missing on one side', async () => {
    const storage = installBrowser()
    // Simulate missing stored username on initial tab (e.g. token-only session)
    setSession('token-a')
    storage.delete(LS_USER)

    let resolvePost!: (res: Response) => void
    const fetchMock = vi.fn(
      () =>
        new Promise<Response>((resolve) => {
          resolvePost = resolve
        })
    )
    vi.stubGlobal('fetch', fetchMock)

    const qc = new QueryClient()
    const invalidateSpy = vi
      .spyOn(qc, 'invalidateQueries')
      .mockResolvedValue(undefined)

    const renderPage = () => {
      harness.hooks!.cursor = 0
      harness.mutations = []
      renderToStaticMarkup(
        <QueryClientProvider client={qc}>
          <KeysPage />
        </QueryClientProvider>
      )
    }

    renderPage()
    harness.hooks!.values[0] = CREATING
    // 窗口按需加载，等它加载完再断言。
    await vi.waitFor(() => {
      renderPage()
      expect(harness.createDialogProps?.open).toBe(true)
    })

    const createMutation = harness.mutations[0]
    const inflight = createMutation.run(makeDraft('Alice Key'))

    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1))

    // Another tab re-logs in as the same account and writes both token and username.
    storage.set(LS_TOKEN, 'token-b')
    storage.set(LS_USER, 'alice')

    resolvePost(
      Response.json({
        ok: true,
        data: { id: 'k-alice', name: 'Alice Key', key: 'sk-vm-alice-secret' },
      })
    )
    await inflight

    renderPage()

    expect(harness.createDialogProps?.open).toBe(false)
    expect(harness.revealedValue).toEqual({
      title: '密钥已创建',
      name: 'Alice Key',
      key: 'sk-vm-alice-secret',
    })
    expect(harness.toastWarning).not.toHaveBeenCalled()
    expect(harness.toastError).not.toHaveBeenCalled()
    expect(invalidateSpy).toHaveBeenCalledWith({
      queryKey: apiKeysQueryOptions().queryKey,
    })
    expect(fetchMock).toHaveBeenCalledTimes(1)
  })

  it('posts once and refreshes the key list with the new account token when another tab switches accounts during create', async () => {
    const storage = installBrowser()
    setSession('token-a', 'alice')

    let resolvePost!: (res: Response) => void
    const fetchMock = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      const method = (init?.method || 'GET').toUpperCase()
      const auth = new Headers(init?.headers).get('Authorization')
      if (url.includes('/api/panel/api-keys') && method === 'POST') {
        return new Promise<Response>((resolve) => {
          resolvePost = resolve
        })
      }
      if (
        url.includes('/api/panel/api-keys') &&
        method === 'GET' &&
        auth === 'Bearer token-b'
      ) {
        return Promise.resolve(
          Response.json({
            ok: true,
            data: { keys: [{ id: 'k-bob-1', name: 'Bob Existing Key' }] },
          })
        )
      }
      return Promise.resolve(Response.json({ ok: true, data: { keys: [] } }))
    })
    vi.stubGlobal('fetch', fetchMock)

    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    // Subscribe a real active QueryObserver so KeysPage's invalidateQueries
    // drives an actual refetch without any test-initiated fetchQuery call.
    const observer = new QueryObserver(qc, apiKeysQueryOptions())
    const unsubscribe = observer.subscribe(() => undefined)
    try {
      await vi.waitFor(() =>
        expect(observer.getCurrentResult().isSuccess).toBe(true)
      )
      expect(
        qc
          .getQueryCache()
          .find({ queryKey: apiKeysQueryOptions().queryKey })
          ?.getObserversCount()
      ).toBe(1)

      const renderPage = () => {
        harness.hooks!.cursor = 0
        harness.mutations = []
        renderToStaticMarkup(
          <QueryClientProvider client={qc}>
            <KeysPage />
          </QueryClientProvider>
        )
      }

      renderPage()
      harness.hooks!.values[0] = CREATING
      // 窗口按需加载，等它加载完再断言。
      await vi.waitFor(() => {
        renderPage()
        expect(harness.createDialogProps?.open).toBe(true)
      })

      const createMutation = harness.mutations[0]
      const inflight = createMutation.run(makeDraft('Alice Cross-Tab Key'))

      await vi.waitFor(() =>
        expect(
          fetchMock.mock.calls.filter(
            ([u, init]) =>
              String(u).includes('/api/panel/api-keys') &&
              (init?.method || 'GET').toUpperCase() === 'POST'
          )
        ).toHaveLength(1)
      )

      // Another tab switches to a different account (bob) while POST is in flight.
      storage.set(LS_TOKEN, 'token-b')
      storage.set(LS_USER, 'bob')

      resolvePost(
        Response.json({
          ok: true,
          data: {
            id: 'k-alice-new',
            name: 'Alice Cross-Tab Key',
            key: 'sk-vm-alice-cross',
          },
        })
      )
      await inflight

      // Application's invalidateQueries must drive the refetch with the new token.
      const postCalls = fetchMock.mock.calls.filter(
        ([u, init]) =>
          String(u).includes('/api/panel/api-keys') &&
          (init?.method || 'GET').toUpperCase() === 'POST'
      )
      const getCalls = fetchMock.mock.calls.filter(
        ([u, init]) =>
          String(u).includes('/api/panel/api-keys') &&
          (init?.method || 'GET').toUpperCase() === 'GET'
      )
      const initialGetAuth = new Headers(getCalls[0]?.[1]?.headers).get(
        'Authorization'
      )
      const refreshedGetAuth = new Headers(getCalls[1]?.[1]?.headers).get(
        'Authorization'
      )

      // Independent assertions preserved: single POST & app-driven list refresh with new token.
      expect(postCalls).toHaveLength(1)
      expect(getCalls).toHaveLength(2)
      expect(initialGetAuth).toBe('Bearer token-a')
      expect(refreshedGetAuth).toBe('Bearer token-b')
      expect(observer.getCurrentResult().data?.keys).toEqual([
        { id: 'k-bob-1', name: 'Bob Existing Key' },
      ])
    } finally {
      unsubscribe()
    }
  })
})
