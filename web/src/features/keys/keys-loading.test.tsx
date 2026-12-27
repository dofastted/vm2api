import type { ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { LS_TOKEN } from '@/lib/session'
import { MobileKeys } from '@/features/mobile/keys-page'
import { KeysPage, type KeysView } from './index'
import { apiKeysQueryOptions } from './queries'

const keysLoadingState = vi.hoisted(() => ({
  role: 'user' as 'admin' | 'user',
  keysLoading: false,
  platforms: ['anthropic'],
  capturedQueries: [] as Array<{
    queryKey: readonly unknown[]
    enabled?: boolean
  }>,
  hooks: null as null | { values: unknown[]; cursor: number },
  buttonClicks: [] as Array<{ label: string; onClick?: () => void }>,
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!keysLoadingState.hooks) return actual.useState(initial as never)
      const idx = keysLoadingState.hooks.cursor++
      if (idx >= keysLoadingState.hooks.values.length) {
        keysLoadingState.hooks.values[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        keysLoadingState.hooks.values[idx],
        (next: unknown) => {
          keysLoadingState.hooks!.values[idx] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(
                  keysLoadingState.hooks!.values[idx]
                )
              : next
        },
      ]
    },
    useEffect: (
      effect: () => void | (() => void),
      deps?: readonly unknown[]
    ) => {
      if (keysLoadingState.hooks) return
      return actual.useEffect(effect, deps)
    },
  }
})

vi.mock('@tanstack/react-router', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-router')>()),
  createFileRoute: () => (options: unknown) => ({ options }),
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
}))

vi.mock('@/components/ui/button', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/button')>()
  const textOf = (node: unknown): string => {
    if (typeof node === 'string' || typeof node === 'number')
      return String(node)
    if (Array.isArray(node)) return node.map(textOf).join('')
    if (node && typeof node === 'object' && 'props' in node) {
      return textOf(
        (node as { props?: { children?: unknown } }).props?.children
      )
    }
    return ''
  }
  return {
    ...actual,
    Button: (props: React.ComponentProps<typeof actual.Button>) => {
      keysLoadingState.buttonClicks.push({
        label: textOf(props.children).trim(),
        onClick: props.onClick as (() => void) | undefined,
      })
      return actual.Button(props)
    },
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: (opts: { queryKey: readonly unknown[]; enabled?: boolean }) => {
      keysLoadingState.capturedQueries.push(opts)
      const key = opts.queryKey
      if (key[0] === 'panel' && key[1] === 'me') {
        return {
          data: { role: keysLoadingState.role, user: 'tenant-1' },
          isLoading: false,
          error: null,
        }
      }
      if (key[0] === 'panel' && key[1] === 'api-keys') {
        return keysLoadingState.keysLoading
          ? { data: undefined, isLoading: true, error: null, refetch: vi.fn() }
          : {
              data: {
                keys: [
                  {
                    id: 'k1',
                    name: 'Tenant Key',
                    status: 'active',
                    scope_summary: {
                      kind: 'new',
                      access_mode: 'scoped',
                      platforms: keysLoadingState.platforms,
                      owner_id: null,
                      pool_ids: [],
                      pools: [],
                      account_count: 1,
                      channel_count: 0,
                      conversion: null,
                    },
                    requests: 4,
                    quota_requests: 10,
                    quota_used: 4,
                    revealable: true,
                  },
                ],
              },
              isLoading: false,
              error: null,
              refetch: vi.fn(),
            }
      }
      if (key[0] === 'panel' && key[1] === 'vms') {
        return {
          data: opts.enabled ? { items: [] } : undefined,
          isSuccess: Boolean(opts.enabled),
          isFetching: false,
          isError: false,
          isPending: !opts.enabled,
        }
      }
      return {
        data: undefined,
        isLoading: false,
        isPending: false,
        isError: false,
        error: null,
      }
    },
  }
})

beforeEach(() => {
  keysLoadingState.role = 'user'
  keysLoadingState.keysLoading = false
  keysLoadingState.capturedQueries = []
  keysLoadingState.hooks = null
  keysLoadingState.buttonClicks = []
})

describe('keys VM list enabled guard (§4.6 ⑤)', () => {
  it('does not enable /api/panel/vms on initial /keys render for tenants or admins', () => {
    const qc = new QueryClient()
    for (const role of ['user', 'admin'] as const) {
      keysLoadingState.role = role
      keysLoadingState.capturedQueries = []
      const html = renderToStaticMarkup(
        <QueryClientProvider client={qc}>
          <KeysPage />
        </QueryClientProvider>
      )
      expect(html).toContain('Tenant Key')
      expect(html).toContain('Anthropic 全部')

      const vmsQuery = keysLoadingState.capturedQueries.find(
        (q) => q.queryKey[0] === 'panel' && q.queryKey[1] === 'vms'
      )
      expect(vmsQuery).toBeDefined()
      expect(vmsQuery?.enabled).toBe(false)
    }
  })

  it('requests nothing beyond the list until the editor is opened', () => {
    const qc = new QueryClient()
    for (const role of ['user', 'admin'] as const) {
      keysLoadingState.role = role
      keysLoadingState.hooks = { values: [], cursor: 0 }
      keysLoadingState.capturedQueries = []
      keysLoadingState.buttonClicks = []
      renderToStaticMarkup(
        <QueryClientProvider client={qc}>
          <KeysPage />
        </QueryClientProvider>
      )
      expect(
        keysLoadingState.capturedQueries
          .filter((query) => query.enabled !== false)
          .map((query) => query.queryKey[1])
      ).toEqual(['api-keys', 'me'])
      const labels = keysLoadingState.buttonClicks.map((b) => b.label)
      expect(labels).toContain('创建密钥')
      expect(labels.includes('创建生图密钥')).toBe(role === 'admin')
      keysLoadingState.buttonClicks
        .find((b) => b.label === '创建密钥')
        ?.onClick?.()
      expect(keysLoadingState.hooks.values[0]).toMatchObject({
        open: true,
        item: null,
        image: false,
      })
    }
  })

  it('shows TableSkeleton while keys list is loading and hides it once loaded', () => {
    const qc = new QueryClient()
    keysLoadingState.keysLoading = true
    const loadingHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <KeysPage />
      </QueryClientProvider>
    )
    expect(loadingHtml).toContain('data-slot="skeleton"')
    expect(loadingHtml).not.toContain('Tenant Key')

    keysLoadingState.keysLoading = false
    const loadedHtml = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <KeysPage />
      </QueryClientProvider>
    )
    expect(loadedHtml).toContain('Tenant Key')
    expect(loadedHtml).not.toContain('data-slot="skeleton"')
  })

  it('says so when a key has no resource left', () => {
    keysLoadingState.platforms = []
    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <KeysPage />
      </QueryClientProvider>
    )
    keysLoadingState.platforms = ['anthropic']
    expect(html).toContain('没有可用资源，请求都会被拒绝')
  })

  it('lists and filters a user key covering both platforms as all resources', () => {
    keysLoadingState.platforms = ['openai', 'anthropic']
    const render = () =>
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <KeysPage />
        </QueryClientProvider>
      )
    for (const role of ['user', 'admin'] as const) {
      keysLoadingState.role = role
      expect(render().includes('OpenAI 全部')).toBe(role === 'admin')
      const values: unknown[] = []
      keysLoadingState.hooks = { values, cursor: 0 }
      render()
      const at = values.indexOf('any')
      for (const filter of ['all', 'scoped']) {
        values[at] = filter
        keysLoadingState.hooks.cursor = 0
        expect(render().includes('Tenant Key')).toBe(
          (filter === 'all') === (role === 'user')
        )
      }
      keysLoadingState.hooks = null
    }
    keysLoadingState.platforms = ['anthropic']
  })
})

describe('keys route loader (§4.4)', () => {
  it('prefetches apiKeysQueryOptions without triggering vmsListQueryOptions', async () => {
    const storage = new Map([[LS_TOKEN, 'panel-token']])
    vi.stubGlobal('localStorage', {
      getItem: (k: string) => storage.get(k) ?? null,
      setItem: (k: string, v: string) => storage.set(k, v),
      removeItem: (k: string) => storage.delete(k),
    })

    const { Route } = await import('@/routes/_authenticated/keys')
    const opts = Route.options as {
      loader?: (ctx: { context: { queryClient: QueryClient } }) => unknown
    }
    expect(opts.loader).toBeTypeOf('function')

    const qc = new QueryClient()
    qc.setQueryData(['panel', 'me'], {
      role: 'user',
      user: 'tenant-1',
      views: ['keys'],
    })
    const ensureSpy = vi
      .spyOn(qc, 'ensureQueryData')
      .mockResolvedValue({} as never)

    await opts.loader!({ context: { queryClient: qc } })
    const keys = ensureSpy.mock.calls.map((c) => c[0].queryKey)
    expect(keys).toContainEqual(apiKeysQueryOptions().queryKey)
    expect(keys).not.toContainEqual(['panel', 'vms'])

    vi.unstubAllGlobals()
  })
})

describe('keys dialogs VM loading placeholders (P2④, slow VM request)', () => {
  it('shows local skeleton instead of raw VM IDs in KeyStatsDialog while VMs are still loading', async () => {
    const { KeyStatsVmDistribution } = await import('./key-stats-dialog')
    const loadingHtml = renderToStaticMarkup(
      <KeyStatsVmDistribution
        vmsLoading={true}
        rows={[
          {
            name: 'vm-raw-id-001',
            requests: 12,
            total_cost: 0.5,
            tokens: 1000,
          },
        ]}
      />
    )
    expect(loadingHtml).toContain('data-slot="skeleton"')
    expect(loadingHtml).toContain('aria-busy="true"')
    expect(loadingHtml).not.toContain('vm-raw-id-001')

    const loadedHtml = renderToStaticMarkup(
      <KeyStatsVmDistribution
        vmsLoading={false}
        rows={[
          {
            name: 'Friendly Slot A',
            requests: 12,
            total_cost: 0.5,
            tokens: 1000,
          },
        ]}
      />
    )
    expect(loadedHtml).toContain('Friendly Slot A')
    expect(loadedHtml).not.toContain('data-slot="skeleton"')
  })
})

describe('keys page with another view', () => {
  it('shows remaining quota in the same direction in both lists', () => {
    for (const view of [undefined, MobileKeys]) {
      const html = renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <KeysPage view={view} />
        </QueryClientProvider>
      )
      expect(html).toContain('剩 6 次')
      expect(html).toContain('aria-valuenow="60"')
      expect(html).toContain('aria-label="Tenant Key 剩余额度"')
    }
  })

  it('hands the same list and row operations to the view, dialogs included', () => {
    keysLoadingState.role = 'admin'
    let seen: KeysView | null = null
    const View = (props: KeysView) => {
      seen = props
      return <p>phone</p>
    }
    keysLoadingState.hooks = { values: [], cursor: 0 }
    const render = () => {
      keysLoadingState.hooks!.cursor = 0
      return renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <KeysPage view={View} />
        </QueryClientProvider>
      )
    }
    expect(render()).toContain('phone')
    const view = seen as unknown as KeysView
    expect(view.isAdmin).toBe(true)
    expect(view.shown.map((item) => item.name)).toEqual(['Tenant Key'])
    // 停用要先确认，不能直接发请求。
    const fetchMock = vi.fn()
    vi.stubGlobal('fetch', fetchMock)
    view.actionsFor(view.shown[0]).onToggle(null)
    render()
    expect(keysLoadingState.hooks.values).toContain('k1')
    expect(fetchMock).not.toHaveBeenCalled()
    vi.unstubAllGlobals()
  })
})
