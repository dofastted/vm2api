import { type ReactElement, type ReactNode } from 'react'
import {
  QueryClient,
  QueryClientProvider,
  QueryObserver,
  type UseMutationOptions,
  environmentManager,
  type useMutation as UseMutationFn,
} from '@tanstack/react-query'
import { renderToReadableStream, renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError, api } from '@/lib/api'
import { TodoPage } from '@/features/mobile/todo-page'
import { MobileVmPage } from '@/features/mobile/vm-page'
import { useCreateExit } from './create-exit-field'
import { VmDetailBody, VmDetailPage } from './detail-page'
import * as proxyTab from './detail-proxy-tab'
import { VmListEmptyState, VmListPage } from './list-page'
import {
  geminiCragSubscriptionQueryOptions,
  officialCcBootstrapQueryOptions,
  vmSeedQueryOptions,
  vmSeedUploadLogQueryOptions,
} from './queries'
import { VmActionMenu } from './vm-action-menu'
import { VmActionsProvider } from './vm-actions-provider'

const recordedQueries = vi.hoisted(
  () =>
    [] as Array<{
      queryKey?: readonly unknown[]
      refetchInterval?: unknown
      enabled?: boolean
      subscribed?: boolean
    }>
)

const detailHarness = vi.hoisted(() => ({
  hooks: null as null | { values: unknown[]; cursor: number },
  confirmDialogs: [] as Array<{
    open: boolean
    title: ReactNode
    desc: ReactNode
    confirmText?: ReactNode
    isLoading?: boolean
    disabled?: boolean
    onOpenChange: (open: boolean) => void
    handleConfirm?: () => void
  }>,
  buttonClicks: [] as Array<{
    label: string
    onClick?: () => void
    disabled?: boolean
  }>,
  navigateSpy: vi.fn(),
  blockers: [] as Array<{
    enableBeforeUnload?: boolean
    shouldBlockFn: (args: {
      current: { pathname: string; search: object }
      next: { pathname: string; search: object }
    }) => boolean
  }>,
  menuItems: [] as Array<{
    label: string
    onSelect?: () => void
    disabled?: boolean
  }>,
  inputs: [] as Array<{
    ariaLabel?: string
    value?: unknown
    onChange?: (e: { target: { value: string } }) => void
  }>,
  mutations: [] as Array<{
    options: UseMutationOptions<unknown, Error, unknown, unknown>
    mutateSpy: ReturnType<typeof vi.fn>
  }>,
  pendingPredicate: null as
    | null
    | ((
        options: UseMutationOptions<unknown, Error, unknown, unknown>
      ) => boolean),
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!detailHarness.hooks) return actual.useState(initial as never)
      const idx = detailHarness.hooks.cursor++
      if (idx >= detailHarness.hooks.values.length) {
        detailHarness.hooks.values[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        detailHarness.hooks.values[idx],
        (next: unknown) => {
          detailHarness.hooks!.values[idx] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(
                  detailHarness.hooks!.values[idx]
                )
              : next
        },
      ]
    },
    useEffect: (
      effect: () => void | (() => void),
      deps?: readonly unknown[]
    ) => {
      if (detailHarness.hooks) return
      return actual.useEffect(effect, deps)
    },
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: ((opts: {
      queryKey?: readonly unknown[]
      refetchInterval?: unknown
    }) => {
      recordedQueries.push(opts)
      return actual.useQuery(opts as never)
    }) as typeof actual.useQuery,
    useMutation: ((
      options: UseMutationOptions<unknown, Error, unknown, unknown>,
      qc?: QueryClient
    ) => {
      const result = (actual.useMutation as typeof UseMutationFn)(options, qc)
      const mutateSpy = vi.fn((vars: unknown) =>
        options.mutationFn ? options.mutationFn(vars, {} as never) : undefined
      )
      detailHarness.mutations.push({ options, mutateSpy })
      if (!detailHarness.hooks) return result
      return {
        ...result,
        isPending: Boolean(detailHarness.pendingPredicate?.(options)),
        mutate: mutateSpy,
      }
    }) as typeof UseMutationFn,
  }
})

vi.mock('@/components/confirm-dialog', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/confirm-dialog')>()
  return {
    ConfirmDialog: (props: (typeof detailHarness.confirmDialogs)[number]) => {
      detailHarness.confirmDialogs.push(props)
      return actual.ConfirmDialog(props as never)
    },
  }
})

vi.mock('@/components/ui/alert-dialog', () => ({
  AlertDialog: ({
    open,
    children,
  }: {
    open?: boolean
    children?: ReactNode
  }) => (open ? <div data-slot='alert-dialog'>{children}</div> : null),
  AlertDialogContent: ({ children }: { children?: ReactNode }) => (
    <div data-slot='alert-dialog-content'>{children}</div>
  ),
  AlertDialogHeader: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  AlertDialogFooter: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  AlertDialogTitle: ({ children }: { children?: ReactNode }) => (
    <h2>{children}</h2>
  ),
  AlertDialogDescription: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  AlertDialogCancel: ({
    children,
    disabled,
  }: {
    children?: ReactNode
    disabled?: boolean
  }) => (
    <button type='button' disabled={disabled}>
      {children}
    </button>
  ),
  AlertDialogAction: ({
    children,
    disabled,
  }: {
    children?: ReactNode
    disabled?: boolean
  }) => (
    <button type='button' disabled={disabled}>
      {children}
    </button>
  ),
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
      detailHarness.buttonClicks.push({
        label: textOf(props.children).trim(),
        onClick: props.onClick as (() => void) | undefined,
        disabled: props.disabled,
      })
      return actual.Button(props)
    },
  }
})

vi.mock('@/components/ui/input', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/input')>()
  return {
    ...actual,
    Input: (props: React.ComponentProps<typeof actual.Input>) => {
      detailHarness.inputs.push({
        ariaLabel: props['aria-label'],
        value: props.value,
        onChange: props.onChange as unknown as
          ((e: { target: { value: string } }) => void) | undefined,
      })
      return actual.Input(props)
    },
  }
})

vi.mock('@/components/ui/dropdown-menu', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/ui/dropdown-menu')>()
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
    DropdownMenu: ({ children }: { children?: ReactNode }) => <>{children}</>,
    DropdownMenuTrigger: ({ children }: { children?: ReactNode }) => (
      <>{children}</>
    ),
    DropdownMenuContent: ({ children }: { children?: ReactNode }) => (
      <div>{children}</div>
    ),
    DropdownMenuItem: (
      props: React.ComponentProps<typeof actual.DropdownMenuItem>
    ) => {
      detailHarness.menuItems.push({
        label: textOf(props.children).trim(),
        onSelect: props.onSelect as unknown as (() => void) | undefined,
        disabled: props.disabled,
      })
      return <div role='menuitem'>{props.children}</div>
    },
    DropdownMenuSeparator: () => <hr />,
  }
})

vi.mock('@/lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/lib/api')>()
  return { ...actual, api: vi.fn() }
})
vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
  useNavigate: () => detailHarness.navigateSpy,
  useParams: () => ({ id: 'vm-01' }),
  useBlocker: (opts: (typeof detailHarness.blockers)[number]) => {
    detailHarness.blockers.push(opts)
  },
}))
vi.mock('@/features/vm/create-vm-dialog', () => ({
  CreateVmDialog: () => null,
  CreateVmBody: () => null,
}))
vi.mock('@/features/vm/use-pool-seat-stream', () => ({
  usePoolSeatStream: () => undefined,
}))
vi.mock('@/features/vm/use-vm-test-chat', () => ({
  useVmTestChat: () => ({}),
}))
vi.mock('@/components/ui/select', () => ({
  Select: ({ children }: { children?: ReactNode }) => <>{children}</>,
  SelectTrigger: ({ children }: { children?: ReactNode }) => (
    <button type='button'>{children}</button>
  ),
  SelectValue: () => null,
  SelectContent: ({ children }: { children?: ReactNode }) => (
    <div>{children}</div>
  ),
  SelectItem: ({ children }: { children?: ReactNode }) => (
    <div role='option'>{children}</div>
  ),
}))

describe('VM today sort wording and query convergence', () => {
  beforeEach(() => {
    recordedQueries.length = 0
  })

  it('offers a retry button when the /vm list fails to load (review suggestion B)', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, retryOnMount: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client
      .getQueryCache()
      .build(client, { queryKey: ['panel', 'vms'] })
      .setState({
        status: 'error',
        error: new Error('upstream 500'),
        fetchStatus: 'idle',
      })
    const html = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmListPage />
      </QueryClientProvider>
    )
    expect(html).toContain('加载失败')
    expect(html).toContain('upstream 500')
    expect(html).toMatch(
      /<button[^>]*>(?:<span[^>]*>)?重试(?:<\/span>)?<\/button>/
    )
  })

  it.each([
    ['桌面列表', <VmListPage />],
    ['手机列表', <MobileVmPage onPlatformChange={vi.fn()} />],
    ['手机待办', <TodoPage />],
    ['详情', <VmDetailPage />],
  ])('%s：后面一次读取失败时保留已有内容', (_, page) => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const vm = { id: 'vm-01', name: 'slot-01' }
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], { items: [vm] })
    client.setQueryData(['panel', 'vm', 'vm-01'], { vm })
    const render = () =>
      renderToStaticMarkup(
        <QueryClientProvider client={client}>{page}</QueryClientProvider>
      )
    const loaded = render()
    for (const queryKey of [
      ['panel', 'vms'],
      ['panel', 'vm', 'vm-01'],
    ]) {
      client
        .getQueryCache()
        .find({ queryKey })!
        .setState({ status: 'error', error: new Error('upstream 502') })
    }
    const failed = render()
    expect(failed).not.toContain('加载失败')
    const notice = failed.match(
      /<div data-slot="alert".*?<\/button><\/div><\/div>/
    )
    expect(notice?.[0]).toContain('数据可能已过期')
    expect(failed.replace(notice![0], '')).toBe(loaded)
  })

  it('names the Shanghai-calendar sort as Beijing time and does not poll /usage for admin', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], {
      items: [
        {
          id: 'vm-01',
          today_tokens: 1500,
          today_input_tokens: 100,
          today_cache_read_tokens: 900,
          today_cache_creation_tokens: 200,
        },
      ],
    })

    const html = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmListPage />
      </QueryClientProvider>
    )

    expect(html).toContain('今日花费 · 北京时间')
    expect(html).not.toContain('>今日花费<')
    expect(html).toContain('全周期总消耗')
    expect(html).not.toContain('7 天窗口费用')
    expect(html).not.toContain('7D 费用')
    expect(client.getQueryCache().find({ queryKey: ['panel', 'usage'] })).toBe(
      undefined
    )
  })

  describe('VM list view restore', () => {
    const pad = (n: number) => String(n).padStart(2, '0')
    const ids = (from: number, to: number) =>
      Array.from({ length: to - from + 1 }, (_, i) => `vm-${pad(from + i)}`)
    const items = Array.from({ length: 50 }, (_, i) => ({
      id: `vm-${pad(i + 1)}`,
      name: `slot-${pad(i + 1)}`,
      platform: i < 25 ? 'openai' : 'anthropic',
      availability_state: i === 2 ? 'unavailable' : ('available' as const),
      ...([9, 26].includes(i) ? { supplier_id: 'vendor-b' } : {}),
    }))
    const blank = {
      mode: 'brief',
      q: '',
      filter: 'all',
      kind: 'all',
      supplierFilter: 'all',
      page: 1,
      sort: 'slot',
      dir: 'asc',
    }
    async function renderSaved(
      saved: Record<string, unknown> | null,
      platform?: 'claude' | 'gpt'
    ) {
      const store = new Map<string, string>()
      if (saved) {
        store.set('kin.vm.list-view-state:alice', JSON.stringify(saved))
      }
      vi.stubGlobal('window', {
        sessionStorage: { getItem: (k: string) => store.get(k) ?? null },
      })
      vi.stubGlobal('localStorage', {
        getItem: (k: string) =>
          k === 'kin_console_user'
            ? 'alice'
            : k === 'kin.vm.detail-mode' && saved?.mode === 'detail'
              ? '1'
              : null,
      })
      detailHarness.inputs.length = 0
      const client = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      })
      client.setQueryData(['panel', 'me'], { role: 'admin' })
      client.setQueryData(['panel', 'vms'], { items })
      const stream = await renderToReadableStream(
        <QueryClientProvider client={client}>
          <VmListPage platform={platform} />
        </QueryClientProvider>
      )
      await stream.allReady
      const html = await new Response(stream).text()
      return {
        html,
        rows: [...html.matchAll(/data-vm-row="(vm-\d+)"/g)].map((m) => m[1]),
        search: detailHarness.inputs.find(
          (input) => input.ariaLabel === '搜索槽位'
        )?.value,
      }
    }
    afterEach(() => vi.unstubAllGlobals())

    it('starts from a blank view when nothing was saved', async () => {
      const view = await renderSaved(null)
      expect(view.search).toBe('')
      expect(view.html).toContain('data-vm-mode="brief"')
      expect(view.rows.slice(0, 4)).toEqual(ids(26, 29))
    })

    it('restores the view the user left with', async () => {
      const savedWith = (patch: Record<string, unknown>) => ({
        ...blank,
        ...patch,
      })
      const search = await renderSaved(savedWith({ q: 'vm-4' }))
      expect(search.search).toBe('vm-4')
      expect(search.rows).toEqual(ids(40, 49))
      expect(
        (await renderSaved(savedWith({ filter: 'unavailable' }))).rows
      ).toEqual(['vm-03'])
      const gpt = savedWith({ kind: 'gpt' })
      expect((await renderSaved(gpt, 'gpt')).rows).toEqual(ids(1, 25))
      expect((await renderSaved(gpt)).rows.slice(0, 3)).toEqual(ids(26, 28))
      expect(
        (await renderSaved(savedWith({ supplierFilter: 'vendor-b' }))).rows
      ).toEqual(['vm-27', 'vm-10'])
      expect((await renderSaved(savedWith({ page: 3 }))).rows).toEqual(
        (await renderSaved(null)).rows
      )
      const newest = await renderSaved(savedWith({ sort: 'slot', dir: 'desc' }))
      expect(newest.rows.slice(0, 4)).toEqual(ids(22, 25).reverse())
      expect(newest.html).toContain('当前降序，切到升序')
    })

    it('详细运维按上次的模式、筛选和排序恢复', async () => {
      const view = await renderSaved(
        {
          ...blank,
          mode: 'detail',
          kind: 'gpt',
          q: 'vm-1',
          tableSort: [{ key: 'name', dir: -1 }],
        },
        'gpt'
      )
      expect(view.html).toContain('data-vm-mode="detail"')
      expect(view.html).toContain('data-vm-table')
      expect(view.search).toBe('vm-1')
      expect(view.rows).toEqual(ids(10, 19).reverse())
      expect(view.html).toContain('账号降序')
      expect(view.html).not.toContain('当前升序，切到降序')
    })

    it('keeps the page usable when what was saved is no longer valid', async () => {
      const view = await renderSaved({
        q: 'vm-4',
        filter: 'gone-with-an-update',
        page: -1,
        sort: 'no-such-sort',
      })
      expect(view.rows).toEqual(ids(40, 49))
      expect(view.html).toContain('当前升序，切到降序')
    })
  })

  it('uses non-polling vms list instead of dashboard polling on VmDetailPage for admin', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], {
      items: [{ id: 'vm-01', name: 'slot-01' }],
    })
    client.setQueryData(['panel', 'vm', 'vm-01'], {
      vm: { id: 'vm-01', name: 'slot-01' },
    })

    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailPage />
      </QueryClientProvider>
    )

    expect(
      client.getQueryCache().find({ queryKey: ['panel', 'dashboard'] })
    ).toBe(undefined)
    const vmsQuery = client.getQueryCache().find({ queryKey: ['panel', 'vms'] })
    expect(vmsQuery).toBeDefined()
    expect(vmsQuery?.observers[0]?.options.refetchInterval).toBeUndefined()
  })

  it('polls VmDetailBody seed tab queries at 4s instead of 2s', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], {
      items: [{ id: 'vm-01', name: 'slot-01' }],
    })
    client.setQueryData(['panel', 'vm', 'vm-01'], {
      vm: { id: 'vm-01', name: 'slot-01' },
    })

    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailBody id='vm-01' tab='seed' onTabChange={() => {}} />
      </QueryClientProvider>
    )

    const findQuery = (key: readonly unknown[]) =>
      recordedQueries.find(
        (q) => JSON.stringify(q.queryKey) === JSON.stringify(key)
      )

    const detailPoll = findQuery(['panel', 'vm', 'vm-01'])?.refetchInterval as (
      query: unknown
    ) => number | false
    expect(
      detailPoll({
        state: {
          fetchStatus: 'idle',
          dataUpdatedAt: Date.now() + 1000,
          errorUpdatedAt: 0,
        },
      })
    ).toBe(4_000)
    expect(
      findQuery(vmSeedQueryOptions('vm-01').queryKey)?.refetchInterval
    ).toBe(4_000)
    expect(
      findQuery(vmSeedUploadLogQueryOptions('vm-01').queryKey)?.refetchInterval
    ).toBe(false)

    recordedQueries.length = 0
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailBody id='vm-01' tab='overview' onTabChange={() => {}} />
      </QueryClientProvider>
    )
    expect(findQuery(['panel', 'vm', 'vm-01'])?.refetchInterval).toBe(false)
    expect(
      findQuery(vmSeedQueryOptions('vm-01').queryKey)?.refetchInterval
    ).toBe(false)
  })

  it('unifies official-cc-bootstrap queryKey under panel/vm/:id/official-cc', () => {
    expect(officialCcBootstrapQueryOptions('vm-01').queryKey).toEqual([
      'panel',
      'vm',
      'vm-01',
      'official-cc',
    ])
  })

  it('keeps default geminiCragSubscriptionQueryOptions queryKey stable and distinguishes sync=true', () => {
    expect(geminiCragSubscriptionQueryOptions().queryKey).toEqual([
      'panel',
      'gemini-environments',
      'crag-subscription',
    ])
    expect(geminiCragSubscriptionQueryOptions(false).queryKey).toEqual([
      'panel',
      'gemini-environments',
      'crag-subscription',
    ])
    expect(geminiCragSubscriptionQueryOptions(true).queryKey).toEqual([
      'panel',
      'gemini-environments',
      'crag-subscription',
      'sync',
    ])
  })

  it('shows the desktop tab for a GPT slot only when the server reports support', () => {
    const renderTabs = (detail: Record<string, unknown>) => {
      const client = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      })
      client.setQueryData(['panel', 'me'], { role: 'admin' })
      client.setQueryData(['panel', 'vms'], {
        items: [{ id: 'vm-01', name: 'slot-01' }],
      })
      client.setQueryData(['panel', 'vm', 'vm-01'], detail)
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmDetailBody id='vm-01' tab='overview' onTabChange={() => {}} />
        </QueryClientProvider>
      )
    }
    const gpt = { id: 'vm-01', name: 'slot-01', platform: 'openai' }

    expect(renderTabs({ vm: gpt, desktop_supported: true })).toContain('桌面')
    expect(renderTabs({ vm: gpt, desktop_supported: false })).not.toContain(
      '桌面'
    )
    expect(renderTabs({ vm: gpt })).not.toContain('桌面')
    expect(
      renderTabs({
        vm: { id: 'vm-01', name: 'slot-01', platform: 'anthropic' },
      })
    ).toContain('桌面')
  })

  it('gates hidden account and desktop tab queries by active tab while keeping unified desktop queryKey', async () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], {
      items: [{ id: 'vm-01', name: 'slot-01', platform: 'anthropic' }],
    })
    client.setQueryData(['panel', 'vm', 'vm-01'], {
      vm: {
        id: 'vm-01',
        name: 'slot-01',
        platform: 'anthropic',
        credential_mode: 'oauth',
        has_token: true,
        has_refresh: true,
      },
    })

    const findQuery = (key: readonly unknown[]) =>
      recordedQueries.find(
        (q) => JSON.stringify(q.queryKey) === JSON.stringify(key)
      )

    recordedQueries.length = 0
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailBody id='vm-01' tab='overview' onTabChange={() => {}} />
      </QueryClientProvider>
    )
    expect(findQuery(['panel', 'vm', 'vm-01', 'official-cc'])).toBeUndefined()
    expect(findQuery(['panel', 'model-policy', 'anthropic'])).toBeUndefined()
    expect(findQuery(['panel', 'vm', 'vm-01', 'desktop'])?.enabled).toBe(false)

    recordedQueries.length = 0
    const account = await renderToReadableStream(
      <QueryClientProvider client={client}>
        <VmDetailBody id='vm-01' tab='account' onTabChange={() => {}} />
      </QueryClientProvider>
    )
    await account.allReady
    await account.cancel()
    expect(findQuery(['panel', 'vm', 'vm-01', 'official-cc'])?.enabled).toBe(
      true
    )
    expect(findQuery(['panel', 'model-policy', 'anthropic'])?.enabled).toBe(
      true
    )
    expect(findQuery(['panel', 'vm', 'vm-01', 'desktop'])?.enabled).toBe(false)

    recordedQueries.length = 0
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailBody id='vm-01' tab='desktop' onTabChange={() => {}} />
      </QueryClientProvider>
    )
    expect(findQuery(['panel', 'vm', 'vm-01', 'desktop'])?.enabled).toBe(true)
    expect(findQuery(['panel', 'vm', 'vm-01', 'official-cc'])).toBeUndefined()
  })

  it('gates /api/panel/proxies in useCreateExit to admin users only', () => {
    function Probe() {
      const exit = useCreateExit('')
      return (
        <span data-proxy={exit.proxyId === null ? 'null' : exit.proxyId}>
          {exit.visible ? 'admin' : 'auto'}
        </span>
      )
    }

    const renderWithRole = (role: string) => {
      recordedQueries.length = 0
      const client = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      })
      client.setQueryData(['panel', 'me'], { role })
      client.setQueryData(['panel', 'proxies'], {
        proxies: [{ id: 'px-1', ok: true, bindable: true, slots: 0 }],
      })
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <Probe />
        </QueryClientProvider>
      )
      return {
        html,
        proxiesQuery: recordedQueries.find(
          (q) =>
            JSON.stringify(q.queryKey) === JSON.stringify(['panel', 'proxies'])
        ),
      }
    }

    const userRes = renderWithRole('user')
    expect(userRes.html).toContain('auto')
    expect(userRes.html).toContain('data-proxy="null"')
    expect(userRes.proxiesQuery?.enabled).toBe(false)

    const adminRes = renderWithRole('admin')
    expect(adminRes.html).toContain('admin')
    expect(adminRes.proxiesQuery?.enabled).toBe(true)
  })

  it('skips duplicate vms query subscription in VmActionsProvider when slots are provided', () => {
    const renderProvider = (withSlots: boolean) => {
      recordedQueries.length = 0
      const client = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      })
      client.setQueryData(['panel', 'me'], { role: 'admin' })
      renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmActionsProvider slots={withSlots ? [{ id: 'vm-01' }] : undefined}>
            <span>ok</span>
          </VmActionsProvider>
        </QueryClientProvider>
      )
      return recordedQueries.find(
        (q) => JSON.stringify(q.queryKey) === JSON.stringify(['panel', 'vms'])
      )
    }

    expect(renderProvider(true)).toMatchObject({
      enabled: false,
      subscribed: false,
    })
    expect(renderProvider(false)).toMatchObject({
      enabled: true,
      subscribed: true,
    })
  })

  it('distinguishes empty VM list from empty filter results with clear-filter action', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], { items: [] })

    const noDataPage = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmListPage />
      </QueryClientProvider>
    )
    expect(noDataPage).toContain('暂无槽位，创建一个开始使用。')
    expect(noDataPage).toContain('>创建<')
    expect(noDataPage).not.toContain('清除筛选')

    const filteredEmpty = renderToStaticMarkup(
      <VmListEmptyState
        hasSlots
        canCreate
        onClearFilters={() => {}}
        onCreate={() => {}}
      />
    )
    expect(filteredEmpty).toContain('没有符合当前筛选的槽位。')
    expect(filteredEmpty).toContain('>清除筛选<')
    expect(filteredEmpty).not.toContain('>创建<')
  })

  it('only posts Gemini disable after confirming the VM menu action', () => {
    const apiMock = vi.mocked(api).mockReset().mockResolvedValue({ ok: true })
    const client = new QueryClient()
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    const vm = {
      id: 'gemini-01',
      name: 'Alpha',
      gemini: { auth_method: 'oauth', auth_state: 'authorized' },
    } as import('@/types/panel-vm').Vm
    detailHarness.hooks = { values: [], cursor: 0 }
    const renderMenu = () => {
      detailHarness.hooks!.cursor = 0
      detailHarness.menuItems.length = 0
      detailHarness.confirmDialogs.length = 0
      renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmActionsProvider slots={[vm]}>
            <VmActionMenu vm={vm} />
          </VmActionsProvider>
        </QueryClientProvider>
      )
    }

    try {
      renderMenu()
      const disable = detailHarness.menuItems.find(
        (item) => item.label === '停用'
      )
      expect(disable?.disabled).toBe(false)
      disable?.onSelect?.()
      renderMenu()
      expect(apiMock).not.toHaveBeenCalled()
      const dialog = detailHarness.confirmDialogs.find((item) => item.open)
      expect(dialog?.title).toContain(vm.name)
      expect(dialog?.confirmText).toBe('停用环境')
      dialog?.handleConfirm?.()
      expect(apiMock).toHaveBeenCalledExactlyOnceWith(
        '/api/panel/gemini/environments/gemini-01/disable',
        { method: 'POST' }
      )
    } finally {
      detailHarness.hooks = null
      client.clear()
    }
  })

  it('keeps the chosen exit on bind failure and resets it after a successful bind', async () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vm', 'vm-01'], {
      vm: { id: 'vm-01', proxy_id: 'px-old' },
    })
    const apiMock = vi.mocked(api)
    apiMock
      .mockReset()
      .mockRejectedValueOnce(new Error('bind failed'))
      .mockResolvedValueOnce({ ok: true })
    detailHarness.hooks = { values: [], cursor: 0 }
    const tab = vi.spyOn(proxyTab, 'VmProxyTab')
    const renderProxy = () => {
      detailHarness.hooks!.cursor = 0
      tab.mockClear()
      renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmDetailBody id='vm-01' tab='proxy' onTabChange={() => {}} />
        </QueryClientProvider>
      )
      return tab.mock.calls[0][0]
    }
    try {
      renderProxy().onBindIdChange('px-new')
      const selected = renderProxy()
      expect(selected.bindId).toBe('px-new')
      await selected.onBind('px-new')
      const retry = renderProxy()
      expect(retry.bindId).toBe('px-new')
      await retry.onBind('px-new')
      expect(apiMock).toHaveBeenCalledTimes(2)
      expect(renderProxy().bindId).toBe('')
    } finally {
      detailHarness.hooks = null
      tab.mockRestore()
      client.clear()
    }
  })

  it('requires typing the slot ID before deleting from VmDetailBody and disables confirm while isLoading', () => {
    const title = '删除 vm-a-01 · slot-01 · vm-01'
    const apiMock = vi.mocked(api)
    apiMock.mockReset()
    apiMock.mockResolvedValue({ ok: true })
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], {
      items: [{ id: 'vm-01', name: 'slot-01' }],
    })
    client.setQueryData(['panel', 'vm', 'vm-01'], {
      vm: {
        id: 'vm-01',
        name: 'slot-01',
        slot_code: 'vm-a-19',
        display_slot_code: 'vm-a-01',
        display_slot_seq: 1,
      },
    })
    detailHarness.hooks = { values: [], cursor: 0 }

    const renderOps = () => {
      detailHarness.hooks!.cursor = 0
      detailHarness.confirmDialogs.length = 0
      detailHarness.buttonClicks.length = 0
      detailHarness.inputs.length = 0
      detailHarness.mutations.length = 0
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmDetailBody id='vm-01' tab='ops' onTabChange={() => {}} />
        </QueryClientProvider>
      )
    }

    try {
      renderOps()
      const deleteTrigger = detailHarness.buttonClicks.find(
        (b) => b.label === '删除此实例'
      )
      expect(deleteTrigger).toBeDefined()
      deleteTrigger?.onClick?.()
      expect(apiMock).not.toHaveBeenCalled()

      renderOps()
      const dialogBeforeId = detailHarness.confirmDialogs.find(
        (d) => d.title === title
      )
      expect(dialogBeforeId?.open).toBe(true)
      expect(dialogBeforeId?.disabled).toBe(true)
      dialogBeforeId?.handleConfirm?.()
      expect(apiMock).not.toHaveBeenCalled()

      const idInput = detailHarness.inputs.find(
        (i) => i.ariaLabel === '确认 ID'
      )
      expect(idInput).toBeDefined()
      idInput?.onChange?.({ target: { value: 'wrong-id' } })
      renderOps()
      expect(
        detailHarness.confirmDialogs.find((d) => d.title === title)?.disabled
      ).toBe(true)

      detailHarness.inputs
        .find((i) => i.ariaLabel === '确认 ID')
        ?.onChange?.({ target: { value: 'vm-01' } })
      renderOps()
      const dialogAfterId = detailHarness.confirmDialogs.find(
        (d) => d.title === title
      )
      expect(dialogAfterId?.confirmText).toBe('删除槽位')
      expect(dialogAfterId?.disabled).toBe(false)
      dialogAfterId?.handleConfirm?.()
      expect(apiMock).toHaveBeenCalledWith('/api/panel/vms/vm-01', {
        method: 'DELETE',
      })

      detailHarness.pendingPredicate = (opts) =>
        String(opts.mutationFn).includes('vmDeletePath')
      apiMock.mockClear()
      const pendingHtml = renderOps()
      const pendingDialog = detailHarness.confirmDialogs.find(
        (d) => d.title === title
      )
      expect(pendingDialog?.isLoading).toBe(true)
      const dialogHtml =
        pendingHtml.split('data-slot="alert-dialog-content"')[1] ?? ''
      expect(dialogHtml).toContain('disabled=""')
      expect(dialogHtml).toContain('删除槽位')
      pendingDialog?.handleConfirm?.()
      expect(apiMock).not.toHaveBeenCalled()
    } finally {
      detailHarness.hooks = null
      detailHarness.pendingPredicate = null
      client.clear()
    }
  })
})

const defaultIsServer = environmentManager.isServer()

async function setupStatefulQueryHarness(opts?: {
  retry?: boolean | number | ((failureCount: number, error: Error) => boolean)
}) {
  vi.resetModules()
  const states: unknown[] = []
  const refs: Array<{ current: unknown }> = []
  const memos: Array<{ value: unknown; deps?: readonly unknown[] }> = []
  const effects: Array<{
    deps?: readonly unknown[]
    cleanup?: (() => void) | void
    fn: () => void | (() => void)
  }> = []
  const stores: Array<{
    sub?: unknown
    unsub?: (() => void) | void
  }> = []
  let cursor = { s: 0, r: 0, m: 0, e: 0, u: 0 }
  let rerenderRequested = false
  const sameDeps = (prev?: readonly unknown[], next?: readonly unknown[]) =>
    !!prev &&
    !!next &&
    prev.length === next.length &&
    prev.every((v, i) => Object.is(v, next[i]))

  const actualReact = await vi.importActual<typeof import('react')>('react')
  const seenQueryOpts: Array<{
    queryKey?: readonly unknown[]
    enabled?: boolean
    subscribed?: boolean
    refetchInterval?: unknown
  }> = []
  let hookImpls: {
    useRef: <T>(v: T) => { current: T }
    useEffect: (
      fn: () => void | (() => void),
      deps?: readonly unknown[]
    ) => void
    useSyncExternalStore: <T>(
      sub: (cb: () => void) => () => void,
      snap: () => T
    ) => T
  } = null!
  const reactHooks = {
    ...actualReact,
    useState: (initial: unknown) => {
      const idx = cursor.s++
      if (idx >= states.length) {
        states[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      const setter = (next: unknown) => {
        const prev = states[idx]
        const resolved =
          typeof next === 'function'
            ? (next as (p: unknown) => unknown)(prev)
            : next
        if (!Object.is(prev, resolved)) {
          states[idx] = resolved
          rerenderRequested = true
        }
      }
      return [states[idx], setter] as const
    },
    useRef: <T,>(initial: T) => {
      const idx = cursor.r++
      if (idx >= refs.length) refs[idx] = { current: initial }
      return refs[idx] as { current: T }
    },
    useMemo: (factory: () => unknown, deps?: readonly unknown[]) => {
      const idx = cursor.m++
      const prev = memos[idx]
      if (prev && sameDeps(prev.deps, deps)) return prev.value
      const value = factory()
      memos[idx] = { value, deps }
      return value
    },
    useCallback: (fn: unknown, deps?: readonly unknown[]) => {
      const idx = cursor.m++
      const prev = memos[idx]
      if (prev && sameDeps(prev.deps, deps)) return prev.value
      memos[idx] = { value: fn, deps }
      return fn
    },
    useEffect: (fn: () => void | (() => void), deps?: readonly unknown[]) => {
      const idx = cursor.e++
      const prev = effects[idx]
      if (!prev || !sameDeps(prev.deps, deps)) {
        effects[idx] = { ...prev, deps, fn }
      }
    },
    useSyncExternalStore: <T,>(
      subscribe: (cb: () => void) => () => void,
      getSnapshot: () => T
    ) => {
      const idx = cursor.u++
      const slot = (stores[idx] ??= {})
      if (slot.sub !== subscribe) {
        slot.unsub?.()
        slot.sub = subscribe
        slot.unsub = subscribe(() => {
          rerenderRequested = true
        })
      }
      return getSnapshot()
    },
    useId: () => ':test-id:',
  }
  hookImpls = reactHooks
  vi.doMock('react', () => reactHooks)

  const actualApi =
    await vi.importActual<typeof import('@/lib/api')>('@/lib/api')
  const apiMock = vi.fn()
  vi.doMock('@/lib/api', () => ({ ...actualApi, api: apiMock }))
  const toastMock = {
    success: vi.fn(),
    error: vi.fn(),
    info: vi.fn(),
    warning: vi.fn(),
  }
  vi.doMock('sonner', () => ({ toast: toastMock }))

  const actualRQ = await vi.importActual<
    typeof import('@tanstack/react-query')
  >('@tanstack/react-query')
  const client = new actualRQ.QueryClient({
    defaultOptions: { queries: { retry: opts?.retry ?? false } },
  })
  vi.doMock('@tanstack/react-query', () => ({
    ...actualRQ,
    useQueryClient: () => client,
    useQuery: ((opts: {
      queryKey?: readonly unknown[]
      enabled?: boolean
      subscribed?: boolean
      refetchInterval?: unknown
    }) => {
      seenQueryOpts.push(opts)
      const defaulted = client.defaultQueryOptions(opts as never)
      const observerRef = hookImpls.useRef<InstanceType<
        typeof actualRQ.QueryObserver<unknown, Error>
      > | null>(null)
      const observer = (observerRef.current ??= new actualRQ.QueryObserver<
        unknown,
        Error
      >(client, defaulted))
      const subscribe = reactHooks.useCallback(
        (cb: () => void) =>
          opts.subscribed === false ? () => {} : observer.subscribe(cb),
        [observer, opts.subscribed === false]
      ) as (cb: () => void) => () => void
      hookImpls.useEffect(() => {
        observer.setOptions(defaulted)
      })
      return hookImpls.useSyncExternalStore(subscribe, () =>
        observer.getOptimisticResult(defaulted)
      )
    }) as typeof actualRQ.useQuery,
    useMutation: ((opts: Record<string, unknown>) => {
      const observerRef = hookImpls.useRef<InstanceType<
        typeof actualRQ.MutationObserver
      > | null>(null)
      const observer = (observerRef.current ??= new actualRQ.MutationObserver(
        client,
        opts as never
      ))
      observer.setOptions(opts as never)
      const subscribe = reactHooks.useCallback(
        (cb: () => void) => observer.subscribe(cb),
        [observer]
      ) as (cb: () => void) => () => void
      const result = hookImpls.useSyncExternalStore(subscribe, () =>
        observer.getCurrentResult()
      )
      return {
        ...result,
        mutate: (vars: unknown) => {
          void observer.mutate(vars as never).catch(() => {})
        },
        mutateAsync: (vars: unknown) => observer.mutate(vars as never),
      }
    }) as unknown as typeof actualRQ.useMutation,
  }))

  const ranEffects = new WeakSet<object>()
  const render = <P,>(component: (props: P) => ReactNode, props: P) => {
    cursor = { s: 0, r: 0, m: 0, e: 0, u: 0 }
    rerenderRequested = false
    const tree = component(props) as ReactElement
    for (const eff of effects) {
      if (!ranEffects.has(eff)) {
        ranEffects.add(eff)
        eff.cleanup?.()
        eff.cleanup = eff.fn()
      }
    }
    return tree
  }

  const unmount = () => {
    for (const slot of stores) slot.unsub?.()
    for (const eff of effects) eff.cleanup?.()
  }

  return {
    client,
    apiMock,
    toastMock,
    seenQueryOpts,
    render,
    isRerenderRequested: () => rerenderRequested,
    unmount,
  }
}

describe('OfficialCcCard cross-tab progress tracking', () => {
  beforeEach(() => vi.dynamicImportSettled())
  afterEach(() => {
    environmentManager.setIsServer(() => defaultIsServer)
    vi.useRealTimers()
    vi.unstubAllGlobals()
    vi.resetModules()
    vi.doUnmock('react')
    vi.doUnmock('@tanstack/react-query')
    vi.doUnmock('sonner')
    vi.doUnmock('@/lib/api')
  })

  async function setupStatefulOfficialCcCard(opts?: {
    retry?: boolean | number | ((failureCount: number, error: Error) => boolean)
  }) {
    vi.useFakeTimers()
    environmentManager.setIsServer(() => false)
    const h = await setupStatefulQueryHarness(opts)
    const { OfficialCcCard } = await import('./official-cc-card')

    let lastProps = { vmId: 'vm-01', enabled: false }
    let lastTree: ReactElement | null = null

    const flush = async (props = lastProps) => {
      lastProps = props
      let guard = 0
      do {
        lastTree = h.render(OfficialCcCard, props)
        await Promise.resolve()
        await Promise.resolve()
      } while (h.isRerenderRequested() && guard++ < 15)
    }

    const advancePoll = async (ms = 2500, props = lastProps) => {
      await vi.advanceTimersByTimeAsync(ms)
      await flush(props)
    }

    const findElements = (
      node: ReactNode,
      pred: (el: ReactElement<Record<string, unknown>>) => boolean
    ): Array<ReactElement<Record<string, unknown>>> => {
      if (!node || typeof node !== 'object') return []
      if (Array.isArray(node)) return node.flatMap((c) => findElements(c, pred))
      const el = node as ReactElement<Record<string, unknown>>
      const out = pred(el) ? [el] : []
      return [...out, ...findElements(el.props?.children as ReactNode, pred)]
    }

    const textOf = (node: ReactNode): string => {
      if (node == null || typeof node === 'boolean') return ''
      if (typeof node === 'string' || typeof node === 'number') {
        return String(node)
      }
      if (Array.isArray(node)) return node.map(textOf).join('')
      if (typeof node === 'object') {
        const el = node as ReactElement<Record<string, unknown>>
        return textOf(el.props?.children as ReactNode)
      }
      return ''
    }

    const latestBootstrapQueryOpts = () =>
      [...h.seenQueryOpts]
        .reverse()
        .find(
          (q) =>
            JSON.stringify(q.queryKey) ===
            JSON.stringify(['panel', 'vm', 'vm-01', 'official-cc'])
        )

    return {
      client: h.client,
      apiMock: h.apiMock,
      toastMock: h.toastMock,
      flush,
      advancePoll,
      findButtons: findElements,
      findElements,
      textOf,
      latestBootstrapQueryOpts,
      getTree: () => lastTree,
      unmount: () => {
        h.unmount()
        h.client.clear()
      },
    }
  }

  it('drives officialCcBootstrapQueryOptions polling across transient 503 retries using a real QueryObserver and timers', async () => {
    vi.useFakeTimers()
    environmentManager.setIsServer(() => false)
    const { api } = await import('@/lib/api')
    const apiMock = vi.mocked(api)
    apiMock.mockReset()
    apiMock
      .mockResolvedValueOnce({ status: { status: 'running', step: 'hello' } })
      .mockRejectedValueOnce(new ApiError('上游超时', 503))
      .mockRejectedValueOnce(new ApiError('上游超时', 503))
      .mockResolvedValueOnce({
        status: { status: 'ok', subscription_type: 'max' },
      })

    const client = new QueryClient({
      defaultOptions: {
        queries: {
          retry: (failureCount, error) =>
            error instanceof ApiError && error.status === 401
              ? false
              : failureCount < 1,
        },
      },
    })
    const observer = new QueryObserver(
      client,
      officialCcBootstrapQueryOptions('vm-01', true)
    )
    const unsub = observer.subscribe(() => {})
    try {
      await vi.advanceTimersByTimeAsync(0)
      expect(apiMock).toHaveBeenCalledTimes(1)
      expect(observer.getCurrentResult().data?.status?.status).toBe('running')

      await vi.advanceTimersByTimeAsync(2500)
      await vi.advanceTimersByTimeAsync(1000)
      expect(apiMock).toHaveBeenCalledTimes(3)
      expect(observer.getCurrentResult().isError).toBe(true)
      expect(observer.getCurrentResult().data?.status?.status).toBe('running')

      await vi.advanceTimersByTimeAsync(2500)
      expect(apiMock).toHaveBeenCalledTimes(4)
      expect(observer.getCurrentResult().isError).toBe(false)
      expect(observer.getCurrentResult().data?.status?.status).toBe('ok')

      await vi.advanceTimersByTimeAsync(5000)
      expect(apiMock).toHaveBeenCalledTimes(4)
    } finally {
      unsub()
      client.clear()
    }
  })

  it('keeps zero requests when account tab is unvisited, and tracks running job across tabs to ok/error then stops polling', async () => {
    const h = await setupStatefulOfficialCcCard()
    try {
      h.apiMock.mockImplementation(async () => ({
        status: { status: 'running', step: 'hello' },
      }))

      await h.flush({ vmId: 'vm-01', enabled: false })
      expect(h.apiMock).not.toHaveBeenCalled()
      expect(h.latestBootstrapQueryOpts()?.enabled).toBe(false)

      await h.flush({ vmId: 'vm-01', enabled: true })
      await h.advancePoll(0, { vmId: 'vm-01', enabled: true })
      expect(h.apiMock).toHaveBeenCalledTimes(1)
      const q = h.client
        .getQueryCache()
        .find({ queryKey: ['panel', 'vm', 'vm-01', 'official-cc'] })
      expect(q).toBeDefined()
      const intervalFn = h.latestBootstrapQueryOpts()?.refetchInterval as (
        query: unknown
      ) => number | false
      expect(intervalFn(q)).toBe(2500)

      await h.flush({ vmId: 'vm-01', enabled: false })
      expect(h.latestBootstrapQueryOpts()?.enabled).toBe(true)
      expect(intervalFn(q)).toBe(2500)

      h.client.setQueryData(['panel', 'vm', 'vm-01'], { vm: { id: 'vm-01' } })
      h.client.setQueryData(['panel', 'dashboard'], { ok: true })
      h.apiMock.mockImplementation(async () => ({
        status: {
          status: 'ok',
          subscription_type: 'max',
          telemetry_official: true,
        },
      }))
      await h.advancePoll(2500, { vmId: 'vm-01', enabled: false })

      expect(h.toastMock.success).toHaveBeenCalledWith(
        '官方初装完成 · max · 遥测已对齐'
      )
      expect(
        h.client.getQueryState(['panel', 'vm', 'vm-01'])?.isInvalidated
      ).toBe(true)
      expect(
        h.client.getQueryState(['panel', 'dashboard'])?.isInvalidated
      ).toBe(true)
      expect(intervalFn(q)).toBe(false)
      expect(h.latestBootstrapQueryOpts()?.enabled).toBe(false)
      await h.advancePoll(5000, { vmId: 'vm-01', enabled: false })
      expect(h.apiMock).toHaveBeenCalledTimes(2)
    } finally {
      h.unmount()
    }
  })

  it('tracks cross-tab running job to error terminal state and stops polling', async () => {
    const h = await setupStatefulOfficialCcCard()
    try {
      h.apiMock.mockResolvedValueOnce({
        status: { status: 'running', step: 'login' },
      })
      await h.flush({ vmId: 'vm-01', enabled: true })
      await h.advancePoll(0, { vmId: 'vm-01', enabled: true })

      await h.flush({ vmId: 'vm-01', enabled: false })
      expect(h.latestBootstrapQueryOpts()?.enabled).toBe(true)

      h.client.setQueryData(['panel', 'vm', 'vm-01'], { vm: { id: 'vm-01' } })
      h.client.setQueryData(['panel', 'dashboard'], { ok: true })
      h.apiMock.mockResolvedValueOnce({
        status: { status: 'error', error: 'timed out' },
      })
      const q = h.client
        .getQueryCache()
        .find({ queryKey: ['panel', 'vm', 'vm-01', 'official-cc'] })
      await h.advancePoll(2500, { vmId: 'vm-01', enabled: false })

      expect(h.toastMock.error).toHaveBeenCalledWith(
        'timed out。首次对话超时，可在本页重新执行一次官方初装。'
      )
      expect(
        h.client.getQueryState(['panel', 'vm', 'vm-01'])?.isInvalidated
      ).toBe(true)
      expect(
        h.client.getQueryState(['panel', 'dashboard'])?.isInvalidated
      ).toBe(true)
      const intervalFn = h.latestBootstrapQueryOpts()?.refetchInterval as (
        query: unknown
      ) => number | false
      expect(intervalFn(q)).toBe(false)
      expect(h.latestBootstrapQueryOpts()?.enabled).toBe(false)
      await h.advancePoll(5000, { vmId: 'vm-01', enabled: false })
      expect(h.apiMock).toHaveBeenCalledTimes(2)
    } finally {
      h.unmount()
    }
  })

  it('continues tracking if user switches tab before POST returns and finishes at ok', async () => {
    const h = await setupStatefulOfficialCcCard()
    try {
      let resolvePost: (v: unknown) => void = () => {}
      const postPromise = new Promise((res) => {
        resolvePost = res
      })
      h.apiMock.mockImplementation(
        async (path: string, init?: { method?: string }) => {
          if (init?.method === 'POST') return postPromise
          if (path.endsWith('/official-cc-bootstrap')) {
            return { status: { status: 'ok', subscription_type: 'pro' } }
          }
          return {}
        }
      )

      await h.flush({ vmId: 'vm-01', enabled: true })
      await h.advancePoll(0, { vmId: 'vm-01', enabled: true })
      expect(h.toastMock.success).not.toHaveBeenCalled()

      const buttons = h.findButtons(
        h.getTree(),
        (el) => typeof el.props?.onClick === 'function'
      )
      const runBtn = buttons[0]
      expect(runBtn).toBeDefined()
      ;(runBtn.props.onClick as () => void)()
      await h.flush({ vmId: 'vm-01', enabled: false })
      expect(h.latestBootstrapQueryOpts()?.enabled).toBe(true)

      h.apiMock.mockImplementation(async (path: string) => {
        if (path.endsWith('/official-cc-bootstrap')) {
          return { status: { status: 'running', step: 'hello' } }
        }
        return {}
      })
      resolvePost({ scheduled: true })
      await h.advancePoll(0, { vmId: 'vm-01', enabled: false })
      expect(h.toastMock.success).toHaveBeenCalledWith(
        '已排入官方初装，正在跟踪进度'
      )
      expect(h.latestBootstrapQueryOpts()?.enabled).toBe(true)

      h.client.setQueryData(['panel', 'vm', 'vm-01'], { vm: { id: 'vm-01' } })
      h.apiMock.mockImplementation(async (path: string) => {
        if (path.endsWith('/official-cc-bootstrap')) {
          return { status: { status: 'ok', subscription_type: 'max' } }
        }
        return {}
      })
      const q = h.client
        .getQueryCache()
        .find({ queryKey: ['panel', 'vm', 'vm-01', 'official-cc'] })
      await h.advancePoll(2500, { vmId: 'vm-01', enabled: false })

      expect(h.toastMock.success).toHaveBeenCalledWith('官方初装完成 · max')
      const callsAfterOk = h.apiMock.mock.calls.length
      const intervalFn = h.latestBootstrapQueryOpts()?.refetchInterval as (
        query: unknown
      ) => number | false
      expect(intervalFn(q)).toBe(false)
      expect(h.latestBootstrapQueryOpts()?.enabled).toBe(false)
      await h.advancePoll(5000, { vmId: 'vm-01', enabled: false })
      expect(h.apiMock).toHaveBeenCalledTimes(callsAfterOk)
    } finally {
      h.unmount()
    }
  })

  it('isolates an in-flight pre-submit GET that resolves after POST while on overview and blocks duplicate submits until first valid status', async () => {
    const h = await setupStatefulOfficialCcCard()
    try {
      let resolveOldGet: (v: unknown) => void = () => {}
      let resolvePost: (v: unknown) => void = () => {}
      let resolveNewGet: (v: unknown) => void = () => {}
      let getCount = 0
      h.apiMock.mockImplementation(
        async (_path: string, init?: { method?: string }) => {
          if (init?.method === 'POST') {
            return new Promise((res) => {
              resolvePost = res
            })
          }
          getCount++
          if (getCount === 1) {
            return new Promise((res) => {
              resolveOldGet = res
            })
          }
          if (getCount === 2) {
            return new Promise((res) => {
              resolveNewGet = res
            })
          }
          return {
            status: { status: 'ok', subscription_type: 'NEW' },
          }
        }
      )

      await h.flush({ vmId: 'vm-01', enabled: true })
      expect(getCount).toBe(1)

      const findRunBtn = () =>
        h.findButtons(
          h.getTree(),
          (el) => typeof el.props?.onClick === 'function'
        )[0]
      const firstRunBtn = findRunBtn()
      expect(firstRunBtn.props.disabled).toBe(false)
      ;(firstRunBtn.props.onClick as () => void)()
      await h.flush({ vmId: 'vm-01', enabled: false })
      expect(findRunBtn().props.disabled).toBe(true)
      // 再次点击应被拦截，不发起第二次 POST
      ;(findRunBtn().props.onClick as () => void)()

      resolvePost({ scheduled: true })
      await h.advancePoll(0, { vmId: 'vm-01', enabled: false })
      expect(getCount).toBe(2)
      expect(findRunBtn().props.disabled).toBe(true)
      expect(h.toastMock.success).toHaveBeenCalledTimes(1)
      expect(h.toastMock.success).toHaveBeenCalledWith(
        '已排入官方初装，正在跟踪进度'
      )

      resolveOldGet({ status: { status: 'ok', subscription_type: 'OLD' } })
      await h.advancePoll(0, { vmId: 'vm-01', enabled: false })
      expect(h.toastMock.success).toHaveBeenCalledTimes(1)
      expect(h.latestBootstrapQueryOpts()?.enabled).toBe(true)
      expect(findRunBtn().props.disabled).toBe(true)

      h.client.setQueryData(['panel', 'vm', 'vm-01'], { vm: { id: 'vm-01' } })
      h.client.setQueryData(['panel', 'dashboard'], { ok: true })
      resolveNewGet({ status: { status: 'running', step: 'hello' } })
      await h.advancePoll(0, { vmId: 'vm-01', enabled: false })
      expect(h.toastMock.success).toHaveBeenCalledTimes(1)

      await h.advancePoll(2500, { vmId: 'vm-01', enabled: false })
      expect(h.toastMock.success).toHaveBeenCalledTimes(2)
      expect(h.toastMock.success).toHaveBeenLastCalledWith('官方初装完成 · NEW')
      expect(h.toastMock.success).not.toHaveBeenCalledWith('官方初装完成 · OLD')
      expect(h.latestBootstrapQueryOpts()?.enabled).toBe(false)
      expect(findRunBtn().props.disabled).toBe(false)

      const callsAtStop = h.apiMock.mock.calls.length
      await h.advancePoll(5000, { vmId: 'vm-01', enabled: false })
      expect(h.apiMock).toHaveBeenCalledTimes(callsAtStop)
      expect(
        h.apiMock.mock.calls.filter(
          ([, init]) =>
            (init as { method?: string } | undefined)?.method === 'POST'
        )
      ).toHaveLength(1)
    } finally {
      h.unmount()
    }
  })

  it.each([
    {
      name: 'ok',
      terminal: {
        status: { status: 'ok', subscription_type: 'max' },
      },
      assertToast: (toastMock: { success: ReturnType<typeof vi.fn> }) =>
        expect(toastMock.success).toHaveBeenCalledWith('官方初装完成 · max'),
    },
    {
      name: 'error',
      terminal: {
        status: { status: 'error', error: 'timed out' },
      },
      assertToast: (toastMock: { error: ReturnType<typeof vi.fn> }) =>
        expect(toastMock.error).toHaveBeenCalledWith(
          'timed out。首次对话超时，可在本页重新执行一次官方初装。'
        ),
    },
  ])(
    'keeps polling across transient HTTP 503 retries during running and settles on $name',
    async ({ terminal, assertToast }) => {
      const h = await setupStatefulOfficialCcCard({
        retry: (failureCount, error) =>
          error instanceof ApiError && error.status === 401
            ? false
            : failureCount < 1,
      })
      try {
        const { ApiError: RealApiError } = await import('@/lib/api')
        h.apiMock
          .mockResolvedValueOnce({
            status: { status: 'running', step: 'hello' },
          })
          .mockRejectedValueOnce(new RealApiError('服务暂不可用', 503))
          .mockRejectedValueOnce(new RealApiError('服务暂不可用', 503))
          .mockResolvedValueOnce(terminal)

        await h.flush({ vmId: 'vm-01', enabled: true })
        await h.advancePoll(0, { vmId: 'vm-01', enabled: true })
        await h.flush({ vmId: 'vm-01', enabled: false })
        expect(h.latestBootstrapQueryOpts()?.enabled).toBe(true)

        await h.advancePoll(2500, { vmId: 'vm-01', enabled: false })
        await h.advancePoll(1000, { vmId: 'vm-01', enabled: false })
        expect(h.apiMock).toHaveBeenCalledTimes(3)
        expect(h.latestBootstrapQueryOpts()?.enabled).toBe(true)
        const buttons = h.findButtons(
          h.getTree(),
          (el) => typeof el.props?.onClick === 'function'
        )
        expect(buttons[0].props.disabled).toBe(true)
        expect(buttons[1].props.disabled).toBe(false)
        expect(h.textOf(buttons[1])).toBe('刷新进度')
        expect(h.textOf(h.getTree())).toContain('状态读取失败')
        expect(h.toastMock.error).not.toHaveBeenCalled()

        h.client.setQueryData(['panel', 'vm', 'vm-01'], { vm: { id: 'vm-01' } })
        h.client.setQueryData(['panel', 'dashboard'], { ok: true })
        await h.advancePoll(2500, { vmId: 'vm-01', enabled: false })
        expect(h.apiMock).toHaveBeenCalledTimes(4)
        assertToast(h.toastMock)
        expect(h.textOf(h.getTree())).not.toContain('状态读取失败')
        expect(
          h.client.getQueryState(['panel', 'vm', 'vm-01'])?.isInvalidated
        ).toBe(true)
        expect(
          h.client.getQueryState(['panel', 'dashboard'])?.isInvalidated
        ).toBe(true)
        expect(h.latestBootstrapQueryOpts()?.enabled).toBe(false)

        await h.advancePoll(5000, { vmId: 'vm-01', enabled: false })
        expect(h.apiMock).toHaveBeenCalledTimes(4)
      } finally {
        h.unmount()
      }
    }
  )

  it('registers zero cache observers in VmActionsProvider when slots are provided and one when omitted', async () => {
    const mountWithSlots = async (
      slots?: Array<{ id: string; name?: string }>
    ) => {
      const h = await setupStatefulQueryHarness()
      h.client.setQueryData(['panel', 'me'], { role: 'admin' })
      h.client.setQueryData(['panel', 'vms'], {
        items: [{ id: 'vm-cache', name: 'from-cache' }],
      })
      const { VmActionsProvider } = await import('./vm-actions-provider')
      const findDialog = (
        node: ReactNode
      ): ReactElement<{ vm: { id: string; name?: string } | null }> | null => {
        if (!node || typeof node !== 'object') return null
        if (Array.isArray(node)) {
          for (const c of node) {
            const hit = findDialog(c)
            if (hit) return hit
          }
          return null
        }
        const el = node as ReactElement<{
          children?: ReactNode
          vm?: { id: string; name?: string } | null
        }>
        if (el.props?.vm) return el as never
        return findDialog(el.props?.children)
      }
      try {
        let tree = h.render(VmActionsProvider, { slots, children: null })
        const ctxEl = tree as ReactElement<{
          value: { openTest: (vm: { id: string }) => void }
        }>
        ctxEl.props.value.openTest({ id: 'vm-external' })
        tree = h.render(VmActionsProvider, { slots, children: null })
        const observers =
          h.client
            .getQueryCache()
            .find({ queryKey: ['panel', 'vms'] })
            ?.getObserversCount() ?? 0
        return {
          observers,
          dialogVm: findDialog(tree)?.props.vm ?? null,
        }
      } finally {
        h.unmount()
      }
    }

    const withExternal = await mountWithSlots([
      { id: 'vm-external', name: 'from-prop' },
    ])
    expect(withExternal.observers).toBe(0)
    expect(withExternal.dialogVm).toEqual({
      id: 'vm-external',
      name: 'from-prop',
    })

    const withoutExternal = await mountWithSlots(undefined)
    expect(withoutExternal.observers).toBe(1)
  })

  it('reveals the create buttons when an exit selection changes the form height', async () => {
    const h = await setupStatefulQueryHarness()
    h.client.setQueryData(['panel', 'me'], { role: 'admin' })
    h.client.setQueryData(['panel', 'proxies'], { proxies: [{ id: 'px-1' }] })
    h.client.setQueryData(['panel', 'vms', 'create-options'], {
      vm: { default_runtime: 'docker' },
      kvm: { available: false },
    })
    const { CreateVmBody } =
      await vi.importActual<typeof import('./create-vm-dialog')>(
        './create-vm-dialog'
      )
    const props = { onDone: vi.fn() }
    const body = { scrollTop: 12, scrollHeight: 870 }
    try {
      const tree = h.render(CreateVmBody, props) as ReactElement<{
        ref?: { current: unknown }
        children: [
          unknown,
          ReactElement<{ draft: { exit: { setValue: (id: string) => void } } }>,
        ]
      }>
      if (tree.props.ref) tree.props.ref.current = { parentElement: body }
      h.render(CreateVmBody, props)
      expect(body.scrollTop).toBe(12)
      tree.props.children[1].props.draft.exit.setValue('px-1')
      h.render(CreateVmBody, props)
      expect(body.scrollTop).toBe(body.scrollHeight)
      body.scrollTop = 24
      h.render(CreateVmBody, props)
      expect(body.scrollTop).toBe(24)
    } finally {
      h.unmount()
    }
  })

  it('keeps exit.visible false and proxyId null without proxy_id in non-admin create submission', async () => {
    const h = await setupStatefulQueryHarness()
    h.client.setQueryData(['panel', 'me'], { role: 'user' })
    h.client.setQueryData(['panel', 'proxies'], {
      proxies: [{ id: 'px-1', ok: true, bindable: true, slots: 0 }],
    })
    h.client.setQueryData(['panel', 'vms', 'create-options'], {
      vm: { default_runtime: 'docker' },
      kvm: { available: false },
    })
    h.apiMock.mockResolvedValue({ id: 'vm-new' })

    const { useCreateVmDraft } = await import('./create-vm-form')
    let latestDraft: ReturnType<typeof useCreateVmDraft> = null!
    function DraftProbe() {
      latestDraft = useCreateVmDraft({})
      return null
    }

    try {
      h.render(DraftProbe, {})
      expect(latestDraft.exit.visible).toBe(false)
      expect(latestDraft.exit.proxyId).toBeNull()

      latestDraft.exit.setValue('px-1')
      h.render(DraftProbe, {})
      expect(latestDraft.exit.visible).toBe(false)
      expect(latestDraft.exit.proxyId).toBeNull()

      latestDraft.create.mutate()
      await new Promise((r) => setTimeout(r, 0))
      const createCall = h.apiMock.mock.calls.find(
        ([path]) => path === '/api/panel/vms/create'
      )
      expect(createCall).toBeDefined()
      const body = JSON.parse(
        String((createCall?.[1] as { body?: string })?.body || '{}')
      )
      expect(body.proxy_id).toBeUndefined()
    } finally {
      h.unmount()
    }
  })

  it('offers the new slot from the created toast without navigating on its own', async () => {
    const h = await setupStatefulQueryHarness()
    h.client.setQueryData(['panel', 'me'], { role: 'admin' })
    h.client.setQueryData(['panel', 'proxies'], {
      proxies: [
        { id: 'px-external', kind: 'socks5', enabled: true, status: 'ok' },
      ],
    })
    h.client.setQueryData(['panel', 'vms', 'create-options'], {
      vm: { default_runtime: 'docker' },
      kvm: { available: false },
    })
    const { useCreateVmDraft } = await import('./create-vm-form')
    let latestDraft: ReturnType<typeof useCreateVmDraft> = null!
    function DraftProbe() {
      latestDraft = useCreateVmDraft({})
      return null
    }
    const createdToastAction = async () => {
      h.toastMock.success.mockClear()
      detailHarness.navigateSpy.mockClear()
      latestDraft.create.mutate()
      await vi.waitFor(() =>
        expect(h.toastMock.success).toHaveBeenCalledTimes(1)
      )
      expect(detailHarness.navigateSpy).not.toHaveBeenCalled()
      return h.toastMock.success.mock.calls[0][1]?.action
    }

    try {
      h.apiMock.mockResolvedValue({ id: 'vm-new' })
      h.render(DraftProbe, {})
      expect(h.toastMock.success.mock.calls).toHaveLength(0)
      const action = await createdToastAction()
      expect(h.toastMock.success.mock.calls[0][0]).toBe('已创建 vm-new')
      action!.onClick()
      expect(detailHarness.navigateSpy).toHaveBeenLastCalledWith({
        to: '/vm/$id',
        params: { id: 'vm-new' },
      })
    } finally {
      h.unmount()
    }
  })

  it('keeps the shortcut on the created-but-failed-to-start warning', async () => {
    const h = await setupStatefulQueryHarness()
    h.client.setQueryData(['panel', 'me'], { role: 'admin' })
    h.client.setQueryData(['panel', 'proxies'], {
      proxies: [
        { id: 'px-external', kind: 'socks5', enabled: true, status: 'ok' },
      ],
    })
    h.client.setQueryData(['panel', 'vms', 'create-options'], {
      vm: { default_runtime: 'docker' },
      kvm: { available: false },
    })
    h.apiMock.mockResolvedValue({ id: 'vm-new', start_error: '开机超时' })
    const { useCreateVmDraft } = await import('./create-vm-form')
    let latestDraft: ReturnType<typeof useCreateVmDraft> = null!
    function DraftProbe() {
      latestDraft = useCreateVmDraft({})
      return null
    }
    try {
      h.render(DraftProbe, {})
      latestDraft.create.mutate()
      await vi.waitFor(() => expect(h.toastMock.warning).toHaveBeenCalled())
      const [message, options] = h.toastMock.warning.mock.calls[0]
      expect(message).toBe('已创建 vm-new，开机失败：开机超时')
      expect(h.toastMock.success).not.toHaveBeenCalled()
      options.action.onClick()
      expect(detailHarness.navigateSpy).toHaveBeenLastCalledWith({
        to: '/vm/$id',
        params: { id: 'vm-new' },
      })
    } finally {
      h.unmount()
    }
  })
})

function findByText(
  node: ReactNode,
  label: string
): ReactElement<{ onClick: () => void }> {
  const walk = (n: ReactNode): ReactElement<{ onClick: () => void }> | null => {
    if (Array.isArray(n)) {
      for (const child of n) {
        const hit = walk(child)
        if (hit) return hit
      }
      return null
    }
    if (!n || typeof n !== 'object' || !('props' in n)) return null
    const el = n as ReactElement<{ onClick: () => void; children?: ReactNode }>
    return el.props.children === label && 'onClick' in el.props
      ? el
      : walk(el.props.children)
  }
  const hit = walk(node)
  if (!hit) throw new Error(`没有找到按钮：${label}`)
  return hit
}

type AnyElement = ReactElement<Record<string, unknown>>

function findAll(
  node: ReactNode,
  match: (el: AnyElement) => boolean
): AnyElement[] {
  if (Array.isArray(node)) return node.flatMap((child) => findAll(child, match))
  if (!node || typeof node !== 'object' || !('props' in node)) return []
  const el = node as AnyElement
  const rest = findAll(el.props.children as ReactNode, match)
  return match(el) ? [el, ...rest] : rest
}

function stubBrowser(options: { mobile?: boolean } = {}) {
  const keydown = new Set<(event: unknown) => void>()
  const local = new Map<string, string>()
  const session = new Map<string, string>()
  const store = (map: Map<string, string>) => ({
    getItem: (key: string) => map.get(key) ?? null,
    setItem: (key: string, value: string) => void map.set(key, value),
    removeItem: (key: string) => void map.delete(key),
  })
  const overlay = { open: false }
  const scrollTo = vi.fn()
  vi.stubGlobal('localStorage', store(local))
  vi.stubGlobal('window', {
    scrollY: 0,
    scrollTo,
    sessionStorage: store(session),
    addEventListener: () => undefined,
    removeEventListener: () => undefined,
    matchMedia: () => ({
      matches: options.mobile ?? false,
      addEventListener: () => undefined,
      removeEventListener: () => undefined,
    }),
  })
  vi.stubGlobal('document', {
    title: '',
    activeElement: null,
    querySelector: () => (overlay.open ? {} : null),
    addEventListener: (type: string, fn: (event: unknown) => void) => {
      if (type === 'keydown') keydown.add(fn)
    },
    removeEventListener: (_: string, fn: (event: unknown) => void) =>
      void keydown.delete(fn),
  })
  return {
    local,
    session,
    overlay,
    scrollTo,
    press: (key: string, target: unknown = null) => {
      const preventDefault = vi.fn()
      for (const fn of keydown) fn({ key, target, preventDefault })
      return preventDefault.mock.calls.length > 0
    },
  }
}

describe('列表页的两种模式、平台和抽屉', () => {
  afterEach(() => {
    vi.unstubAllGlobals()
    vi.resetModules()
    vi.doUnmock('react')
    vi.doUnmock('@tanstack/react-query')
    vi.doUnmock('sonner')
    vi.doUnmock('@/lib/api')
  })

  type Slot = import('@/types/panel-vm').Vm
  type Props = Record<string, unknown>
  const items: Slot[] = [
    { id: 'c-1', name: 'alpha', platform: 'anthropic' },
    { id: 'g-1', name: 'alpha-gpt', platform: 'openai' },
    { id: 'g-2', name: 'beta-gpt', platform: 'openai' },
    { id: 'g-3', name: 'alpha-off', platform: 'openai' },
  ].map((vm) => ({
    ...vm,
    has_token: true,
    supplier_id: 'vendor-a',
    availability_state: vm.id === 'g-3' ? 'unavailable' : 'available',
  }))

  async function mountList(options: {
    role?: string
    platform?: 'claude' | 'gpt' | 'gemini'
    mobile?: boolean
  }) {
    const browser = stubBrowser(options)
    const h = await setupStatefulQueryHarness()
    h.apiMock.mockResolvedValue({})
    h.client.setQueryData(['panel', 'me'], { role: options.role ?? 'admin' })
    h.client.setQueryData(['panel', 'vms'], { items })
    h.client.setQueryData(['panel', 'proxies'], { proxies: [] })
    const { VmListPage } = await import('./list-page')
    const onPlatformChange = vi.fn()
    let platform = options.platform
    let tree: ReactNode = null
    const draw = () => {
      let guard = 0
      do tree = h.render(VmListPage, { platform, onPlatformChange })
      while (h.isRerenderRequested() && guard++ < 10)
    }
    const find = (match: (props: Props) => boolean): Props | null => {
      const walk = (node: ReactNode): Props | null => {
        if (!node || typeof node !== 'object') return null
        if (Array.isArray(node)) {
          for (const child of node) {
            const hit = walk(child)
            if (hit) return hit
          }
          return null
        }
        const { props } = node as ReactElement<Props>
        if (!props) return null
        return match(props) ? props : walk(props.children as ReactNode)
      }
      return walk(tree)
    }
    const get = (match: (props: Props) => boolean): Props => {
      const hit = find(match)
      if (!hit) throw new Error('页面里没有这个组件')
      return hit
    }
    const list = () => get((p) => 'groups' in p && 'onOpen' in p)
    const table = () => find((p) => 'onSortChange' in p)
    const act = (run: () => void) => {
      run()
      draw()
    }
    draw()
    return {
      browser,
      onPlatformChange,
      act,
      find,
      get,
      table,
      list,
      search: () => get((p) => p['aria-label'] === '搜索槽位'),
      mode: () => get((p) => 'data-vm-mode' in p)['data-vm-mode'],
      tabs: () => get((p) => 'showGoogle' in p && 'onChange' in p),
      drawer: () => find((p) => 'order' in p && 'onClose' in p),
      ids: () =>
        table()
          ? (table()!.vms as Slot[]).map((vm) => vm.id)
          : (list().groups as { vms: Slot[] }[]).flatMap((group) =>
              group.vms.map((vm) => vm.id)
            ),
      open: (next: typeof platform) => {
        platform = next
        draw()
      },
      unmount: h.unmount,
    }
  }

  type Selection = {
    selectedIds: Set<string>
    onToggle: (id: string) => void
  }
  const call = (fn: unknown, ...args: unknown[]) =>
    (fn as (...args: unknown[]) => void)(...args)

  it.each(['简明', '详细', '方格', '树', '手机'])(
    '%s 刷新时只更新状态和用量，增删槽保留其余顺序',
    async (view) => {
      const phone = view === '手机'
      const browser = stubBrowser({ mobile: phone })
      browser.local.set('kin.vm.pin-attention', '1')
      if (view === '详细' || view === '树')
        browser.local.set('kin.vm.detail-mode', '1')
      if (view === '方格' || view === '树')
        browser.local.set('kin.vm.tree', '{"theme":"tree"}')
      const h = await setupStatefulQueryHarness()
      if (phone)
        vi.doMock('@/lib/phone-view', () => ({ usePhoneView: () => true }))
      h.apiMock.mockResolvedValue({})
      h.client.setQueryData(['panel', 'me'], { role: 'user' })
      const { VmListPage } = await import('./list-page')
      const { MobileVmPage } = await import('../mobile/vm-page')
      const slot = (n: number): Slot => ({
        id: `vm-${n}`,
        slot_seq: n,
        has_token: true,
        today_cost: n,
      })
      const draw = (items: Slot[]) => {
        h.client.setQueryData(['panel', 'vms'], { items })
        const page = h.render(phone ? MobileVmPage : VmListPage, {
          onPlatformChange: vi.fn(),
        })
        type Group = { vms: Slot[] }
        const { vms, groups, tree } = findAll(
          page,
          ({ props }) =>
            ('onMove' in props && 'tree' in props) ||
            ('onOpen' in props && ('groups' in props || 'vms' in props))
        )[0].props as {
          vms?: Slot[]
          groups?: Group[]
          tree?: { groups: Group[] }[]
        }
        if (vms) return vms
        return (groups ?? tree!.flatMap((branch) => branch.groups)).flatMap(
          (g) => g.vms
        )
      }
      try {
        for (const [i, state] of [
          {},
          {
            availability_state: 'unavailable',
            schedule_manual: true,
            schedule_state: 'off',
          },
          { restricted: true },
          {},
        ].entries()) {
          const updated = { ...slot(4), ...state, today_cost: 10 + i } as Slot
          const rows = draw([slot(10), updated, slot(2)])
          expect(rows.map((vm) => vm.id)).toEqual(['vm-2', 'vm-4', 'vm-10'])
          expect(rows[1]).toMatchObject(updated)
        }
        expect(draw([slot(10), slot(3), slot(2)]).map((vm) => vm.id)).toEqual([
          'vm-2',
          'vm-3',
          'vm-10',
        ])
      } finally {
        if (phone) vi.doUnmock('@/lib/phone-view')
        h.unmount()
      }
    }
  )

  it('今日花费随轮询更新，只有手动刷新完成或切换排序才重排', async () => {
    const browser = stubBrowser()
    browser.session.set(
      'kin.vm.list-view-state',
      '{"sort":"today","dir":"desc"}'
    )
    const h = await setupStatefulQueryHarness()
    h.apiMock.mockResolvedValue({})
    h.client.setQueryData(['panel', 'me'], { role: 'user' })
    const { VmListPage } = await import('./list-page')
    const update = (fleetRefresh: boolean) =>
      h.client
        .getMutationCache()
        .build(h.client, {
          meta: { fleetRefresh },
          mutationFn: async () => undefined,
        })
        .execute(undefined)
    let changeSort: unknown
    const draw = (cost: number) => {
      h.client.setQueryData(['panel', 'vms'], {
        items: [
          { id: 'vm-1', today_cost: cost },
          { id: 'vm-2', today_cost: 2 },
        ],
      })
      const page = h.render(VmListPage, {})
      changeSort = findAll(
        page,
        (el) => el.props.value === 'today' && 'onValueChange' in el.props
      )[0]?.props.onValueChange
      const groups = findAll(page, (el) => 'groups' in el.props)[0].props
        .groups as { vms: Slot[] }[]
      return groups.flatMap((g) => g.vms.map((vm) => vm.today_cost))
    }
    try {
      expect(draw(1)).toEqual([2, 1])
      expect(draw(3)).toEqual([2, 3])
      await update(false)
      expect(draw(3)).toEqual([2, 3])
      await update(true)
      expect(draw(3)).toEqual([3, 2])
      expect(draw(1)).toEqual([1, 2])
      await update(true)
      expect(draw(1)).toEqual([2, 1])
      call(changeSort, 'slot')
      expect(draw(1)).toEqual([1, 2])
    } finally {
      h.unmount()
    }
  })

  it('按 V 换模式：搜索、状态、供应商和已勾选的都还在，从顶部看起', async () => {
    const page = await mountList({ platform: 'gpt' })
    try {
      expect(page.mode()).toBe('brief')
      page.act(() =>
        call(page.search().onChange, { target: { value: 'alpha' } })
      )
      page.act(() =>
        call(page.get((p) => 'onPlatform' in p).onFilter, 'unavailable')
      )
      page.act(() =>
        call(page.get((p) => 'forceShow' in p).onChange, 'vendor-a')
      )
      page.act(() =>
        call(
          page.get(
            (p) => Array.isArray(p.children) && p.children.includes('批量操作')
          ).onClick
        )
      )
      page.act(() => (page.list().selection as Selection).onToggle('g-3'))
      expect(page.ids()).toEqual(['g-3'])

      page.act(() => expect(page.browser.press('v')).toBe(true))
      expect(page.mode()).toBe('detail')
      expect(page.table()).not.toBeNull()
      expect(page.ids()).toEqual(['g-3'])
      expect(page.search().value).toBe('alpha')
      expect(page.get((p) => 'forceShow' in p).value).toBe('vendor-a')
      const kpi = page.get((p) => 'onFilter' in p)
      expect(kpi.filter).toBe('unavailable')
      expect([...(page.table()!.selection as Selection).selectedIds]).toEqual([
        'g-3',
      ])
      expect(page.browser.scrollTo).toHaveBeenLastCalledWith(0, 0)
      expect(page.browser.local.get('kin.vm.detail-mode')).toBe('1')

      page.act(() => page.browser.press('V'))
      expect(page.mode()).toBe('brief')
      expect([...(page.list().selection as Selection).selectedIds]).toEqual([
        'g-3',
      ])
    } finally {
      page.unmount()
    }
  })

  it('按 T 换成方格树：筛选还在，拖出来的顺序、收起和主题当场就存', async () => {
    const page = await mountList({ platform: 'gpt' })
    const prefs = () => JSON.parse(page.browser.local.get('kin.vm.tree')!)
    const tree = () => page.find((p) => 'tree' in p && 'onMove' in p)
    const shown = () =>
      (tree()!.tree as { groups: { vms: Slot[] }[] }[]).flatMap((branch) =>
        branch.groups.flatMap((group) => group.vms.map((vm) => vm.id))
      )
    try {
      page.act(() => expect(page.browser.press('t')).toBe(true))
      expect(prefs().theme).toBe('tree')
      expect(shown()).toEqual(['g-1', 'g-2', 'g-3'])
      page.act(() =>
        call(tree()!.onMove, {
          kind: 'tile',
          from: 'g-2',
          to: 'g-1',
          side: 'before',
        })
      )
      expect(shown()).toEqual(['g-2', 'g-1', 'g-3'])
      expect(prefs().manual).toBe(true)
      expect(prefs().order).toContain('c-1')

      page.act(() => call(tree()!.onCollapse, 'node:'))
      expect(prefs().collapsed).toEqual(['node:'])
      page.act(() => page.browser.press('t'))
      expect(tree()).toBeNull()
      expect(prefs().theme).toBe('list')
    } finally {
      page.unmount()
    }
  })

  it('网址没写平台时回到上次选的；选回「全部」也记得住', async () => {
    const page = await mountList({ platform: 'gpt' })
    const { readListPlatform, rememberListPlatform } =
      await import('./vm-platform')
    try {
      expect(readListPlatform()).toBe('gpt')
      expect(page.onPlatformChange).not.toHaveBeenCalled()
      rememberListPlatform(undefined)
      expect(readListPlatform()).toBeUndefined()
    } finally {
      page.unmount()
    }
  })

  it('平台原地切换：点分段改网址，网址变了才换列表，并清空已选', async () => {
    const page = await mountList({})
    try {
      expect(page.ids()).toHaveLength(4)
      page.act(() =>
        call(page.search().onChange, { target: { value: 'alpha' } })
      )
      page.act(() =>
        call(
          page.get(
            (p) => Array.isArray(p.children) && p.children.includes('批量操作')
          ).onClick
        )
      )
      page.act(() => (page.list().selection as Selection).onToggle('c-1'))

      page.act(() => call(page.tabs().onChange, 'gpt'))
      expect(page.onPlatformChange).toHaveBeenLastCalledWith('gpt')
      expect(page.tabs().kind).toBe('all')

      page.open('gpt')
      expect(page.tabs().kind).toBe('gpt')
      expect(page.ids().sort()).toEqual(['g-1', 'g-3'])
      expect(page.search().value).toBe('alpha')
      expect((page.list().selection as Selection).selectedIds.size).toBe(0)

      page.open(undefined)
      expect(page.tabs().kind).toBe('all')
      expect(page.ids().sort()).toEqual(['c-1', 'g-1', 'g-3'])
      page.act(() => call(page.tabs().onChange, 'all'))
      expect(page.onPlatformChange).toHaveBeenLastCalledWith(undefined)
    } finally {
      page.unmount()
    }
  })

  it('手机从平台链接进来后，切换和清除时同步更新网址与偏好', async () => {
    const browser = stubBrowser({ mobile: true })
    const h = await setupStatefulQueryHarness()
    vi.doMock('@/lib/phone-view', () => ({ usePhoneView: () => true }))
    h.apiMock.mockResolvedValue({})
    h.client.setQueryData(['panel', 'me'], { role: 'admin' })
    h.client.setQueryData(['panel', 'vms'], { items })
    const { MobileVmPage } = await import('../mobile/vm-page')
    const onPlatformChange = vi.fn()
    const choose = (platform: 'claude' | 'gpt', label: string) => {
      const tree = h.render(MobileVmPage, { platform, onPlatformChange })
      const button = findAll(tree, (el) =>
        String(el.props['aria-label']).startsWith(`${label}，`)
      )[0]
      call(button.props.onClick)
    }
    try {
      choose('claude', 'OpenAI')
      expect(onPlatformChange).toHaveBeenLastCalledWith('gpt')
      expect(JSON.parse(browser.local.get('kin.vm.mobile')!).platform).toBe(
        'gpt'
      )
      choose('gpt', '全部')
      expect(onPlatformChange).toHaveBeenLastCalledWith(undefined)
      expect(JSON.parse(browser.local.get('kin.vm.mobile')!).platform).toBe(
        'all'
      )
    } finally {
      vi.doUnmock('@/lib/phone-view')
      h.unmount()
    }
  })

  it('普通账号打开 Google 的链接时看全部，并把网址改回来', async () => {
    const page = await mountList({ role: 'user', platform: 'gemini' })
    try {
      expect(page.tabs()).toMatchObject({ kind: 'all', showGoogle: false })
      expect(page.ids()).toHaveLength(4)
      expect(page.onPlatformChange).toHaveBeenCalledWith(undefined, {
        replace: true,
      })
    } finally {
      page.unmount()
    }
  })

  it('两种模式打开的是同一个抽屉，可以指定停在占位那一段', async () => {
    const page = await mountList({ platform: 'gpt' })
    try {
      expect(page.drawer()?.vm).toBeNull()
      page.act(() => call(page.list().onOpen, items[1], 'load'))
      expect(page.drawer()).toMatchObject({
        vm: { id: 'g-1' },
        section: 'load',
        order: ['g-1', 'g-2', 'g-3'],
      })
      expect(page.list().openId).toBe('g-1')
      page.act(() => call(page.drawer()!.onClose))
      expect(page.drawer()?.vm).toBeNull()

      page.act(() => page.browser.press('v'))
      page.act(() => call(page.table()!.onPageIds, ['g-2', 'g-1']))
      page.act(() => call(page.table()!.onOpen, items[2]))
      expect(page.drawer()).toMatchObject({
        vm: { id: 'g-2' },
        order: ['g-2', 'g-1'],
      })
      page.browser.overlay.open = true
      page.act(() => expect(page.browser.press('v')).toBe(false))
      expect(page.mode()).toBe('detail')
    } finally {
      page.unmount()
    }
  })

  it('写请求在途时抽屉不能换台，换台后各段都重新挂载', async () => {
    vi.stubGlobal('CSS', { escape: (value: string) => value })
    stubBrowser()
    const h = await setupStatefulQueryHarness()
    const { VmDrawer } = await import('./vm-drawer')
    const { trackVmWrite } = await import('@/features/import/gemini-operations')
    const onOpen = vi.fn()
    const onClose = vi.fn()
    const draw = (vm: Slot) => {
      let tree: ReactNode = null
      let guard = 0
      do
        tree = h.render(VmDrawer, {
          vm,
          order: ['g-1', 'g-2'],
          onOpen,
          onClose,
        })
      while (h.isRerenderRequested() && guard++ < 10)
      return tree
    }
    const sections = (tree: ReactNode) => {
      const out: Record<string, string> = {}
      const walk = (node: ReactNode, path: string) => {
        if (!node || typeof node !== 'object') return
        if (Array.isArray(node)) return node.forEach((n) => walk(n, path))
        const { type, key, props } = node as ReactElement<Props>
        const at = `${path}/${key ?? ''}`
        const name = typeof type === 'function' ? type.name : ''
        if (name.startsWith('VmDrawer')) out[name] = at
        walk(props?.children as ReactNode, at)
      }
      walk(tree, '')
      return out
    }
    const next = (tree: ReactNode) =>
      findAll(tree, (el) => el.props?.['aria-label'] === '下一台')[0].props
        .onClick as () => void
    try {
      const first = draw(items[1])
      let finish!: () => void
      const write = trackVmWrite(
        h.client,
        () => new Promise<void>((resolve) => (finish = resolve))
      )
      next(first)()
      expect(onOpen).not.toHaveBeenCalled()
      expect(h.toastMock.info).toHaveBeenCalledWith(
        '有操作正在进行，请等待结果后再切换。'
      )

      finish()
      await write
      next(draw(items[1]))()
      expect(onOpen).toHaveBeenCalledWith('g-2')

      const before = sections(first)
      const after = sections(draw(items[2]))
      expect(Object.keys(before).sort()).toEqual([
        'VmDrawerBody',
        'VmDrawerFoot',
        'VmDrawerHead',
      ])
      for (const name of Object.keys(before)) {
        expect(after[name], name).not.toBe(before[name])
      }
    } finally {
      h.unmount()
    }
  })

  it('按 / 聚焦搜索框，在框里按 Esc 清空并离开', async () => {
    const page = await mountList({})
    try {
      const input = { focus: vi.fn(), select: vi.fn(), blur: vi.fn() }
      ;(page.search().ref as { current: unknown }).current = input
      page.act(() => expect(page.browser.press('/')).toBe(true))
      expect(input.focus).toHaveBeenCalledTimes(1)
      page.act(() =>
        call(page.search().onChange, { target: { value: 'beta' } })
      )
      expect(page.ids()).toEqual(['g-2'])
      page.act(() =>
        call(page.search().onKeyDown, {
          key: 'Escape',
          nativeEvent: {},
          preventDefault: vi.fn(),
          currentTarget: input,
        })
      )
      expect(page.search().value).toBe('')
      expect(input.blur).toHaveBeenCalledTimes(1)
      expect(page.ids()).toHaveLength(4)
    } finally {
      page.unmount()
    }
  })

  it('只读角色没有供应商筛选、批量和写操作弹窗，扩展可以换掉请求与费用那一块', async () => {
    const Summary = () => null
    const registry = await import('@/extensions/registry')
    vi.doMock('@/extensions/registry', () => ({
      ...registry,
      extensionForRole: (role: unknown) =>
        role === 'auditor'
          ? { id: 'audit', slots: { vmSummary: Summary } }
          : undefined,
    }))
    try {
      for (const role of ['guest', 'auditor', 'admin']) {
        const page = await mountList({ role })
        const readOnly = role !== 'admin'
        const has = (match: (props: Props) => boolean) =>
          page.find(match) !== null
        const slot = () =>
          page.get((p) => 'onFilter' in p && 'vms' in p).summary as
            ReactElement<Props> | null | undefined
        try {
          expect(page.ids()).toHaveLength(items.length)
          expect(has((p) => 'forceShow' in p)).toBe(!readOnly)
          expect(has((p) => 'returnFocusRef' in p)).toBe(!readOnly)
          expect(String(page.search().placeholder)).toBe(
            readOnly ? '搜索编号、邮箱、名称' : '搜索编号、邮箱、供应商、代理'
          )
          if (role === 'auditor') {
            expect(slot()?.type).toBe(Summary)
            expect(slot()?.props.vms).toHaveLength(items.length)
          } else expect(slot()).toBeUndefined()

          page.act(() => page.browser.press('v'))
          const columns = page.get((p) => 'onHiddenChange' in p).columns as {
            id: string
          }[]
          expect(columns.some((col) => col.id === 'supplier')).toBe(!readOnly)
          if (role === 'guest') expect(slot()).toBeNull()
          if (role === 'auditor') expect(slot()?.type).toBe(Summary)
        } finally {
          page.unmount()
        }
      }
    } finally {
      vi.doUnmock('@/extensions/registry')
    }
  })

  it('手机上的详细运维仍是卡片，每张往下多画其余字段', async () => {
    const page = await mountList({ mobile: true })
    try {
      expect(page.list().extra).toBeUndefined()
      page.act(() => page.browser.press('v'))
      expect(page.mode()).toBe('detail')
      expect(page.table()).toBeNull()
      expect(page.list().extra).toBeTypeOf('function')
    } finally {
      page.unmount()
    }
  })
})

describe('VM destructive action confirmations', () => {
  afterEach(() => {
    environmentManager.setIsServer(() => defaultIsServer)
    vi.useRealTimers()
    vi.unstubAllGlobals()
    vi.resetModules()
    vi.doUnmock('react')
    vi.doUnmock('@tanstack/react-query')
    vi.doUnmock('sonner')
    vi.doUnmock('@/lib/api')
  })

  it('prevents duplicate PATCH calls when ClearManualExpiry ConfirmDialog confirm fires twice rapidly and allows retry after error', async () => {
    const h = await setupStatefulQueryHarness()
    const { SubscriptionExpiryDialog } =
      await import('./subscription-expiry-dialog')
    let rejectFirst!: (err: Error) => void
    let patchCount = 0
    h.apiMock.mockImplementation(() => {
      patchCount++
      if (patchCount === 1) {
        return new Promise((_, reject) => {
          rejectFirst = reject
        })
      }
      return Promise.resolve({ ok: true })
    })
    const findClearEl = (
      node: ReactNode
    ): ReactElement<Record<string, unknown>> | null => {
      if (!node || typeof node !== 'object') return null
      if (Array.isArray(node)) {
        for (const c of node) {
          const hit = findClearEl(c)
          if (hit) return hit
        }
        return null
      }
      const el = node as ReactElement<Record<string, unknown>>
      if (typeof el.type === 'function' && 'onClear' in (el.props || {})) {
        return el
      }
      return findClearEl(el.props?.children as ReactNode)
    }
    const findNodes = (
      node: ReactNode,
      pred: (el: ReactElement<Record<string, unknown>>) => boolean
    ): ReactElement<Record<string, unknown>>[] => {
      const out: ReactElement<Record<string, unknown>>[] = []
      const walk = (n: ReactNode) => {
        if (!n || typeof n !== 'object') return
        if (Array.isArray(n)) {
          n.forEach(walk)
          return
        }
        const el = n as ReactElement<Record<string, unknown>>
        if (pred(el)) out.push(el)
        if (el.props?.children) walk(el.props.children as ReactNode)
      }
      walk(node)
      return out
    }
    function Host() {
      const dlg = SubscriptionExpiryDialog({
        vm: {
          id: 'vm-01',
          name: 'Slot 01',
          subscription_expires_at: '2026-12-20',
          subscription_expires_source: 'manual',
        } as never,
        open: true,
        onOpenChange: vi.fn(),
      })
      const clearEl = findClearEl(dlg)
      const clearFn = clearEl?.type as
        ((props: Record<string, unknown>) => ReactNode) | undefined
      return (
        <div>
          {dlg}
          {clearEl && clearFn ? clearFn(clearEl.props) : null}
        </div>
      )
    }
    try {
      let tree = h.render(Host, {})
      const triggerBtn = findNodes(
        tree,
        (el) =>
          el.props?.variant === 'destructive-outline' &&
          JSON.stringify(el.props?.children).includes('清除手工日期')
      )[0]
      expect(triggerBtn).toBeDefined()
      ;(triggerBtn.props.onClick as () => void)()
      tree = h.render(Host, {})
      const dialog = findNodes(
        tree,
        (el) => el.props?.title === '清除手工日期？' && el.props?.open === true
      )[0]
      expect(dialog).toBeDefined()

      // 连续两次同步触发确认回调，仅应发出 1 次 PATCH
      ;(dialog.props.handleConfirm as () => void)()
      ;(dialog.props.handleConfirm as () => void)()
      await new Promise((r) => setTimeout(r, 0))
      expect(patchCount).toBe(1)

      rejectFirst(new Error('network fail'))
      await new Promise((r) => setTimeout(r, 0))
      tree = h.render(Host, {})
      expect(JSON.stringify(tree)).toContain('network fail')
      const retryDialog = findNodes(
        tree,
        (el) => el.props?.title === '清除手工日期？' && el.props?.open === true
      )[0]
      ;(retryDialog.props.handleConfirm as () => void)()
      await new Promise((r) => setTimeout(r, 0))
      expect(patchCount).toBe(2)
    } finally {
      h.unmount()
    }
  })

  it('keeps the dialog open and blocks leaving the page while a dialog write is in flight', async () => {
    const h = await setupStatefulQueryHarness()
    const { VmRecoveryDialog } = await import('./vm-recovery-dialog')
    const { VmWriteGuard } = await import('./vm-write-guard')
    const { QueryClientProvider } = await vi.importActual<
      typeof import('@tanstack/react-query')
    >('@tanstack/react-query')
    let finish!: (value: unknown) => void
    h.apiMock.mockImplementation((path: string) =>
      path.endsWith('/recover')
        ? new Promise((resolve) => (finish = resolve))
        : Promise.resolve({ ok: true, checks: [] })
    )
    const onOpenChange = vi.fn()
    const dialog = () =>
      h.render(VmRecoveryDialog, {
        vm: { id: 'vm-01', name: 'Slot 01' } as never,
        open: true,
        onOpenChange,
      }) as ReactElement<{ onOpenChange: (open: boolean) => void }>
    const guard = () => {
      detailHarness.blockers = []
      renderToStaticMarkup(
        <QueryClientProvider client={h.client}>
          <VmWriteGuard />
        </QueryClientProvider>
      )
      return detailHarness.blockers[0]
    }
    try {
      expect(guard()).toBeUndefined()
      findByText(dialog(), '恢复服务（关机→开机）').props.onClick()
      await new Promise((r) => setTimeout(r, 0))

      dialog().props.onOpenChange(false)
      expect(onOpenChange).not.toHaveBeenCalled()
      const blocker = guard()
      const at = (pathname: string, search = {}) => ({ pathname, search })
      expect(blocker.enableBeforeUnload).toBe(true)
      expect(
        blocker.shouldBlockFn({ current: at('/vm'), next: at('/pools') })
      ).toBe(true)
      expect(
        blocker.shouldBlockFn({
          current: at('/vm', { platform: 'claude' }),
          next: at('/vm'),
        })
      ).toBe(true)
      expect(
        blocker.shouldBlockFn({ current: at('/vm'), next: at('/vm') })
      ).toBe(false)

      finish({ ok: true, vm_id: 'vm-01', duration_ms: 1, steps: [] })
      await vi.waitFor(() => expect(h.client.isMutating()).toBe(0))
      expect(guard()).toBeUndefined()
      dialog().props.onOpenChange(false)
      expect(onOpenChange).toHaveBeenCalledWith(false)
    } finally {
      h.unmount()
    }
  })

  it('调度开关标明实际 ID，单击暂停直接写入并阻止在途离开', async () => {
    const { VmWriteGuard } = await import('./vm-write-guard')
    const { QueryClientProvider } = await vi.importActual<
      typeof import('@tanstack/react-query')
    >('@tanstack/react-query')
    const h = await setupStatefulQueryHarness()
    vi.doMock('@/features/auth/capabilities', () => ({
      usePanelCapabilities: () => ({ readOnly: false }),
    }))
    const { SchedulableSwitch } = await import('./schedulable-switch')
    let finish!: (value: unknown) => void
    h.apiMock.mockImplementation(
      () => new Promise((resolve) => (finish = resolve))
    )
    const blocked = () => {
      detailHarness.blockers = []
      renderToStaticMarkup(
        <QueryClientProvider client={h.client}>
          <VmWriteGuard />
        </QueryClientProvider>
      )
      return detailHarness.blockers.length > 0
    }
    try {
      const tree = h.render(SchedulableSwitch, {
        vmId: 'vm-70',
        schedulable: true,
      })
      expect(blocked()).toBe(false)
      const control = findAll(tree, (el) => 'onCheckedChange' in el.props)[0]
      const label = control.props['aria-label']
      expect.soft(label).toContain('vm-70')
      expect
        .soft(findAll(tree, (el) => el.props.children === label))
        .toHaveLength(1)
      const toggle = control.props.onCheckedChange as (next: boolean) => void
      toggle(false)
      await vi.waitFor(() => expect(h.apiMock).toHaveBeenCalledTimes(1))
      expect(h.apiMock).toHaveBeenCalledWith(
        '/api/panel/vms/vm-70/schedulable',
        {
          method: 'POST',
          body: JSON.stringify({ schedulable: false }),
        }
      )
      expect(blocked()).toBe(true)
      finish({ ok: true })
      await vi.waitFor(() => expect(h.client.isMutating()).toBe(0))
      expect(blocked()).toBe(false)
    } finally {
      h.unmount()
      vi.doUnmock('@/features/auth/capabilities')
    }
  })

  it('asks again instead of clearing a supplier tag that changed after the dialog opened', async () => {
    const h = await setupStatefulQueryHarness()
    const { SupplierTagDialog } =
      await import('@/features/afo/supplier-tag-dialog')
    h.apiMock.mockResolvedValue({ ok: true })
    const dialog = (supplier_id: string) =>
      h.render(SupplierTagDialog, {
        vm: { id: 'vm-01', supplier: { supplier_id } } as never,
        open: true,
        onOpenChange: vi.fn(),
      })
    const clear = (supplier: string) =>
      findByText(dialog(supplier), '清除标记').props.onClick()
    try {
      dialog('sup-a')
      clear('sup-b')
      expect(h.apiMock).not.toHaveBeenCalled()
      expect(h.toastMock.warning).toHaveBeenCalledWith(
        '供应商标记已变更为 sup-b，请核对后重新操作。'
      )

      clear('sup-b')
      await new Promise((r) => setTimeout(r, 0))
      expect(h.apiMock).toHaveBeenCalledTimes(1)
      expect(JSON.parse(h.apiMock.mock.calls[0][1].body).supplier).toBeNull()
    } finally {
      h.unmount()
    }
  })

  it('调度配置开着时别处改过的设置，保存时不会写回旧值', async () => {
    const h = await setupStatefulQueryHarness()
    const patchVm = vi.fn().mockResolvedValue({ ok: true })
    vi.doMock('@/lib/api', async (importOriginal) => ({
      ...(await importOriginal<typeof import('@/lib/api')>()),
      patchVm,
    }))
    const { VmSchedulingEditor } = await import('./vm-scheduling')
    const editor = (max_concurrency: number) =>
      h.render(VmSchedulingEditor, {
        vm: { id: 'vm-01', concurrency_override: true, max_concurrency },
      })
    const pick = (tree: ReactNode, label: string, value: number) =>
      (
        findAll(
          tree,
          (el) => el.props.label === label && 'options' in el.props
        )[0].props.onChange as (next: number) => void
      )(value)
    try {
      const openButton = findAll(editor(2), (el) => 'onClick' in el.props)[0]
      ;(openButton.props.onClick as () => void)()
      pick(editor(2), '同优先级权重常用值', 50)

      findByText(editor(5), '保存').props.onClick()
      await vi.waitFor(() => expect(patchVm).toHaveBeenCalledTimes(1))
      expect(patchVm).toHaveBeenLastCalledWith('vm-01', { weight: 50 })
      await vi.waitFor(() => expect(h.client.isMutating()).toBe(0))

      // 再打开时以当时的值为准。
      ;(
        findAll(editor(5), (el) => 'onClick' in el.props)[0].props
          .onClick as () => void
      )()
      pick(editor(5), '同时请求数', 2)
      findByText(editor(5), '保存').props.onClick()
      await vi.waitFor(() => expect(patchVm).toHaveBeenCalledTimes(2))
      expect(patchVm).toHaveBeenLastCalledWith('vm-01', { max_concurrency: 2 })
    } finally {
      h.unmount()
    }
  })

  it('restores ConfirmDialog returnFocusRef to the non-last row menu trigger for reset, remove, and recover', async () => {
    const findNodes = (
      node: ReactNode,
      pred: (el: ReactElement<Record<string, unknown>>) => boolean
    ): ReactElement<Record<string, unknown>>[] => {
      const out: ReactElement<Record<string, unknown>>[] = []
      const walk = (n: ReactNode) => {
        if (!n || typeof n !== 'object') return
        if (Array.isArray(n)) {
          n.forEach(walk)
          return
        }
        const el = n as ReactElement<Record<string, unknown>>
        if (pred(el)) out.push(el)
        if (el.props?.children) walk(el.props.children as ReactNode)
      }
      walk(node)
      return out
    }

    const row1Trigger = { id: 'more-vm-01' } as unknown as HTMLElement
    const row2Trigger = { id: 'more-vm-02' } as unknown as HTMLElement
    const vm1: import('@/types/panel-vm').Vm = {
      id: 'vm-01',
      name: 'Alpha',
      restriction: { kind: 'cooldown', until_ms: Date.now() + 60_000 },
    }
    const vm2: import('@/types/panel-vm').Vm = { id: 'vm-02', name: 'Beta' }

    {
      const recoverSpy = vi.fn()
      const resetSpy = vi.fn()
      const removeSpy = vi.fn()
      const hMenu = await setupStatefulQueryHarness()
      hMenu.client.setQueryData(['panel', 'me'], { role: 'admin' })
      vi.doMock('./vm-actions-context', () => ({
        VmActionsContext: {
          Provider: ({ children }: { children?: ReactNode }) => children,
        },
        useVmActions: () => ({
          openDetail: vi.fn(),
          openTest: vi.fn(),
          openStats: vi.fn(),
          openReauth: vi.fn(),
          refreshToken: vi.fn(),
          refreshingId: null,
          recover: recoverSpy,
          reset: resetSpy,
          remove: removeSpy,
        }),
      }))
      try {
        const { DropdownMenuItem } =
          await import('@/components/ui/dropdown-menu')
        const { VmActionMenu } = await import('./vm-action-menu')
        const menuTree = hMenu.render(VmActionMenu, { vm: vm1 })
        const moreBtnEl = findNodes(
          menuTree,
          (el) => el.props?.['aria-label'] === '更多操作 vm-01'
        )[0]
        expect(moreBtnEl).toBeDefined()
        const refObj = moreBtnEl.props?.ref as { current: unknown } | undefined
        if (refObj && typeof refObj === 'object') {
          refObj.current = row1Trigger
        }
        const items = findNodes(menuTree, (el) => el.type === DropdownMenuItem)
        const byText = (txt: string) =>
          items.find((el) => JSON.stringify(el.props.children).includes(txt))
        ;(byText('恢复状态')!.props.onSelect as () => void)()
        ;(byText('重置实例')!.props.onSelect as () => void)()
        ;(byText('删除')!.props.onSelect as () => void)()
        expect(recoverSpy).toHaveBeenCalledWith(vm1, row1Trigger)
        expect(resetSpy).toHaveBeenCalledWith(vm1, row1Trigger)
        expect(removeSpy).toHaveBeenCalledWith(vm1, row1Trigger)
      } finally {
        vi.doUnmock('./vm-actions-context')
        hMenu.unmount()
      }
    }

    const h = await setupStatefulQueryHarness()
    h.client.setQueryData(['panel', 'me'], { role: 'admin' })
    h.client.setQueryData(['panel', 'vms'], { items: [vm1, vm2] })
    const { ConfirmDialog } = await import('@/components/confirm-dialog')
    const { VmActionsProvider } = await import('./vm-actions-provider')
    try {
      let providerTree = h.render(VmActionsProvider, {
        slots: [vm1, vm2],
        onReset: vi.fn(),
        onDelete: vi.fn(),
        children: null,
      })
      const ctxVal = (
        providerTree as ReactElement<{
          value: { recover?: (vm: typeof vm1, t?: HTMLElement | null) => void }
        }>
      ).props.value
      ctxVal.recover!(vm1, row1Trigger)
      providerTree = h.render(VmActionsProvider, {
        slots: [vm1, vm2],
        onReset: vi.fn(),
        onDelete: vi.fn(),
        children: null,
      })
      const recoverDialog = findNodes(
        providerTree,
        (el) => el.type === ConfirmDialog && el.props.open === true
      )[0]
      expect(recoverDialog).toBeDefined()
      expect(
        (recoverDialog.props.returnFocusRef as { current: unknown })?.current
      ).toBe(row1Trigger)
      expect(
        (recoverDialog.props.returnFocusRef as { current: unknown })?.current
      ).not.toBe(row2Trigger)
      ;(recoverDialog.props.onOpenChange as (open: boolean) => void)(false)

      stubBrowser()
      const hList = await setupStatefulQueryHarness()
      hList.apiMock.mockResolvedValue({})
      hList.client.setQueryData(['panel', 'me'], { role: 'admin' })
      hList.client.setQueryData(['panel', 'vms'], { items: [vm1, vm2] })
      hList.client.setQueryData(['panel', 'proxies'], { proxies: [] })
      const { VmActionsProvider: ListActionsProvider } =
        await import('./vm-actions-provider')
      const { VmListPage } = await import('./list-page')
      try {
        let listTree = hList.render(VmListPage, {})
        const providerEl = findNodes(
          listTree,
          (el) => el.type === ListActionsProvider
        )[0]
        expect(providerEl).toBeDefined()
        ;(
          providerEl.props.onReset as (
            vm: typeof vm1,
            t?: HTMLElement | null
          ) => void
        )(vm1, row1Trigger)
        listTree = hList.render(VmListPage, {})
        const resetDlg = findNodes(
          listTree,
          (el) => el.props.target === vm1 && !!el.props.returnFocusRef
        )[0]
        expect(resetDlg).toBeDefined()
        expect(
          (resetDlg.props.returnFocusRef as { current: unknown })?.current
        ).toBe(row1Trigger)
        ;(resetDlg.props.onClose as () => void)()

        listTree = hList.render(VmListPage, {})
        const providerEl2 = findNodes(
          listTree,
          (el) => el.type === ListActionsProvider
        )[0]
        ;(
          providerEl2.props.onDelete as (
            vm: typeof vm1,
            t?: HTMLElement | null
          ) => void
        )(vm1, row1Trigger)
        listTree = hList.render(VmListPage, {})
        const delDlg = findNodes(
          listTree,
          (el) => el.props.target === vm1 && !!el.props.returnFocusRef
        )[0]
        expect(delDlg).toBeDefined()
        expect(
          (delDlg.props.returnFocusRef as { current: unknown })?.current
        ).toBe(row1Trigger)
      } finally {
        hList.unmount()
      }
    } finally {
      h.unmount()
    }
  })

  it('describes cross-type syncAll impact accurately and submits explicit auto_renew (both false and true)', async () => {
    const runSyncCase = async (
      autoRenew: boolean,
      mode: 'test' | 'preheat'
    ) => {
      const h = await setupStatefulQueryHarness()
      h.client.setQueryData(['panel', 'me'], { role: 'admin' })
      h.client.setQueryData(['panel', 'vm', 'vm-01', 'test-schedule'], {
        schedule: {
          enabled: true,
          frequency: 'daily',
          time: '09:00',
          timezone: 'Asia/Shanghai',
          mode,
          auto_renew: autoRenew,
          model: 'claude-sonnet-4-6',
          prompt: 'ping',
          max_tokens: 16,
        },
      })
      h.client.setQueryData(['panel', 'test-schedule', 'default'], {
        schedule: null,
      })
      h.apiMock.mockResolvedValue({ ok: true, count: 4 })
      const { ConfirmDialog } = await import('@/components/confirm-dialog')
      const { Button } = await import('@/components/ui/button')
      const { VmTestSchedule } = await import('./vm-test-schedule')
      const findNodes = (
        node: ReactNode,
        pred: (el: ReactElement<Record<string, unknown>>) => boolean
      ): ReactElement<Record<string, unknown>>[] => {
        const out: ReactElement<Record<string, unknown>>[] = []
        const walk = (n: ReactNode) => {
          if (!n || typeof n !== 'object') return
          if (Array.isArray(n)) {
            n.forEach(walk)
            return
          }
          const el = n as ReactElement<Record<string, unknown>>
          if (pred(el)) out.push(el)
          if (el.props?.children) walk(el.props.children as ReactNode)
        }
        walk(node)
        return out
      }
      try {
        const props = {
          vm: { id: 'vm-01', name: 'Slot 01' } as never,
          models: [{ id: 'claude-sonnet-4-6', label: 'Sonnet' }],
          model: 'claude-sonnet-4-6',
          prompt: 'ping',
          maxTokens: 16,
          reasoningEffort: '',
          onPromptChange: vi.fn(),
          onLoadSchedule: vi.fn(),
        }
        let tree = h.render(VmTestSchedule, props)
        const syncAllBtn = findNodes(
          tree,
          (el) =>
            el.type === Button &&
            el.props.variant === 'destructive-outline' &&
            JSON.stringify(el.props.children).includes('同步到全部槽')
        )[0]
        expect(syncAllBtn).toBeDefined()
        ;(syncAllBtn.props.onClick as () => void)()
        tree = h.render(VmTestSchedule, props)
        const dialog = findNodes(
          tree,
          (el) => el.type === ConfirmDialog && el.props.open === true
        )[0]
        expect(dialog).toBeDefined()
        const descText = String(dialog.props.desc)
        expect(descText).toContain('跨类型')
        expect(descText).toContain('自动续热（含关闭值）')
        expect(descText).toContain('模型与 Prompt 沿用已有或默认值')

        ;(dialog.props.handleConfirm as () => void)()
        await Promise.resolve()
        await Promise.resolve()
        const syncCall = h.apiMock.mock.calls.find(
          ([path]) => path === '/api/panel/test-schedule/sync'
        )
        expect(syncCall).toBeDefined()
        const body = JSON.parse(
          String((syncCall?.[1] as { body?: string })?.body || '{}')
        )
        expect(body.scope).toBe('all')
        expect(body.schedule.mode).toBe(mode)
        expect(body.schedule.auto_renew).toBe(autoRenew)
        expect(body.test.mode).toBe(mode)
        expect(body.test.auto_renew).toBe(autoRenew)
      } finally {
        h.unmount()
      }
    }

    await runSyncCase(false, 'test')
    await runSyncCase(true, 'preheat')
  })

  it('guards unbind proxy, circuit reset, and recover-state behind ConfirmDialog and destructive-outline triggers', async () => {
    const findElements = (
      node: ReactNode,
      pred: (el: ReactElement<Record<string, unknown>>) => boolean
    ): ReactElement<Record<string, unknown>>[] => {
      const out: ReactElement<Record<string, unknown>>[] = []
      const walk = (n: ReactNode) => {
        if (!n || typeof n !== 'object') return
        if (Array.isArray(n)) {
          n.forEach(walk)
          return
        }
        const el = n as ReactElement<Record<string, unknown>>
        if (pred(el)) out.push(el)
        if (el.props?.children) walk(el.props.children as ReactNode)
      }
      walk(node)
      return out
    }

    {
      const h = await setupStatefulQueryHarness()
      h.client.setQueryData(['panel', 'me'], { role: 'admin' })
      const { ConfirmDialog } = await import('@/components/confirm-dialog')
      const { Button } = await import('@/components/ui/button')
      const { VmProxyTab } = await import('./detail-proxy-tab')
      try {
        const onUnbind = vi.fn(async () => true)
        const proxyProps = {
          vm: { id: 'vm-01', proxy_id: 'px-1' } as never,
          proxy: { id: 'px-1', host: '1.2.3.4', port: 1080, ok: true } as never,
          boundId: 'px-1',
          free: [],
          pool: [],
          bindId: '',
          canManage: true,
          busy: () => false,
          onBindIdChange: () => {},
          onUnbind,
          onAllocate: () => {},
          onBind: () => {},
          onProbe: () => {},
          onGeo: () => {},
        }
        let proxyTree = h.render(VmProxyTab, proxyProps)
        const unbindBtn = findElements(
          proxyTree,
          (el) =>
            el.type === Button &&
            el.props.variant === 'destructive-outline' &&
            JSON.stringify(el.props.children).includes('解绑代理')
        )[0]
        expect(unbindBtn).toBeDefined()
        ;(unbindBtn.props.onClick as () => void)()
        expect(onUnbind).not.toHaveBeenCalled()
        proxyTree = h.render(VmProxyTab, proxyProps)
        const proxyDialog = findElements(
          proxyTree,
          (el) => el.type === ConfirmDialog && el.props.open === true
        )[0]
        expect(proxyDialog).toBeDefined()
        await (proxyDialog.props.handleConfirm as () => Promise<void>)()
        expect(onUnbind).toHaveBeenCalledTimes(1)
      } finally {
        h.unmount()
      }
    }

    {
      const h = await setupStatefulQueryHarness()
      h.apiMock.mockResolvedValue({ ok: true })
      const { ConfirmDialog } = await import('@/components/confirm-dialog')
      const { Button } = await import('@/components/ui/button')
      const { CircuitField } = await import('./detail-circuit-field')
      try {
        const circuitProps = {
          vm: {
            id: 'vm-01',
            circuit: { state: 'open', failures: 3, threshold: 3 },
          } as never,
          now: Date.now(),
        }
        let circuitTree = h.render(CircuitField, circuitProps)
        const resetBtn = findElements(
          circuitTree,
          (el) =>
            el.type === Button &&
            el.props.variant === 'destructive-outline' &&
            JSON.stringify(el.props.children).includes('重置熔断')
        )[0]
        expect(resetBtn).toBeDefined()
        ;(resetBtn.props.onClick as () => void)()
        expect(h.apiMock).not.toHaveBeenCalled()
        circuitTree = h.render(CircuitField, circuitProps)
        const circuitDialog = findElements(
          circuitTree,
          (el) => el.type === ConfirmDialog && el.props.open === true
        )[0]
        expect(circuitDialog).toBeDefined()
        ;(circuitDialog.props.handleConfirm as () => void)()
        await new Promise((r) => setTimeout(r, 0))
        expect(h.apiMock).toHaveBeenCalledWith(
          '/api/panel/vms/vm-01/circuit/reset',
          expect.objectContaining({ method: 'POST' })
        )
      } finally {
        h.unmount()
      }
    }

    {
      const h = await setupStatefulQueryHarness()
      h.client.setQueryData(['panel', 'me'], { role: 'admin' })
      h.apiMock.mockResolvedValue({ ok: true })
      const { ConfirmDialog } = await import('@/components/confirm-dialog')
      const { VmActionsProvider } = await import('./vm-actions-provider')
      try {
        const slot = {
          id: 'vm-01',
          name: 'slot-1',
          cooldown_until: Date.now() + 60_000,
        }
        let providerTree = h.render(VmActionsProvider, {
          slots: [slot],
          children: null,
        })
        h.apiMock.mockClear()
        const ctxValue = (
          providerTree as ReactElement<{
            value: { recover: (vm: typeof slot) => void }
          }>
        ).props.value
        ctxValue.recover(slot)
        expect(h.apiMock).not.toHaveBeenCalledWith(
          '/api/panel/vms/vm-01/cooldown/clear',
          expect.anything()
        )
        providerTree = h.render(VmActionsProvider, {
          slots: [slot],
          children: null,
        })
        const recoverDialog = findElements(
          providerTree,
          (el) =>
            el.type === ConfirmDialog &&
            el.props.open === true &&
            String(el.props.title).includes('清除冷却')
        )[0]
        expect(recoverDialog).toBeDefined()
        ;(recoverDialog.props.handleConfirm as () => void)()
        await new Promise((r) => setTimeout(r, 0))
        expect(h.apiMock).toHaveBeenCalledWith(
          '/api/panel/vms/vm-01/cooldown/clear',
          expect.objectContaining({ method: 'POST' })
        )
      } finally {
        h.unmount()
      }
    }
  })

  it('mounts VmPackageDialog as a single on-demand instance in VmActionsProvider and registers zero per-row me observers', async () => {
    const findElements = (
      node: unknown,
      predicate: (el: ReactElement<Record<string, unknown>>) => boolean
    ): ReactElement<Record<string, unknown>>[] => {
      const out: ReactElement<Record<string, unknown>>[] = []
      const visit = (n: unknown) => {
        if (!n || typeof n !== 'object') return
        if (Array.isArray(n)) {
          n.forEach(visit)
          return
        }
        const el = n as ReactElement<Record<string, unknown>>
        if ('type' in el && 'props' in el) {
          if (predicate(el)) out.push(el)
          visit(el.props?.children)
        }
      }
      visit(node)
      return out
    }
    const h = await setupStatefulQueryHarness()
    h.client.setQueryData(['panel', 'me'], { role: 'admin' })
    const { VmActionsProvider } = await import('./vm-actions-provider')
    const isPackageDialog = (el: ReactElement<Record<string, unknown>>) =>
      'vmId' in el.props && 'kind' in el.props
    try {
      const slots = Array.from({ length: 60 }, (_, idx) => ({
        id: `vm-${idx + 1}`,
        name: `slot-${idx + 1}`,
      }))
      let providerTree = h.render(VmActionsProvider, {
        slots,
        children: null,
      })
      expect(findElements(providerTree, isPackageDialog)).toHaveLength(0)

      const ctxValue = (
        providerTree as ReactElement<{
          value: {
            openPackage?: (vm: (typeof slots)[number]) => void
            isAdmin?: boolean
            isAfoMode?: boolean
            perms?: ReturnType<typeof import('./vm-perms').vmPermsFor>
          }
        }>
      ).props.value
      expect(typeof ctxValue.openPackage).toBe('function')
      ctxValue.openPackage!(slots[42])
      providerTree = h.render(VmActionsProvider, {
        slots,
        children: null,
      })
      const dialogs = findElements(providerTree, isPackageDialog)
      expect(dialogs).toHaveLength(1)
      expect(dialogs[0].props.vmId).toBe('vm-43')
      expect(dialogs[0].props.kind).toBe('vm')
      expect(dialogs[0].props.open).toBe(true)

      // 3) Closing unmounts VmPackageDialog again
      ;(dialogs[0].props.onOpenChange as (v: boolean) => void)(false)
      providerTree = h.render(VmActionsProvider, {
        slots,
        children: null,
      })
      expect(findElements(providerTree, isPackageDialog)).toHaveLength(0)

      const hMenu = await setupStatefulQueryHarness()
      hMenu.client.setQueryData(['panel', 'me'], { role: 'admin' })
      vi.doMock('./vm-actions-context', () => ({
        useVmActions: () => ctxValue,
      }))
      try {
        const { DropdownMenuItem } =
          await import('@/components/ui/dropdown-menu')
        const { VmPackageDialog: MenuPkgDialog } =
          await import('./vm-package-dialog')
        const { VmActionMenu: MockedCtxMenu } = await import('./vm-action-menu')
        const menuTree = hMenu.render(MockedCtxMenu, { vm: slots[0] })
        expect(
          findElements(menuTree, (el) => el.type === MenuPkgDialog)
        ).toHaveLength(0)
        expect(
          findElements(
            menuTree,
            (el) =>
              el.type === DropdownMenuItem &&
              JSON.stringify(el.props.children).includes('打包 JSON')
          )
        ).toHaveLength(1)
        const meQuery = hMenu.client.getQueryCache().find({
          queryKey: ['panel', 'me'],
        })
        expect(meQuery?.observers.length ?? 0).toBe(0)
      } finally {
        vi.doUnmock('./vm-actions-context')
        hMenu.unmount()
      }
    } finally {
      h.unmount()
    }
  })

  it('shares one setInterval across 60 pending AutoStopBadge timers and clears it on unmount or non-pending state', async () => {
    vi.useFakeTimers()
    const setIntervalSpy = vi.spyOn(globalThis, 'setInterval')
    const clearIntervalSpy = vi.spyOn(globalThis, 'clearInterval')
    const useNowMod = await import('@/hooks/use-now')
    const { AutoStopBadge } = await import('./auto-stop-badge')
    const useNowSpy = vi.spyOn(useNowMod, 'useNow')
    try {
      const qc = new QueryClient()
      const baseAutoStop = {
        detected_at: new Date().toISOString(),
        due_at: new Date().toISOString(),
        remaining_sec: null,
        stopped_at: null,
        cancelled_at: null,
        attempts: 0,
        last_error: null,
      }
      renderToStaticMarkup(
        <QueryClientProvider client={qc}>
          <AutoStopBadge vmId='vm-none' autoStop={null} />
          <AutoStopBadge
            vmId='vm-done'
            autoStop={{
              ...baseAutoStop,
              state: 'completed',
              reason: 'quota',
              stopped_at: new Date().toISOString(),
            }}
          />
          <AutoStopBadge
            vmId='vm-pending'
            autoStop={{
              ...baseAutoStop,
              state: 'pending',
              reason: 'quota',
              due_at: new Date(Date.now() + 120_000).toISOString(),
              remaining_sec: 120,
            }}
          />
        </QueryClientProvider>
      )
      expect(useNowSpy).toHaveBeenNthCalledWith(1, 30_000, false)
      expect(useNowSpy).toHaveBeenNthCalledWith(2, 30_000, false)
      expect(useNowSpy).toHaveBeenNthCalledWith(3, 30_000, true)

      useNowSpy.mockRestore()
      const unsubscribers: Array<() => void> = []
      const ticks: number[] = []
      const actualReact = await vi.importActual<typeof import('react')>('react')
      const subSpies: Array<(cb: () => void) => () => void> = []
      vi.resetModules()
      vi.doMock('react', () => ({
        ...actualReact,
        useRef: <T,>(init: T) => ({ current: init }),
        useCallback: <T,>(fn: T) => fn,
        useSyncExternalStore: (
          subscribe: (cb: () => void) => () => void,
          getSnapshot: () => number
        ) => {
          subSpies.push(subscribe)
          return getSnapshot()
        },
      }))
      try {
        const freshNow = await import('@/hooks/use-now')
        for (let i = 0; i < 60; i++) {
          freshNow.useNow(30_000, true)
        }
        for (let i = 0; i < subSpies.length; i++) {
          const idx = i
          unsubscribers.push(subSpies[i](() => ticks.push(idx)))
        }
        expect(setIntervalSpy).toHaveBeenCalledTimes(1)
        expect(freshNow.activeSharedClockCount()).toBe(1)

        vi.advanceTimersByTime(30_000)
        expect(ticks).toHaveLength(60)

        for (const unsub of unsubscribers) unsub()
        expect(clearIntervalSpy).toHaveBeenCalledTimes(1)
        expect(freshNow.activeSharedClockCount()).toBe(0)

        const stateSlots: Array<{ current: unknown }> = []
        let refCursor = 0
        vi.resetModules()
        vi.doMock('react', () => ({
          ...actualReact,
          useRef: <T,>(init: T) => {
            const idx = refCursor++
            if (idx >= stateSlots.length) stateSlots[idx] = { current: init }
            return stateSlots[idx] as { current: T }
          },
          useCallback: <T,>(fn: T) => fn,
          useSyncExternalStore: (
            subscribe: (cb: () => void) => () => void,
            getSnapshot: () => number
          ) => {
            subSpies.push(subscribe)
            return getSnapshot()
          },
        }))
        const reenableNow = await import('@/hooks/use-now')
        subSpies.length = 0
        refCursor = 0
        const tDisabled = reenableNow.useNow(30_000, false)
        vi.advanceTimersByTime(20_000)
        refCursor = 0
        const tReenabled = reenableNow.useNow(30_000, true)
        expect(tReenabled).toBe(tDisabled + 20_000)

        const unsubA = subSpies[subSpies.length - 1](() => {})
        vi.advanceTimersByTime(20_000)
        const joinSubIdx = subSpies.length
        refCursor = 100
        reenableNow.useNow(30_000, true)
        const unsubB = subSpies[joinSubIdx](() => {})
        refCursor = 100
        const joinedSnapshot = reenableNow.useNow(30_000, true)
        expect(joinedSnapshot).toBe(tReenabled + 20_000)
        unsubA()
        unsubB()
        expect(reenableNow.activeSharedClockCount()).toBe(0)
      } finally {
        vi.resetModules()
        vi.doUnmock('react')
      }
    } finally {
      useNowSpy.mockRestore()
      setIntervalSpy.mockRestore()
      clearIntervalSpy.mockRestore()
      vi.useRealTimers()
    }
  })
})
