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
import { useCreateExit } from './create-exit-field'
import {
  buildVmRecentEvents,
  quotaEvidence,
  windowSample,
} from './detail-events'
import { VmDetailBody, VmDetailPage } from './detail-page'
import { keepFocusOnDisable } from './dialog-focus'
import { VmListEmptyState, VmListPage } from './list-page'
import {
  geminiCragSubscriptionQueryOptions,
  officialCcBootstrapQueryOptions,
  vmSeedQueryOptions,
  vmSeedUploadLogQueryOptions,
} from './queries'
import { VmActionMenu } from './vm-action-menu'
import { VmActionsProvider } from './vm-actions-provider'
import { VmRowDetail } from './vm-row-detail'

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
  navigateSpy: vi.fn(),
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
  AlertDialogTrigger: ({ children }: { children?: ReactNode }) => (
    <>{children}</>
  ),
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
    DropdownMenuCheckboxItem: ({
      children,
      checked,
    }: React.ComponentProps<typeof actual.DropdownMenuCheckboxItem>) => (
      <div role='menuitemcheckbox' aria-checked={checked === true}>
        {children}
      </div>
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

  // 离开列表页再回来（槽位详情的「虚拟机列表」、浏览器后退），视图接着上次离开时的样子：
  // 搜索词、状态、厂牌页签、供应商、页码、排序都从 sessionStorage 里存下的那份恢复。
  describe('VM list view restore', () => {
    const pad = (n: number) => String(n).padStart(2, '0')
    const ids = (from: number, to: number) =>
      Array.from({ length: to - from + 1 }, (_, i) => `vm-${pad(from + i)}`)
    // 50 台：vm-01..25 是 GPT，vm-26..50 是 Claude；vm-03 不可用（默认排序沉底）；
    // vm-10、vm-27 挂了号商 vendor-b。
    const items = Array.from({ length: 50 }, (_, i) => ({
      id: `vm-${pad(i + 1)}`,
      name: `slot-${pad(i + 1)}`,
      platform: i < 25 ? 'openai' : 'anthropic',
      availability_state: i === 2 ? 'unavailable' : ('available' as const),
      ...([9, 26].includes(i) ? { supplier_id: 'vendor-b' } : {}),
    }))
    const blank = {
      q: '',
      filter: 'all',
      kind: 'all',
      supplierFilter: 'all',
      page: 1,
      sort: 'default',
      dir: 'asc',
    }
    function renderSaved(saved: Record<string, unknown> | null) {
      const store = new Map<string, string>()
      if (saved) {
        store.set('kin.vm.list-view-state:alice', JSON.stringify(saved))
      }
      vi.stubGlobal('window', {
        sessionStorage: { getItem: (k: string) => store.get(k) ?? null },
      })
      vi.stubGlobal('localStorage', {
        getItem: (k: string) => (k === 'kin_console_user' ? 'alice' : null),
      })
      detailHarness.inputs.length = 0
      const client = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      })
      client.setQueryData(['panel', 'me'], { role: 'admin' })
      client.setQueryData(['panel', 'vms'], { items })
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmListPage />
        </QueryClientProvider>
      )
      return {
        html,
        rows: [...html.matchAll(/展开 (vm-\d+) 明细/g)].map((m) => m[1]),
        search: detailHarness.inputs.find(
          (input) => input.ariaLabel === '搜索槽位'
        )?.value,
      }
    }
    afterEach(() => vi.unstubAllGlobals())

    it('starts from a blank view when nothing was saved', () => {
      const view = renderSaved(null)
      expect(view.search).toBe('')
      expect(view.rows).toHaveLength(20)
      expect(view.rows[0]).toBe('vm-01')
      expect(view.rows).not.toContain('vm-03')
    })

    it('restores the view the user left with', () => {
      const savedWith = (patch: Record<string, unknown>) => ({
        ...blank,
        ...patch,
      })
      const search = renderSaved(savedWith({ q: 'vm-4' }))
      expect(search.search).toBe('vm-4')
      expect(search.rows).toEqual(ids(40, 49))
      expect(renderSaved(savedWith({ filter: 'unavailable' })).rows).toEqual([
        'vm-03',
      ])
      expect(renderSaved(savedWith({ kind: 'gpt' })).rows).toEqual([
        'vm-01',
        'vm-02',
        ...ids(4, 21),
      ])
      expect(
        renderSaved(savedWith({ supplierFilter: 'vendor-b' })).rows
      ).toEqual(['vm-10', 'vm-27'])
      // 第 3 页：默认排序各厂牌独立编号、GPT 排在 Claude 前面，不可用的沉在最底下
      const third = renderSaved(savedWith({ page: 3 }))
      expect(third.rows).toEqual([...ids(42, 50), 'vm-03'])
      expect(third.html).toContain('共 50 个 · 3 / 3')
      // 「编号顺序」先比厂牌再比各家自己的编号，降序就是 GPT 从 vm-25 往回排
      const newest = renderSaved(savedWith({ sort: 'slot', dir: 'desc' }))
      expect(newest.rows.slice(0, 3)).toEqual(['vm-25', 'vm-24', 'vm-23'])
      expect(newest.html).toContain('降序')
    })

    it('keeps the page usable when what was saved is no longer valid', () => {
      const view = renderSaved({
        q: 'vm-4',
        filter: 'gone-with-an-update',
        page: -1,
        sort: 'no-such-sort',
      })
      expect(view.rows).toEqual(ids(40, 49))
      expect(view.html).not.toContain('降序')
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

    expect(findQuery(['panel', 'vm', 'vm-01'])?.refetchInterval).toBe(4_000)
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

  // #4052 (@dumplin233): the desktop entry follows the server's capability, so a
  // Docker-backed GPT slot can host a companion. A GPT slot on host runtime —
  // and an older server that sends no `desktop_supported` at all — must keep
  // the entry hidden rather than offering an entry that 409s `no_container`.
  it('shows the desktop entry in more menu for a GPT slot only when the server reports support', () => {
    const renderDetail = (detail: Record<string, unknown>) => {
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

    // Docker-backed GPT slot, server says supported -> entry is offered.
    expect(renderDetail({ vm: gpt, desktop_supported: true })).toContain(
      '浏览器桌面'
    )
    // Host-runtime GPT slot, server says unsupported -> no entry.
    expect(renderDetail({ vm: gpt, desktop_supported: false })).not.toContain(
      '浏览器桌面'
    )
    // Older server omits the field -> fall back to the pre-#4052 rule.
    expect(renderDetail({ vm: gpt })).not.toContain('浏览器桌面')
    expect(
      renderDetail({
        vm: { id: 'vm-01', name: 'slot-01', platform: 'anthropic' },
      })
    ).toContain('浏览器桌面')
  })

  it('gates hidden account and desktop queries by active tab/dialog while keeping unified desktop queryKey', async () => {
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
    const desktopKey = ['panel', 'vm', 'vm-01', 'desktop']
    const expectDesktopInactive = () => {
      for (const query of recordedQueries) {
        if (JSON.stringify(query.queryKey) === JSON.stringify(desktopKey)) {
          expect(query.enabled).toBe(false)
        }
      }
    }

    recordedQueries.length = 0
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailBody id='vm-01' tab='overview' onTabChange={() => {}} />
      </QueryClientProvider>
    )
    expect(findQuery(['panel', 'vm', 'vm-01', 'official-cc'])?.enabled).toBe(
      false
    )
    expect(findQuery(['panel', 'model-policy', 'anthropic'])?.enabled).toBe(
      false
    )
    expectDesktopInactive()

    recordedQueries.length = 0
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailBody id='vm-01' tab='account' onTabChange={() => {}} />
      </QueryClientProvider>
    )
    expect(findQuery(['panel', 'vm', 'vm-01', 'official-cc'])?.enabled).toBe(
      true
    )
    expect(findQuery(['panel', 'model-policy', 'anthropic'])?.enabled).toBe(
      true
    )
    expectDesktopInactive()

    const desktopCard = vi.spyOn(
      await import('./vm-desktop-card'),
      'VmDesktopCard'
    )
    const panels = vi.spyOn(
      await import('./use-session-panel'),
      'useSessionPanel'
    )
    detailHarness.hooks = { values: [], cursor: 0 }
    const renderOverview = async () => {
      desktopCard.mockClear()
      detailHarness.hooks!.cursor = 0
      detailHarness.menuItems.length = 0
      panels.mockClear()
      recordedQueries.length = 0
      renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmDetailBody id='vm-01' tab='overview' onTabChange={() => {}} />
        </QueryClientProvider>
      )
      // SSR 没有 portal 宿主，直接渲染详情传给会话面板的真实元素。
      const desktop = panels.mock.calls.find(([child]) => {
        const panel = (
          child as ReactElement<{
            children?: ReactElement<{ active?: boolean }>
          }> | null
        )?.props.children
        return typeof panel?.props?.active === 'boolean'
      })?.[0]
      expect(desktop).toBeDefined()
      expect(findQuery(['panel', 'vm', 'vm-01', 'official-cc'])?.enabled).toBe(
        false
      )
      recordedQueries.length = 0
      expect(desktopCard).not.toHaveBeenCalled()
      const stream = await renderToReadableStream(
        <QueryClientProvider client={client}>{desktop}</QueryClientProvider>
      )
      await stream.allReady
      await stream.cancel()
      expect(desktopCard).toHaveBeenCalled()
      expect(desktopCard.mock.lastCall?.[0].vm.id).toBe('vm-01')
      expect(findQuery(['panel', 'vm', 'vm-01', 'official-cc'])).toBeUndefined()
    }
    try {
      await renderOverview()
      expect(findQuery(desktopKey)?.enabled).toBe(false)
      const item = detailHarness.menuItems.find(
        ({ label }) => label === '浏览器桌面'
      )
      expect(item?.onSelect).toBeDefined()
      item?.onSelect?.()
      await renderOverview()
      expect(findQuery(desktopKey)?.enabled).toBe(true)
    } finally {
      detailHarness.hooks = null
      desktopCard.mockRestore()
      panels.mockRestore()
    }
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

    client.setQueryData(['panel', 'gemini-environments'], {
      available: true,
      environments: [],
    })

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

  it('requires typing the slot ID before deleting from VmDetailBody and disables confirm while isLoading', () => {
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
      vm: { id: 'vm-01', name: 'slot-01' },
    })
    detailHarness.hooks = { values: [], cursor: 0 }

    const renderDetail = () => {
      detailHarness.hooks!.cursor = 0
      detailHarness.confirmDialogs.length = 0
      detailHarness.buttonClicks.length = 0
      detailHarness.menuItems.length = 0
      detailHarness.inputs.length = 0
      detailHarness.mutations.length = 0
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmDetailBody id='vm-01' tab='overview' onTabChange={() => {}} />
        </QueryClientProvider>
      )
    }

    try {
      renderDetail()
      const deleteTrigger = detailHarness.menuItems.find(
        (b) => b.label === '删除槽位'
      )
      expect(deleteTrigger).toBeDefined()
      deleteTrigger?.onSelect?.()
      expect(apiMock).not.toHaveBeenCalled()

      renderDetail()
      const dialogBeforeId = detailHarness.confirmDialogs.find(
        (d) => d.title === '删除 vm-01'
      )
      expect(dialogBeforeId?.open).toBe(true)
      expect(dialogBeforeId?.disabled).toBe(true)
      dialogBeforeId?.handleConfirm?.()
      expect(apiMock).not.toHaveBeenCalled()

      // Typing a mismatched ID keeps confirm disabled
      const idInput = detailHarness.inputs.find(
        (i) => i.ariaLabel === '确认 ID'
      )
      expect(idInput).toBeDefined()
      idInput?.onChange?.({ target: { value: 'wrong-id' } })
      renderDetail()
      expect(
        detailHarness.confirmDialogs.find((d) => d.title === '删除 vm-01')
          ?.disabled
      ).toBe(true)

      // Typing the exact slot ID enables confirm and triggers DELETE on confirm
      detailHarness.inputs
        .find((i) => i.ariaLabel === '确认 ID')
        ?.onChange?.({ target: { value: 'vm-01' } })
      renderDetail()
      const dialogAfterId = detailHarness.confirmDialogs.find(
        (d) => d.title === '删除 vm-01'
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
      const pendingHtml = renderDetail()
      const pendingDialog = detailHarness.confirmDialogs.find(
        (d) => d.title === '删除 vm-01'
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

// 浅渲染继续核对最内层的 ConfirmDialog，覆盖模板转发的危险样式和对象标识。
async function renderVmConfirmation(
  element: ReactElement<Record<string, unknown>>
) {
  const { VmConfirmDialog } = await import('./vm-confirm-dialog')
  expect(element.type).toBe(VmConfirmDialog)
  const dialog = VmConfirmDialog(
    element.props as React.ComponentProps<typeof VmConfirmDialog>
  )
  expect(dialog.type).toBe(
    (await import('@/components/confirm-dialog')).ConfirmDialog
  )
  expect(dialog.props.destructive).toBe(true)
  expect(dialog.props.title).toContain('vm-01')
  return dialog
}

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
          // 沿用 main.tsx 全局重试策略：非 401 重试 1 次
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

      // 2500ms 触发首次轮询，连遇两次 503（1000ms 重试）耗尽全局重试 -> 进入 isError 但缓存仍为 running
      await vi.advanceTimersByTimeAsync(2500)
      await vi.advanceTimersByTimeAsync(1000)
      expect(apiMock).toHaveBeenCalledTimes(3)
      expect(observer.getCurrentResult().isError).toBe(true)
      expect(observer.getCurrentResult().data?.status?.status).toBe('running')

      // 再过 2500ms 真实轮询计时器仍触发并恢复为终态 ok，随后自动停表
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

      // 1. 未访问账号页签（enabled=false）：零请求
      await h.flush({ vmId: 'vm-01', enabled: false })
      expect(h.apiMock).not.toHaveBeenCalled()
      expect(h.latestBootstrapQueryOpts()?.enabled).toBe(false)

      // 2. 切入账号页签（enabled=true），观测到 running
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

      // 3. 切回概览页签（enabled=false）：因为已观测到 running，仍保持 enabled=true 跟踪
      await h.flush({ vmId: 'vm-01', enabled: false })
      expect(h.latestBootstrapQueryOpts()?.enabled).toBe(true)
      expect(intervalFn(q)).toBe(2500)

      // 4. 真实 2.5s 轮询计时器触发下一次请求返回终态 ok：发完成提示、失效详情/概览、停止轮询并关闭查询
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

      // 1. 打开账号页签，旧状态为 ok
      await h.flush({ vmId: 'vm-01', enabled: true })
      await h.advancePoll(0, { vmId: 'vm-01', enabled: true })
      expect(h.toastMock.success).not.toHaveBeenCalled()

      // 2. 点击「重新执行官方初装」，POST 尚未返回时就切走页签（enabled=false）
      const buttons = h.findButtons(
        h.getTree(),
        (el) => typeof el.props?.onClick === 'function'
      )
      const runBtn = buttons[0]
      expect(runBtn).toBeDefined()
      ;(runBtn.props.onClick as () => void)()
      await h.flush({ vmId: 'vm-01', enabled: false })
      expect(h.latestBootstrapQueryOpts()?.enabled).toBe(true)

      // 3. POST 返回已排队，随后 GET 读到 running，再由真实 2.5s 轮询读到 ok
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

      // 4. 终态 ok 后提示并停止轮询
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

      // 1. 打开账号页签：旧 GET 开始并在途（尚未返回）
      await h.flush({ vmId: 'vm-01', enabled: true })
      expect(getCount).toBe(1)

      // 2. 旧 GET 尚在途时点击执行，随后切回概览（enabled=false）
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

      // 3. POST 返回 scheduled: true，但新 GET 尚未返回，按钮仍应禁用且不会跳过状态读取
      resolvePost({ scheduled: true })
      await h.advancePoll(0, { vmId: 'vm-01', enabled: false })
      expect(getCount).toBe(2)
      expect(findRunBtn().props.disabled).toBe(true)
      expect(h.toastMock.success).toHaveBeenCalledTimes(1)
      expect(h.toastMock.success).toHaveBeenCalledWith(
        '已排入官方初装，正在跟踪进度'
      )

      // 4. 提交前的旧 GET 晚于 POST 返回 ok/OLD：不得触发旧任务完成提示或停止跟踪
      resolveOldGet({ status: { status: 'ok', subscription_type: 'OLD' } })
      await h.advancePoll(0, { vmId: 'vm-01', enabled: false })
      expect(h.toastMock.success).toHaveBeenCalledTimes(1)
      expect(h.latestBootstrapQueryOpts()?.enabled).toBe(true)
      expect(findRunBtn().props.disabled).toBe(true)

      // 5. 提交后的新 GET 返回 running，下一轮 2.5s 轮询返回 ok/NEW：只提示一次新任务终态并停止轮询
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

        // 1. 账号页读取到 running，随后切回概览（enabled=false）
        await h.flush({ vmId: 'vm-01', enabled: true })
        await h.advancePoll(0, { vmId: 'vm-01', enabled: true })
        await h.flush({ vmId: 'vm-01', enabled: false })
        expect(h.latestBootstrapQueryOpts()?.enabled).toBe(true)

        // 2. 2500ms 轮询遇连续两次 503（1000ms 重试耗尽）-> 展示读取失败、保持跟踪、刷新按钮可用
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

        // 3. 下一次 2500ms 轮询恢复并返回终态 ok/error -> 提示终态、失效详情/概览、清除读取失败并停止轮询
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

  it('registers zero cache observers in VmActionsProvider when slots are provided and navigates directly on openDetail', async () => {
    const mountWithSlots = async (
      slots?: Array<{ id: string; name?: string }>
    ) => {
      detailHarness.navigateSpy.mockReset()
      const h = await setupStatefulQueryHarness()
      h.client.setQueryData(['panel', 'me'], { role: 'admin' })
      h.client.setQueryData(['panel', 'vms'], {
        items: [{ id: 'vm-cache', name: 'from-cache' }],
      })
      const { VmActionsProvider } = await import('./vm-actions-provider')
      try {
        const tree = h.render(VmActionsProvider, { slots, children: null })
        const ctxEl = tree as ReactElement<{
          value: { openDetail: (vm: { id: string }) => void }
        }>
        ctxEl.props.value.openDetail({ id: 'vm-external' })
        const observers =
          h.client
            .getQueryCache()
            .find({ queryKey: ['panel', 'vms'] })
            ?.getObserversCount() ?? 0
        return {
          observers,
          navCalls: detailHarness.navigateSpy.mock.calls.slice(),
        }
      } finally {
        h.unmount()
      }
    }

    const withExternal = await mountWithSlots([
      { id: 'vm-external', name: 'from-prop' },
    ])
    expect(withExternal.observers).toBe(0)
    expect(withExternal.navCalls).toEqual([
      [{ to: '/vm/$id', params: { id: 'vm-external' } }],
    ])

    const withoutExternal = await mountWithSlots(undefined)
    expect(withoutExternal.observers).toBe(1)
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
    /** 提交一次，返回「已创建」提示上的按钮。 */
    const createdToastAction = async () => {
      h.toastMock.success.mockClear()
      detailHarness.navigateSpy.mockClear()
      latestDraft.create.mutate()
      await vi.waitFor(() =>
        expect(h.toastMock.success).toHaveBeenCalledTimes(1)
      )
      // 提示出现时还停在原页：去不去详情由用户点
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
      // 槽已经建出来了，开机失败也要能点过去看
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

  it('ignores only the generated export timestamps when comparing JSON drafts', async () => {
    const { exportBaseline } = await import('./use-json-draft')
    const credential = (time: string) => ({
      source: 'oauth',
      export: {
        exported_at: time,
        account: { exported_at: 'saved', token: 'a' },
      },
    })
    const pack = (time: string) => ({
      exported_at: time,
      credential: credential(time),
      other: { exported_at: 'saved' },
    })
    const original = pack('first')
    const baseline = exportBaseline(original, 'package')
    expect(exportBaseline(credential('first'), 'credential')).toBe(
      exportBaseline(credential('next'), 'credential')
    )
    expect(baseline).toBe(exportBaseline(pack('next'), 'package'))
    expect(original).toEqual(pack('first'))
    const changed = pack('next')
    changed.credential.export.account.token = 'b'
    expect(exportBaseline(changed, 'package')).not.toBe(baseline)
    expect(exportBaseline(changed.credential, 'credential')).not.toBe(
      exportBaseline(credential('first'), 'credential')
    )
    expect(
      exportBaseline(
        { ...original, other: { exported_at: 'changed' } },
        'package'
      )
    ).not.toBe(baseline)
  })

  it('keeps the original owner-derived supplier ID with the edited name until explicitly reloaded', async () => {
    const h = await setupStatefulQueryHarness()
    const write = vi
      .spyOn(
        await import('@/features/import/gemini-operations'),
        'useGeminiWrite'
      )
      .mockReturnValue(undefined)
    const { SupplierTagDialog } =
      await import('@/features/afo/supplier-tag-dialog')
    const render = (owner: string, open = true) =>
      h.render(SupplierTagDialog, {
        vm: { id: 'cc-01', owner_user_id: owner },
        slotDialog: true,
        preserveDraft: true,
        open,
        onOpenChange: vi.fn(),
      })
    type Element = ReactElement<{
      id?: string
      value?: string
      children?: ReactNode
      disabled?: boolean
      onClick?: () => void
      onChange?: (event: { target: { value: string } }) => void
    }>
    function get(node: ReactNode, label: string): Element['props'] | undefined {
      if (Array.isArray(node))
        return node.map((child) => get(child, label)).find(Boolean)
      const props = (node as Element | null)?.props
      if (!props) return
      if (props.id === label || props.children === label) return props
      return get(props.children, label)
    }
    try {
      const initial = render('bob')
      expect(get(initial, 'afo-supplier-id')?.value).toBe('bob')
      get(initial, 'afo-supplier-name')?.onChange?.({
        target: { value: 'BobName' },
      })
      get(render('bob'), 'afo-supplier-email')?.onChange?.({
        target: { value: 'bob@example.test' },
      })
      render('alice', false)
      const stale = render('alice')
      expect(get(stale, 'afo-supplier-id')?.value).toBe('bob')
      expect(get(stale, 'afo-supplier-name')?.value).toBe('BobName')
      expect(get(stale, 'afo-supplier-email')?.value).toBe('bob@example.test')
      expect(get(stale, '保存标记')?.disabled).toBe(true)
      get(stale, '保存标记')?.onClick?.()
      expect(h.client.isMutating()).toBe(0)
      get(stale, '放弃旧草稿并载入最新标记')?.onClick?.()
      const latest = render('alice')
      expect(get(latest, 'afo-supplier-id')?.value).toBe('alice')
      expect(get(latest, 'afo-supplier-name')?.value).toBe('')
      expect(get(latest, 'afo-supplier-email')?.value).toBe('')
    } finally {
      write.mockRestore()
      h.unmount()
    }
  })

  it.each([
    ['other', 'source'],
    ['account', 'new source'],
  ])(
    'expires JSON drafts on account or source replacement (%s, %s)',
    async (account, source) => {
      const h = await setupStatefulQueryHarness()
      const { useJsonDraft } = await import('./use-json-draft')
      const drafts = new Map()
      function Host({ account, source }: { account: string; source: string }) {
        const draft = useJsonDraft(
          drafts,
          'vm',
          { id: 'vm', key: account },
          source,
          source
        )
        return (
          <button
            disabled={draft.expired}
            onClick={() => draft.setDraft('edited')}
          >
            {draft.text}
          </button>
        )
      }
      const render = (account: string, source: string) =>
        (
          h.render(Host, { account, source }) as ReactElement<{
            children: string
            disabled: boolean
            onClick: () => void
          }>
        ).props
      try {
        render('account', 'source').onClick()
        expect(render('account', 'source').children).toBe('edited')
        expect(render(account, source)).toMatchObject({
          children: source,
          disabled: true,
        })
        expect(drafts.get('vm')).toBe('expired')
        expect(render('account', 'source').disabled).toBe(true)
      } finally {
        h.unmount()
      }
    }
  )

  it('settles a late owner receipt without locking or closing the next assignment', async () => {
    const h = await setupStatefulQueryHarness()
    h.client.setQueryData(['panel', 'me'], { role: 'admin' })
    const { VmActionsProvider } = await import('./vm-actions-provider')
    const { VmAssignOwnerDialog } = await import('./vm-assign-owner-dialog')
    const first = { id: 'cc-02' },
      second = { id: 'gpt-01' }
    const render = (slots = [first, second]) =>
      h.render(VmActionsProvider, { slots, children: null }) as ReactElement<{
        value: { openAssignOwner: (vm: typeof first) => void }
        children: ReactNode[]
      }>
    const assignment = (tree: ReturnType<typeof render>) => {
      const elements = tree.props.children.flatMap(
        (node) =>
          (node as ReactElement<{ children: ReactNode[] }> | null)?.props
            ?.children ?? []
      )
      return (
        elements.find(
          (node) => (node as ReactElement)?.type === VmAssignOwnerDialog
        ) as ReactElement<React.ComponentProps<typeof VmAssignOwnerDialog>>
      ).props
    }
    let finish!: (response: unknown) => void
    h.apiMock.mockImplementation(
      () =>
        new Promise((resolve) => {
          finish = resolve
        })
    )
    try {
      render().props.value.openAssignOwner(first)
      const original = assignment(render())
      original.onConfirm('alice')
      original.onConfirm('alice')
      await vi.waitFor(() => expect(h.apiMock).toHaveBeenCalledTimes(1))
      render([second]).props.value.openAssignOwner(second)
      expect(assignment(render([second]))).toMatchObject({
        vm: second,
        open: true,
        pending: false,
      })
      finish({ vm: { id: 'receipt-owner' } })
      await vi.waitFor(() => expect(h.client.isMutating()).toBe(0))
      expect(h.toastMock.success).toHaveBeenCalledWith(
        expect.stringContaining('receipt-owner')
      )
      expect(assignment(render([second]))).toMatchObject({
        vm: second,
        open: true,
        pending: false,
      })
    } finally {
      h.unmount()
    }
  })

  it('deduplicates each detail job until its own settlement and tracks every pending write', async () => {
    const h = await setupStatefulQueryHarness()
    const { useVmWrite } = await import('./use-vm-write')
    const finish = new Map<string, () => void>()
    const request = vi.fn(
      (key: string) => new Promise<void>((resolve) => finish.set(key, resolve))
    )
    function Host({ path }: { path: string }) {
      const write = useVmWrite('source', (key: string) => key, {
        mutationFn: request,
        lockKey: (key) => key,
      })
      return <button onClick={() => write.mutateAsync(path)} />
    }
    const submit = (path: string) => {
      const button = h.render(Host, { path }) as ReactElement<{
        onClick: () => Promise<void>
      }>
      return button.props.onClick
    }
    const pending = () =>
      h.client.isMutating({ predicate: (m) => m.meta?.vmWrite === 'source' })
    const probeClick = submit('/probe')
    const probe = probeClick()
    await expect(probeClick()).rejects.toThrow('操作正在进行')
    const stopClick = submit('/stop')
    const stop = stopClick()
    await expect(stopClick()).rejects.toThrow('操作正在进行')
    expect(pending()).toBe(2)
    expect(request.mock.calls.map(([path]) => path)).toEqual([
      '/probe',
      '/stop',
    ])
    finish.get('/stop')!()
    await stop
    expect(pending()).toBe(1)
    await expect(submit('/probe')()).rejects.toThrow('操作正在进行')
    const retry = submit('/stop')()
    await vi.waitFor(() => expect(request).toHaveBeenCalledTimes(3))
    finish.get('/probe')!()
    await probe
    expect(pending()).toBe(1)
    finish.get('/stop')!()
    await retry
    expect(pending()).toBe(0)
    h.unmount()
  })

  it('keeps a submitted VM write in the cache and reports the receipt after unmount', async () => {
    const h = await setupStatefulQueryHarness()
    const { useVmWrite } = await import('./use-vm-write')
    let finish!: (value: { vm: { id: string } }) => void
    const request = vi.fn(
      () =>
        new Promise<{ vm: { id: string } }>((resolve) => {
          finish = resolve
        })
    )
    function Host() {
      const write = useVmWrite('source', '分配给租户', { mutationFn: request })
      return <button onClick={() => write.mutate()}>分配</button>
    }
    const button = h.render(Host, {}) as ReactElement<{ onClick: () => void }>
    button.props.onClick()
    button.props.onClick()
    await vi.waitFor(() => expect(request).toHaveBeenCalledTimes(1))
    h.unmount()
    const filters = {
      predicate: (m: { meta?: Record<string, unknown> }) =>
        m.meta?.vmWrite === 'source',
    }
    expect(h.client.isMutating(filters)).toBe(1)
    finish({ vm: { id: 'receipt' } })
    await vi.waitFor(() => expect(h.client.isMutating(filters)).toBe(0))
    expect(h.toastMock.success).toHaveBeenCalledWith(
      '槽位 receipt · 分配给租户成功。'
    )
  })

  it('invalidates an open confirmation even when the original value later returns', async () => {
    const h = await setupStatefulQueryHarness()
    const { useBoundConfirm } = await import('./use-vm-write')
    function Host({ proxy }: { proxy: string }) {
      const [open, setOpen] = useBoundConfirm(['vm-01', proxy])
      return (
        <button aria-expanded={open} onClick={() => setOpen(true)}>
          解绑
        </button>
      )
    }
    const render = (proxy: string) =>
      (
        h.render(Host, { proxy }) as ReactElement<{
          onClick: () => void
          'aria-expanded': boolean
        }>
      ).props
    try {
      render('a').onClick()
      expect(render('a')['aria-expanded']).toBe(true)
      expect(render('b')['aria-expanded']).toBe(false)
      expect(render('a')['aria-expanded']).toBe(false)
      expect(h.toastMock.warning).toHaveBeenCalledTimes(1)
    } finally {
      h.unmount()
    }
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

      // 请求失败后释放锁并展示错误，可再次确认重试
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

  it('keeps keyboard navigation, quick look, page selection and vendor changes independent', async () => {
    const h = await setupStatefulQueryHarness()
    const openDetail = vi.fn()
    vi.doMock('./vm-actions-context', () => ({
      useVmActions: () => ({ openDetail }),
    }))
    class FocusTarget {
      focus = vi.fn()
      closest(selector: string) {
        return selector.includes('data-vm-name') ? this : null
      }
    }
    vi.stubGlobal('Element', FocusTarget)
    try {
      const { VmListPage } = await import('./list-page')
      const { VmTable } = await import('./vm-list-table')
      const { VmListToolbar } = await import('./vm-list-toolbar')
      const { VmBatchBar } = await import('./vm-batch-bar')
      const { Tabs } = await import('@/components/ui/tabs')
      const items = Array.from({ length: 42 }, (_, i) => ({
        id: `v-${i + 1}`,
        slot_seq: i + 1,
        platform: i === 41 ? 'openai' : 'anthropic',
        availability_state: 'available',
      }))
      h.client.setQueryData(['panel', 'me'], { role: 'admin' })
      h.client.setQueryData(['panel', 'vms'], { items })
      h.apiMock.mockResolvedValue({ items })
      let page: ReactNode
      const view = () =>
        h.render(() => {
          page = VmListPage()
          const table = findNodes(page, (el) => el.type === VmTable)[0]
          return VmTable(table.props as React.ComponentProps<typeof VmTable>)
        }, {})
      let tree = view()
      const find = (prop: string, value: unknown, index = 0) =>
        findNodes(tree, (el) => el.props?.[prop] === value)[index].props
      const selected = () =>
        (
          findNodes(page, (el) => el.type === VmBatchBar)[0].props
            .selectedVms as typeof items
        ).map((vm) => vm.id)
      const click = (props: Record<string, unknown>) =>
        (props.onClick as (event: object) => void)({ shiftKey: false })
      const togglePage = (next: boolean) =>
        (
          find('aria-label', '全选本页槽位').onCheckedChange as (
            checked: boolean
          ) => void
        )(next)
      const names = [new FocusTarget(), new FocusTarget()]
      const eye = new FocusTarget()
      const key = (key: string, index = 0, shiftKey = false) => {
        const ref = find('role', 'table').ref as { current: unknown }
        ref.current = {
          querySelectorAll: () => names,
          scrollIntoView: vi.fn(),
          focus: vi.fn(),
        }
        const event = {
          key,
          shiftKey,
          preventDefault: vi.fn(),
          target: names[index],
          currentTarget: { contains: () => true, querySelector: () => eye },
        }
        ;(find('role', 'rowgroup', index).onKeyDown as (event: object) => void)(
          event
        )
        expect(event.preventDefault).toHaveBeenCalled()
      }
      key('ArrowDown')
      expect(names[1].focus).toHaveBeenCalledOnce()
      key('ArrowUp', 1)
      expect(names[0].focus).toHaveBeenCalledOnce()
      click(find('data-quick-look', true))
      tree = view()
      expect(find('data-quick-look', true)['aria-expanded']).toBe(true)
      expect(openDetail).not.toHaveBeenCalled()
      click(find('data-quick-look', true, 1))
      tree = view()
      expect(find('data-quick-look', true)['aria-expanded']).toBe(true)
      expect(find('data-quick-look', true, 1)['aria-expanded']).toBe(true)
      key('Escape')
      tree = view()
      expect(eye.focus).toHaveBeenCalledOnce()
      expect(find('data-quick-look', true)['aria-expanded']).toBe(false)
      expect(find('data-quick-look', true, 1)['aria-expanded']).toBe(true)
      click(find('data-quick-look', true))
      tree = view()
      click(find('children', '全部收起'))
      tree = view()
      expect(find('data-quick-look', true)['aria-expanded']).toBe(false)
      expect(find('data-quick-look', true, 1)['aria-expanded']).toBe(false)
      key('Enter', 0, true)
      expect(openDetail).toHaveBeenCalledExactlyOnceWith(items[0])
      const toolbar = findNodes(page, (el) => el.type === VmListToolbar)[0]
      ;(toolbar.props.onBatch as () => void)()
      tree = view()
      togglePage(true)
      tree = view()
      expect(selected()).toHaveLength(20)
      click(find('children', '下一页'))
      tree = view()
      expect(find('aria-label', '全选本页槽位').checked).toBe(false)
      click(find('aria-label', '选择 v-21'))
      tree = view()
      expect(find('aria-label', '全选本页槽位').checked).toBe('indeterminate')
      expect(selected()).toHaveLength(21)
      expect(find('data-quick-look', true)['aria-expanded']).toBe(false)
      expect(openDetail).toHaveBeenCalledTimes(1)
      click(find('children', '上一页'))
      tree = view()
      togglePage(false)
      tree = view()
      expect(selected()).toEqual(['v-21'])
      const bar = findNodes(page, (el) => el.type === VmBatchBar)[0]
      const controls = VmBatchBar(
        bar.props as React.ComponentProps<typeof VmBatchBar>
      )
      click(
        findNodes(
          controls,
          (el) => el.props?.children === '全选筛选结果 (42)'
        )[0].props
      )
      tree = view()
      expect(selected()).toHaveLength(42)
      const tabs = findNodes(page, (el) => el.type === Tabs)[0]
      ;(tabs.props.onValueChange as (value: string) => void)('gpt')
      tree = view()
      expect(
        findNodes(tree, (el) => el.props?.['data-vm-row'] === true)
      ).toHaveLength(1)
      expect(findNodes(page, (el) => el.type === VmBatchBar)).toHaveLength(0)
      ;(
        findNodes(page, (el) => el.type === VmListToolbar)[0].props
          .onBatch as () => void
      )()
      view()
      expect(selected()).toEqual([])
    } finally {
      h.unmount()
      vi.doUnmock('./vm-actions-context')
    }
  })

  it('restores ConfirmDialog returnFocusRef to the non-last row menu trigger for reset, remove, and recover', async () => {
    const row1Trigger = { id: 'more-vm-01' } as unknown as HTMLElement
    const row2Trigger = { id: 'more-vm-02' } as unknown as HTMLElement
    const vm1: import('@/types/panel-vm').Vm = {
      id: 'vm-01',
      name: 'Alpha',
      restriction: { kind: 'cooldown', until_ms: Date.now() + 60_000 },
    }
    const vm2: import('@/types/panel-vm').Vm = { id: 'vm-02', name: 'Beta' }

    // 1) 验证 VmActionMenu 从非末行传入该行 moreBtnRef.current 给 recover / reset / remove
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

    // 2) 验证 VmActionsProvider + VmListPage 的确认框把 returnFocusRef 绑定到非末行触发按钮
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
      const { VmConfirmDialog } = await import('./vm-confirm-dialog')
      const recoverTree = await renderVmConfirmation(
        findNodes(
          providerTree,
          (el) => el.type === VmConfirmDialog && el.props.open === true
        )[0]
      )
      const recoverDialog = findNodes(
        recoverTree,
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

      const hList = await setupStatefulQueryHarness()
      hList.apiMock.mockResolvedValue({})
      hList.client.setQueryData(['panel', 'me'], { role: 'admin' })
      hList.client.setQueryData(['panel', 'vms'], { items: [vm1, vm2] })
      hList.client.setQueryData(['panel', 'proxies'], { proxies: [] })
      const { ConfirmDialog: ListConfirmDialog } =
        await import('@/components/confirm-dialog')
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
          (el) => el.type === ListConfirmDialog && el.props.open === true
        )[0]
        expect(resetDlg).toBeDefined()
        expect(
          (resetDlg.props.returnFocusRef as { current: unknown })?.current
        ).toBe(row1Trigger)
        ;(resetDlg.props.onOpenChange as (open: boolean) => void)(false)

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
        const { VmDeleteDialog } = await import('./vm-delete-dialog')
        const deletion = findNodes(
          listTree,
          (el) => el.type === VmDeleteDialog
        )[0]
        expect(deletion).toBeDefined()
        const deleteTree = await renderVmConfirmation(
          VmDeleteDialog(
            deletion.props as React.ComponentProps<typeof VmDeleteDialog>
          )
        )
        expect(deleteTree.props.initialFocusRef).toBeDefined()
        const delDlg = findNodes(
          deleteTree,
          (el) => el.type === ListConfirmDialog && el.props.open === true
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

  const findScheduleNodes = (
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

  it('keeps the slot header and supports global dialogs with their own focus and Escape handling', async () => {
    const { VmDialog } = await import('./vm-dialog')
    const content = vi
      .spyOn(await import('@/components/ui/dialog'), 'DialogContent')
      .mockImplementation(({ children }) => <div>{children}</div>)
    const props = {
      open: true,
      title: '操作',
      onOpenChange: vi.fn(),
      children: '正文',
    }
    try {
      const slot = renderToStaticMarkup(
        <VmDialog {...props} vm={{ id: 'vm-01', name: 'Alpha' }} />
      )
      expect(slot).toContain('Alpha')
      expect(slot).toContain('<code>vm-01</code>')
      expect(slot).toContain('关闭')
      expect(slot).not.toMatch(/<button[^>]*disabled=""/)
      expect(content.mock.calls[0][0].onEscapeKeyDown).toBeUndefined()
      const focus = vi.fn()
      const escape = vi.fn()
      const global = renderToStaticMarkup(
        <VmDialog
          {...props}
          description={<strong>全局范围</strong>}
          closeLabel='完成'
          initialFocusRef={{ current: { focus } as unknown as HTMLElement }}
          onEscapeKeyDown={escape}
        />
      )
      expect(global).toContain('<strong>全局范围</strong>')
      expect(global).not.toContain('<code>')
      expect(global).not.toContain('Claude')
      expect(global).toContain('完成')
      const dialog = content.mock.calls[1][0]
      expect(dialog.onEscapeKeyDown).toBe(escape)
      dialog.onOpenAutoFocus?.(new Event('focus'))
      expect(focus).toHaveBeenCalledWith({ preventScroll: true })
      const locked = renderToStaticMarkup(
        <VmDialog
          {...props}
          description='兑换'
          closeLabel='取消'
          closeDisabled
        />
      )
      expect(locked).toMatch(/<button[^>]*disabled=""/)
      expect(locked).toContain('取消')
      expect(locked).not.toContain('inert=""')
      expect(content.mock.calls[2][0].showCloseButton).toBe(false)
      expect(content.mock.calls[2][0]['aria-busy']).toBe(false)
    } finally {
      content.mockRestore()
    }
  })

  it('keeps focus in the dialog only when a disabled control loses it to the body', () => {
    class Control {
      disabled = false
      matches(selector: string) {
        return selector === ':disabled' && this.disabled
      }
    }
    vi.stubGlobal('HTMLElement', Control)
    const target = new Control()
    const body = new Control()
    const ownerDocument = { body, activeElement: body }
    const dialog = Object.assign(new EventTarget(), {
      ownerDocument,
      dataset: { state: 'open' },
      ariaBusy: 'false',
      ariaHidden: 'false',
    })
    const focus = vi.fn()
    const detach = keepFocusOnDisable(dialog as unknown as HTMLElement, {
      current: { focus } as unknown as HTMLButtonElement,
    })
    const blur = (relatedTarget: Control | null = null) => {
      const event = new Event('focusout')
      Object.defineProperties(event, {
        target: { value: target },
        relatedTarget: { value: relatedTarget },
      })
      dialog.dispatchEvent(event)
    }
    blur()
    target.disabled = true
    blur(new Control())
    ownerDocument.activeElement = new Control()
    blur()
    ownerDocument.activeElement = body
    dialog.ariaHidden = 'true'
    blur()
    dialog.ariaHidden = 'false'
    dialog.ariaBusy = 'true'
    blur()
    dialog.ariaBusy = 'false'
    dialog.dataset.state = 'closed'
    blur()
    expect(focus).not.toHaveBeenCalled()

    dialog.dataset.state = 'open'
    blur()
    expect(focus).toHaveBeenCalledWith({ preventScroll: true })
    detach()
    blur()
    expect(focus).toHaveBeenCalledTimes(1)
  })

  it('blocks stale GPT imports while reading and retains the last usable draft on read failure', async () => {
    const h = await setupStatefulQueryHarness()
    const { CodexCredentialPanel } = await import('./codex-credential-panel')
    const render = () =>
      h.render(CodexCredentialPanel, { vm: { id: 'vm-b', platform: 'openai' } })
    const field = (id: string) =>
      findScheduleNodes(render(), (el) => el.props.id === id)[0].props
    const select = (name: string, text: () => Promise<string>) => {
      const file = findScheduleNodes(
        render(),
        (el) => el.props.type === 'file'
      )[0]
      ;(file.props.onChange as (event: unknown) => void)({
        target: { files: [{ name, size: 3, text }] },
      })
    }
    const submit = () =>
      findScheduleNodes(
        render(),
        (el) => el.props.children === '导入 GPT OAuth'
      )[0].props
    try {
      const mode = findScheduleNodes(
        render(),
        (el) => el.props.value === 'oauth'
      )[0]
      ;(mode.props.onChange as (value: string) => void)('json')
      ;(field('codex-import-text').onChange as (event: unknown) => void)({
        target: { value: 'OLD' },
      })
      select('broken.json', async () => {
        throw new Error('mock')
      })
      await Promise.resolve()
      expect(field('codex-import-text').value).toBe('OLD')
      expect(JSON.stringify(render())).toContain('文件读取失败')
      const oldClick = submit().onClick as () => void
      let finish!: (value: string) => void
      select(
        'new.json',
        () =>
          new Promise((resolve) => {
            finish = resolve
          })
      )
      expect(submit().disabled).toBe(true)
      expect(JSON.stringify(render())).toContain('new.json')
      oldClick()
      await Promise.resolve()
      expect(h.apiMock).not.toHaveBeenCalled()
      finish('NEW')
      await Promise.resolve()
      expect(submit().disabled).toBe(false)
      select('bad.json', async () => {
        throw new Error('mock')
      })
      await Promise.resolve()
      expect(JSON.stringify(render())).toContain('文件读取失败')
      expect(JSON.stringify(render())).toContain('new.json')
      expect(h.apiMock).not.toHaveBeenCalled()
      h.apiMock.mockRejectedValue(new Error('mock import failure'))
      const click = submit().onClick as () => void
      click()
      click()
      await vi.waitFor(() => expect(h.apiMock).toHaveBeenCalledTimes(1))
      expect(h.apiMock).toHaveBeenCalledWith('/api/panel/vms/import', {
        method: 'POST',
        body: JSON.stringify({
          vm_id: 'vm-b',
          type: 'codex',
          mode: 'json',
          auth_json: 'NEW',
        }),
      })
    } finally {
      h.unmount()
    }
  })

  it.each(['test', 'recovery'])(
    'suppresses a cached healthy sample during and after a failed %s recheck',
    async (surface) => {
      const h = await setupStatefulQueryHarness({ retry: false })
      const { TestChatResultCard } = await import('./test-chat-result-card')
      const { default: VmRecoveryPanel } = await import('./vm-recovery-panel')
      const { firstFailingCheck, firstRecoverFailure } =
        await import('./vm-recovery-types')
      const { LifeBuoy } = await import('lucide-react')
      const { VmRecoveryDialog } = await import('./vm-recovery-dialog')
      const vm = { id: 'vm-a' }
      const queryKey = ['panel', 'vm', vm.id, 'diagnose']
      const checked_at = '2026-12-11T10:00:00Z'
      h.client.setQueryDefaults(queryKey, { staleTime: Infinity })
      h.client.setQueryData(queryKey, { ok: true, checked_at, checks: [] })
      const view = () =>
        JSON.stringify(
          surface === 'test'
            ? h.render(TestChatResultCard, {
                bindings: { LifeBuoy, VmRecoveryDialog, firstFailingCheck },
                vm,
                running: false,
                result: {
                  ok: false,
                  status: 503,
                  error: { message: '503 failure' },
                  log: [],
                },
              })
            : h.render(VmRecoveryPanel, {
                vm,
                firstFailingCheck,
                firstRecoverFailure,
              })
        )
      try {
        expect(view()).toContain(checked_at)
        expect(view()).toContain('正常')
        let reject!: (error: Error) => void
        h.apiMock.mockImplementation(
          () =>
            new Promise((_, fail) => {
              reject = fail
            })
        )
        const recheck = h.client.refetchQueries({ queryKey })
        expect(view()).toContain('正在检查')
        expect(view()).not.toContain('正常')
        reject(new Error('MOCK error'))
        await recheck
        expect(h.client.getQueryData(queryKey)).toMatchObject({ ok: true })
        expect(view()).toContain('MOCK error')
        expect(view()).not.toContain('正常')
      } finally {
        h.unmount()
      }
    }
  )

  it.each([
    ['anthropic', 'onModelChange', 'another', 'first'],
    ['anthropic', 'onPromptChange', 'Z', 'hello'],
    ['anthropic', 'onMaxTokensChange', 128, 8192],
    ['openai', 'onReasoningEffortChange', 'high', 'medium'],
  ] as const)(
    'tracks new schedule edits across visibility changes: %s %s',
    async (platform, field, value, initial) => {
      const h = await setupStatefulQueryHarness()
      const { VmTestSchedule } = await import('./vm-test-schedule')
      const { VmTestParameters } = await import('./detail-test-tab')
      h.client.setQueryData(['panel', 'me'], { role: 'admin' })
      h.client.setQueryData(['panel', 'vm', 'vm-01', 'test-schedule'], {
        schedule: null,
      })
      h.client.setQueryData(['panel', 'test-schedule', 'default'], {
        schedule: null,
      })
      h.apiMock.mockResolvedValue({ schedule: null })
      const renderPlan = (active: boolean) =>
        h.render(VmTestSchedule, {
          vm: { id: 'vm-01', platform } as never,
          models: [{ id: 'first' }, { id: 'another' }],
          active,
        })
      const dirty = (tree: ReactNode) =>
        findScheduleNodes(tree, (el) => el.props.children === '未保存').length >
        0
      try {
        const tree = renderPlan(true)
        expect(dirty(tree)).toBe(false)
        const [params] = findScheduleNodes(
          tree,
          (el) => el.type === VmTestParameters
        )
        const edit = params.props[field] as (next: string | number) => void
        edit(value)
        expect(dirty(renderPlan(true))).toBe(true)
        renderPlan(false)
        expect(h.seenQueryOpts.slice(-2)).toMatchObject([
          { enabled: false, refetchInterval: false },
          { enabled: false },
        ])
        expect(dirty(renderPlan(true))).toBe(true)
        edit(initial)
        expect(dirty(renderPlan(true))).toBe(false)
      } finally {
        h.unmount()
      }
    }
  )

  it.each([
    ['untouched', false, '保存计划', false],
    ['edited then reset', true, '重置草稿', false],
    ['edited then rebuilt', true, '重建并启用', true],
    ['edited then paused', true, '重建为暂停计划', false],
    ['never saved', true, '保存计划', false],
  ] as const)(
    'reconciles an empty schedule after reopen: %s',
    async (scenario, edited, action, expectedEnabled) => {
      const h = await setupStatefulQueryHarness()
      const { VmTestSchedule } = await import('./vm-test-schedule')
      const { VmTestParameters } = await import('./detail-test-tab')
      const { TimezonePicker } = await import('./timezone-picker')
      const { Button } = await import('@/components/ui/button')
      const key = ['panel', 'vm', 'vm-01', 'test-schedule']
      const existing = scenario !== 'never saved'
      const original = {
        enabled: true,
        frequency: 'weekly',
        weekdays: [2],
        time: '11:00',
        timezone: 'Asia/Shanghai',
        mode: 'preheat',
        auto_renew: true,
        model: 'old',
        prompt: 'E',
        max_tokens: 128,
      }
      h.client.setQueryData(['panel', 'me'], { role: 'admin' })
      h.client.setQueryData(key, { schedule: existing ? original : null })
      h.client.setQueryData(['panel', 'test-schedule', 'default'], {
        schedule: null,
      })
      let server = existing ? original : null
      h.apiMock.mockImplementation(async (path, options) => {
        if (path.endsWith('/default')) return { schedule: null }
        if (options?.method === 'PUT') server = JSON.parse(options.body)
        return { schedule: server }
      })
      const render = (active = true) => {
        const tree = h.render(VmTestSchedule, {
          vm: { id: 'vm-01' } as never,
          models: [{ id: 'first' }],
          active,
        })
        const [params] = findScheduleNodes(
          tree,
          (el) => el.type === VmTestParameters
        )
        const [toggle] = findScheduleNodes(
          tree,
          (el) => el.props['aria-label'] === '启用定时测试'
        )
        const [timezone] = findScheduleNodes(
          tree,
          (el) => el.type === TimezonePicker
        )
        const buttons = findScheduleNodes(tree, (el) => el.type === Button)
        return {
          params: params.props,
          enabled: toggle.props.checked,
          toggle: toggle.props.onCheckedChange as (checked: boolean) => void,
          setZone: timezone.props.onChange as (zone: string) => void,
          dirty:
            findScheduleNodes(tree, (el) => el.props.children === '未保存')
              .length > 0,
          deleted:
            findScheduleNodes(
              tree,
              (el) =>
                el.props.role === 'alert' &&
                JSON.stringify(el.props.children).includes('原计划已被删除')
            ).length > 0,
          button: (label: string) =>
            buttons.find((el) =>
              JSON.stringify(el.props.children).includes(label)
            )?.props,
        }
      }
      try {
        render()
        const initial = render()
        expect(initial.enabled).toBe(existing)
        if (edited) (initial.params.onPromptChange as (s: string) => void)('Z')
        render(false)
        server = null
        h.client.setQueryData(key, { schedule: null })
        render()
        render(false)
        const reopened = render()
        expect(reopened).toMatchObject({
          enabled: existing && edited,
          dirty: edited,
          deleted: existing && edited,
          params: {
            model: existing && edited ? 'old' : 'first',
            prompt: edited ? 'Z' : 'hello',
            maxTokens: existing && edited ? 128 : 8192,
          },
        })
        if (existing && edited) {
          expect(reopened.button('保存计划')).toBeUndefined()
          expect(reopened.button('同步到全部槽')?.disabled).toBe(true)
          expect(reopened.button('同步到本槽')?.disabled).toBe(true)
          if (action === '重置草稿')
            (reopened.button(action)?.onClick as () => void)()
          if (action === '重建为暂停计划') reopened.toggle(false)
        }
        render().setZone('Asia/Tokyo')
        const rebuild = action.startsWith('重建')
        const save = render().button(rebuild ? action : '保存计划')
        expect(save?.disabled).toBe(false)
        ;(save?.onClick as () => void)()
        await vi.waitFor(() =>
          expect(server).toMatchObject({
            enabled: expectedEnabled,
            timezone: 'Asia/Tokyo',
            model: rebuild ? 'old' : 'first',
            prompt: rebuild || !existing ? 'Z' : 'hello',
            max_tokens: rebuild ? 128 : 8192,
            mode: rebuild ? 'preheat' : 'test',
            auto_renew: rebuild,
            frequency: rebuild ? 'weekly' : 'daily',
          })
        )
        expect(render().deleted).toBe(false)
      } finally {
        h.unmount()
      }
    }
  )

  it('locks a pending plan across reopen and only advances the saved baseline on success', async () => {
    const h = await setupStatefulQueryHarness()
    const { VmTestSchedule } = await import('./vm-test-schedule')
    const { VmTestParameters } = await import('./detail-test-tab')
    const { Button } = await import('@/components/ui/button')
    const key = ['panel', 'vm', 'vm-01', 'test-schedule']
    const schedule = {
      enabled: true,
      frequency: 'daily',
      time: '09:00',
      timezone: 'Asia/Shanghai',
      model: 'first',
      prompt: 'E',
      max_tokens: 128,
    }
    h.client.setQueryData(['panel', 'me'], { role: 'admin' })
    h.client.setQueryData(key, { schedule })
    h.client.setQueryData(['panel', 'test-schedule', 'default'], {
      schedule: null,
    })
    let finish!: () => void
    const pending = new Promise<void>((resolve) => {
      finish = resolve
    })
    let saved = schedule
    h.apiMock.mockImplementation(async (_path, options) => {
      if (options?.method === 'PUT') {
        await pending
        saved = JSON.parse(options.body)
      }
      return { schedule: saved }
    })
    const renderPlan = (active = true) => {
      const tree = h.render(VmTestSchedule, {
        vm: { id: 'vm-01' } as never,
        models: [{ id: 'first' }],
        active,
      })
      const [params] = findScheduleNodes(
        tree,
        (el) => el.type === VmTestParameters
      )
      const [save] = findScheduleNodes(
        tree,
        (el) =>
          el.type === Button &&
          JSON.stringify(el.props.children).includes('保存计划')
      )
      return {
        params: params.props,
        save: save.props.onClick as () => void,
        dirty:
          findScheduleNodes(tree, (el) => el.props.children === '未保存')
            .length > 0,
      }
    }
    try {
      renderPlan()
      const edit = renderPlan().params.onPromptChange as (value: string) => void
      edit('V')
      renderPlan().save()
      await vi.waitFor(() =>
        expect(h.apiMock).toHaveBeenCalledWith(
          '/api/panel/vms/vm-01/test-schedule',
          expect.objectContaining({ method: 'PUT' })
        )
      )
      renderPlan(false)
      expect(renderPlan().params.disabled).toBe(true)
      // A queued input event can still reach the previous handler after the UI locks.
      edit('W')
      finish()
      await vi.waitFor(() => expect(renderPlan().params.disabled).toBe(false))
      expect(h.client.getQueryData(key)).toMatchObject({
        schedule: { prompt: 'V' },
      })
      expect(renderPlan()).toMatchObject({
        params: { prompt: 'W' },
        dirty: true,
      })
    } finally {
      finish()
      h.unmount()
    }
  })

  it.each(['anthropic', 'openai'])(
    'saves only the timezone change after a temporary %s chat',
    async (platform) => {
      const h = await setupStatefulQueryHarness()
      const codex = platform === 'openai'
      const plan = {
        enabled: true,
        frequency: 'daily',
        time: '09:00',
        timezone: 'Asia/Shanghai',
        model: codex ? 'gpt-scheduled' : 'claude-scheduled',
        prompt: 'SCHEDULED',
        ...(codex ? { reasoning_effort: 'high' } : { max_tokens: 128 }),
      }
      h.client.setQueryData(['panel', 'me'], { role: 'admin' })
      h.client.setQueryData(['panel', 'vm', 'vm-01', 'test-schedule'], {
        schedule: plan,
      })
      h.client.setQueryData(['panel', 'test-schedule', 'default'], {
        schedule: null,
      })
      h.apiMock.mockResolvedValue({ schedule: plan })
      const { VmTestSchedule } = await import('./vm-test-schedule')
      const { TimezonePicker } = await import('./timezone-picker')
      const { Button } = await import('@/components/ui/button')
      try {
        // Simulate the old caller forwarding every temporary chat field, including a different model catalog.
        const props = {
          vm: { id: 'vm-01', platform } as never,
          models: [{ id: 'temporary' }],
          model: 'temporary',
          prompt: 'Q',
          maxTokens: 8192,
          reasoningEffort: 'low',
          onLoadSchedule: vi.fn(),
          onPromptChange: vi.fn(),
        }
        h.render(VmTestSchedule, props)
        const tree = h.render(VmTestSchedule, props)
        const [timezone] = findScheduleNodes(
          tree,
          (el) => el.type === TimezonePicker
        )
        ;(timezone.props.onChange as (zone: string) => void)('Asia/Tokyo')
        const [save] = findScheduleNodes(
          h.render(VmTestSchedule, props),
          (el) =>
            el.type === Button &&
            JSON.stringify(el.props.children).includes('保存计划')
        )
        ;(save.props.onClick as () => void)()
        await vi.waitFor(() =>
          expect(h.apiMock).toHaveBeenCalledWith(
            '/api/panel/vms/vm-01/test-schedule',
            expect.objectContaining({ method: 'PUT' })
          )
        )
        const call = h.apiMock.mock.calls.find(
          ([, options]) => (options as RequestInit)?.method === 'PUT'
        )
        expect(JSON.parse(String((call?.[1] as RequestInit).body))).toEqual({
          ...plan,
          timezone: 'Asia/Tokyo',
          minute: 0,
          weekdays: [1],
          mode: 'test',
          auto_renew: false,
        })
      } finally {
        h.unmount()
      }
    }
  )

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
        const syncAllBtn = findScheduleNodes(
          tree,
          (el) =>
            el.type === Button &&
            el.props.variant === 'destructive-outline' &&
            JSON.stringify(el.props.children).includes('同步到全部槽')
        )[0]
        expect(syncAllBtn).toBeDefined()
        ;(syncAllBtn.props.onClick as () => void)()
        tree = h.render(VmTestSchedule, props)
        const dialog = findScheduleNodes(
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
        const { VmConfirmDialog } = await import('./vm-confirm-dialog')
        const circuitConfirm = await renderVmConfirmation(
          findElements(
            circuitTree,
            (el) => el.type === VmConfirmDialog && el.props.open === true
          )[0]
        )
        const circuitDialog = findElements(
          circuitConfirm,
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
        const { VmConfirmDialog } = await import('./vm-confirm-dialog')
        const recoverTree = await renderVmConfirmation(
          findElements(
            providerTree,
            (el) => el.type === VmConfirmDialog && el.props.open === true
          )[0]
        )
        const recoverDialog = findElements(
          recoverTree,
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
    const { VmPackageDialog } = await import('./vm-package-dialog')
    try {
      const slots = Array.from({ length: 60 }, (_, idx) => ({
        id: `vm-${idx + 1}`,
        name: `slot-${idx + 1}`,
      }))
      // 1) Initial closed state: VmActionsProvider mounts ZERO VmPackageDialog instances
      let providerTree = h.render(VmActionsProvider, {
        slots,
        children: null,
      })
      expect(
        findElements(providerTree, (el) => el.type === VmPackageDialog)
      ).toHaveLength(0)

      // 2) Calling openPackage mounts a single VmPackageDialog on demand for that slot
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
      const dialogs = findElements(
        providerTree,
        (el) => el.type === VmPackageDialog
      )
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
      expect(
        findElements(providerTree, (el) => el.type === VmPackageDialog)
      ).toHaveLength(0)

      // 4) VmActionMenu never mounts VmPackageDialog and registers zero extra ['panel','me'] observers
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
      // 1) AutoStopBadge passes enabled=false for completed/absent and enabled=true only for pending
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

      // 2) Mounting 60 subscribers with intervalMs=30_000 creates ONLY ONE setInterval
      useNowSpy.mockRestore()
      const unsubscribers: Array<() => void> = []
      const ticks: number[] = []
      // Drive the real useNow subscription callback via React's useSyncExternalStore contract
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

        // 3) Re-enabling from false -> true refreshes initialNowRef, and joining a stale bucket refreshes bucket.now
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

        // First subscriber starts bucket at T0; second joins at T0 + 20s (>= 15s = intervalMs/2) -> bucket refreshes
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

describe('unified VM detail skeleton and quick look', () => {
  afterEach(() => {
    detailHarness.hooks = null
    detailHarness.buttonClicks.length = 0
    detailHarness.menuItems.length = 0
    vi.restoreAllMocks()
  })

  it('renders unified 3-tab detail skeleton, unprovided rings, 7d chart, and opens test dialog without auto-sending', () => {
    const apiMock = vi.mocked(api)
    apiMock.mockReset()
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    client.setQueryData(['panel', 'vms'], {
      items: [
        {
          id: 'vm-01',
          name: 'claude-prod-01',
          state: 'running',
          schedulable: true,
          platform: 'anthropic',
          credential_mode: 'oauth',
          has_token: true,
          has_refresh: true,
          runtime_type: 'docker',
          node_id: 'node-a',
          node_name: 'Node A',
        },
      ],
    })
    client.setQueryData(['panel', 'vm', 'vm-01'], {
      vm: {
        id: 'vm-01',
        name: 'claude-prod-01',
        state: 'running',
        schedulable: true,
        platform: 'anthropic',
        credential_mode: 'oauth',
        has_token: true,
        has_refresh: true,
        runtime_type: 'docker',
        node_id: 'node-a',
        node_name: 'Node A',
      },
      account: {
        tier: 'Max 20x',
        email: 'ops@example.com',
      },
      billing: {
        usage_stats: {
          days: 7,
          history: [
            {
              day: '2026-12-13',
              requests: 12,
              errors: 0,
              total_cost: 1.5,
              input_tokens: 100,
              output_tokens: 50,
              cache_read_tokens: 0,
              cache_creation_tokens: 0,
              duration_ms_sum: 2400,
              duration_n: 12,
            },
            {
              day: '2026-12-19',
              requests: 8,
              errors: 1,
              total_cost: 0.9,
              input_tokens: 80,
              output_tokens: 40,
              cache_read_tokens: 0,
              cache_creation_tokens: 0,
              duration_ms_sum: 1600,
              duration_n: 8,
            },
          ],
        },
      },
    })

    detailHarness.hooks = { values: [], cursor: 0 }
    const render = () => {
      detailHarness.hooks!.cursor = 0
      detailHarness.buttonClicks.length = 0
      detailHarness.menuItems.length = 0
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmDetailBody id='vm-01' tab='overview' onTabChange={() => {}} />
        </QueryClientProvider>
      )
    }

    const html = render()
    expect(html).toContain('claude-prod-01')
    expect(html).toContain('官方额度')
    expect(html).toContain('未提供')
    expect(html).toContain('近 7 天请求')
    expect(html).toContain('20')
    expect(html).toContain('运行概览')
    expect(html).toContain('账号与授权')
    expect(html).toContain('网络与调度')
    expect(html).toContain('健康检查')
    expect(html).toContain('近期事件')
    expect(html).toContain('role="img"')

    const testBtn = detailHarness.buttonClicks.find(
      (b) => b.label === '测试连接'
    )
    expect(testBtn).toBeDefined()
    testBtn?.onClick?.()
    expect(apiMock).not.toHaveBeenCalled()
  })

  it('filters tabs and more-menu actions by user vs admin, GPT vs Claude, and platform runtime', () => {
    const setupClient = (
      role: 'admin' | 'user' | 'super',
      vmPatch: Record<string, unknown>,
      desktopSupported?: boolean
    ) => {
      const client = new QueryClient({
        defaultOptions: { queries: { retry: false } },
      })
      client.setQueryData(['panel', 'me'], { role })
      const vm = {
        id: 'vm-01',
        name: 'slot-01',
        state: 'running',
        schedulable: true,
        has_token: true,
        has_refresh: true,
        ...vmPatch,
      }
      client.setQueryData(['panel', 'vms'], { items: [vm] })
      client.setQueryData(['panel', 'vm', 'vm-01'], {
        vm,
        account: {},
        desktop_supported: desktopSupported,
      })

      detailHarness.hooks = { values: [], cursor: 0 }
      detailHarness.hooks.cursor = 0
      detailHarness.menuItems.length = 0
      const html = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <VmDetailBody id='vm-01' tab='overview' onTabChange={() => {}} />
        </QueryClientProvider>
      )
      return {
        html,
        labels: detailHarness.menuItems.map((m) => m.label),
      }
    }

    const userView = setupClient('user', {
      platform: 'anthropic',
      credential_mode: 'oauth',
      runtime_type: 'docker',
    })
    expect(userView.html).toContain('网络与调度')
    expect(userView.html).not.toContain('网络出口')
    expect(userView.labels).not.toContain('编辑名称')
    expect(userView.labels).not.toContain('管理归属')
    expect(userView.labels).not.toContain('运行维护')
    expect(userView.labels).not.toContain('删除槽位')

    const gptAdmin = setupClient(
      'admin',
      {
        platform: 'openai',
        credential_mode: 'codex_oauth',
        runtime_type: 'remote',
        node_platform: 'linux',
      },
      false
    )
    expect(gptAdmin.html).toContain('网络与调度')
    expect(gptAdmin.labels).toContain('使用重置券')
    expect(gptAdmin.labels).not.toContain('编辑凭据')
    expect(gptAdmin.labels).not.toContain('初始化配置')
    expect(gptAdmin.labels).not.toContain('管理宿主订阅')
    expect(gptAdmin.labels).not.toContain('浏览器桌面')
    expect(gptAdmin.labels).not.toContain('槽位终端')

    const macClaudeAdmin = setupClient(
      'admin',
      {
        platform: 'anthropic',
        credential_mode: 'oauth',
        runtime_type: 'host',
        node_platform: 'darwin',
      },
      true
    )
    expect(macClaudeAdmin.labels).toContain('编辑凭据')
    expect(macClaudeAdmin.labels).toContain('浏览器桌面')
    expect(macClaudeAdmin.labels).not.toContain('槽位终端')
    const native = setupClient('admin', { node_platform: 'darwin' })
    expect(native.labels).not.toContain('浏览器桌面')
    expect(native.labels).not.toContain('槽位终端')
    expect(setupClient('admin', { runtime_type: 'kvm' }).labels).not.toContain(
      '浏览器桌面'
    )
    const restricted = setupClient('super', {
      circuit: {
        state: 'open',
        failures: 3,
        threshold: 3,
        open_until: Date.now() + 30000,
      },
    })
    expect(restricted.labels).toEqual(['清除冷却 / 熔断'])
    expect(setupClient('super', {}).html).not.toContain('更多操作')
    expect(macClaudeAdmin.labels).not.toContain('管理宿主订阅')
    expect(macClaudeAdmin.labels).not.toContain('使用重置券')
  })

  it('derives recent events strictly from existing timestamps without fabricating missing records', () => {
    const emptyEvents = buildVmRecentEvents({
      vm: { id: 'vm-empty' } as never,
    })
    expect(emptyEvents).toEqual([])

    const events = buildVmRecentEvents({
      vm: {
        id: 'vm-01',
        platform: 'anthropic',
        credential_mode: 'oauth',
        has_token: true,
        last_probe_check: {
          at: '2026-12-19T10:00:00Z',
          ok: true,
          summary: '200 OK',
        },
        refreshed_at: '2026-12-19T09:00:00Z',
      } as never,
      sessionTest: {
        ok: true,
        model: 'claude-sonnet-4-6',
        durationMs: 420,
        ttftMs: 180,
        atMs: Date.parse('2026-12-19T11:00:00Z'),
      },
    })
    expect(events.map((e) => e.kind)).toEqual(['test', 'quota', 'credential'])
    expect(events[0]?.detail).toContain('首字耗时 180 ms')
  })

  it('compares sample times across quota sources without treating cache reads or credit lookups as samples', () => {
    const older = '2026-12-19T08:00:00Z'
    const newer = '2026-12-19T09:00:00Z'
    const readAt = '2026-12-19T10:00:00Z'
    const vm = {
      id: 'vm-01',
      platform: 'openai',
      codex_credits: { fetched_at: readAt },
      reset_credits: { fetched_at: readAt },
    }
    expect(buildVmRecentEvents({ vm })).toEqual([])
    const acc = {
      last_probe_check: {
        via: 'passive-headers',
        at: readAt,
        data_at: older,
        ok: true,
      },
      last_probe: { at: newer, ok: true },
    }
    expect(quotaEvidence(vm, acc)).toMatchObject({
      sampledAt: Date.parse(newer),
      passive: false,
      passiveAt: Date.parse(older),
    })
    expect(
      buildVmRecentEvents({ vm, acc }).map((event) => event.timeMs)
    ).toEqual([Date.parse(newer)])
    const events = buildVmRecentEvents({
      vm: {
        ...vm,
        openai_degradation: {
          status: 'unknown',
          consecutive_degraded: 0,
          last_probe_at: readAt,
          last_probe_result: 'error',
          last_probe_detail: 'timeout',
        },
      },
    })
    expect(events).toMatchObject([
      { tone: 'warn', detail: 'timeout', title: 'Codex 降级检查失败' },
    ])
  })

  it('keeps successful refresh, later errors and auto-stop cancellation on their own Shanghai clocks', () => {
    const vm = {
      id: 'slot',
      refreshed_at: '2026-12-19T09:00:00Z',
      refresh_error: 'invalid_grant',
      refresh_error_at: '2026-12-19T13:00:00Z',
    }
    const autoStop = {
      state: 'cancelled' as const,
      reason: 'cancel',
      detected_at: '2026-12-19T08:00:00Z',
      due_at: '2026-12-19T12:00:00Z',
      cancelled_at: '2026-12-19T11:00:00Z',
      stopped_at: null,
      remaining_sec: null,
      attempts: 0,
      last_error: null,
    }
    expect(buildVmRecentEvents({ vm, autoStop })).toMatchObject([
      {
        title: '凭据刷新失败',
        timeText: '12-19 21:00:00',
        detail: 'invalid_grant',
      },
      { title: '自动关机已取消', timeText: '12-19 19:00:00' },
      { title: '凭据刷新成功', timeText: '12-19 17:00:00' },
    ])
    expect(
      buildVmRecentEvents({ vm: { ...vm, refreshed_at: undefined } })
    ).toMatchObject([{ title: '凭据刷新失败' }])
    expect(
      buildVmRecentEvents({
        vm: { ...vm, refresh_error_at: undefined },
        autoStop: { ...autoStop, cancelled_at: null },
      })
    ).toMatchObject([{ title: '凭据刷新成功' }])
  })

  it('keeps each ring on its own official or passive sample even when the summary is newer', () => {
    const sample = {
      sampled_at: '2026-12-19T08:30:00Z',
      stale: true,
      utilization: 0.5,
      status: null,
      reset: null,
    }
    const week = { ...sample, sampled_at: '2026-12-19T14:00:00Z', stale: false }
    const vm = {
      id: 'slot',
      quota_observations: {
        official: { '5h': sample, '7d': week, updated_at: week.sampled_at },
        passive: { '5h': null, '7d': null },
      },
    }
    expect(windowSample(vm, '5h')).toMatchObject({
      clock: '12-19 16:30:00',
      stale: true,
    })
    expect(windowSample(vm, '7d')).toMatchObject({
      clock: '12-19 22:00:00',
      stale: false,
    })
    expect(windowSample(vm, '24h')).toBeNull()
    const missing = {
      ...vm,
      quota_observations: {
        ...vm.quota_observations,
        official: { ...vm.quota_observations.official, '5h': null },
      },
    }
    expect(windowSample(missing, '5h')?.clock).toBeNull()
    expect(
      windowSample(
        {
          ...missing,
          quota_observations: {
            ...missing.quota_observations,
            passive: { '5h': sample, '7d': null },
          },
        },
        '5h'
      )
    ).toMatchObject({ clock: '12-19 16:30:00', passive: true })
  })

  it('posts only to the Codex quota endpoint from quick look', () => {
    const client = new QueryClient()
    client.setQueryData(['panel', 'me'], { role: 'admin' })
    vi.mocked(api).mockReset().mockResolvedValue({})
    detailHarness.hooks = { values: [], cursor: 0 }
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmRowDetail
          id='quota'
          vm={{ id: 'o/1', platform: 'openai', has_token: true }}
          now={Date.now()}
          onOpenDetail={() => undefined}
        />
      </QueryClientProvider>
    )
    const button = detailHarness.buttonClicks.find(
      (item) => item.label === '刷新额度和积分'
    )
    expect(button?.disabled).toBe(false)
    button?.onClick?.()
    expect(api).toHaveBeenCalledExactlyOnceWith(
      '/api/panel/vms/o%2F1/openai-quota/refresh',
      { method: 'POST' }
    )
  })

  it('renders compact quick-look summary strip in VmRowDetail for non-Gemini VMs', () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['panel', 'me'], { role: 'user' })
    const html = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmRowDetail
          id='vm-q1'
          vm={
            {
              id: 'vm-q1',
              name: 'quick-01',
              state: 'running',
              schedulable: true,
              platform: 'anthropic',
              credential_mode: 'oauth',
              has_token: true,
              runtime_type: 'docker',
              proxy_label: 'us-west-1',
              today_requests: 42,
              today_cost_usd: 1.25,
            } as never
          }
          now={Date.now()}
          onOpenDetail={() => {}}
        />
      </QueryClientProvider>
    )
    expect(html).toContain('data-vm-quick-summary=""')
    expect(html).toContain('未提供')
    expect(html).toContain('今日请求')
    expect(html).toContain('42')
    expect(html).toContain('打开完整详情 →')
  })
})

// 放在文件最后：这条用例用的有状态夹具会替换 react / react-query 的模块替身，
// 之后再用「裸的」动态 import 取模块的用例会拿到过期替身。
describe('VM list view restore with effects', () => {
  afterEach(() => vi.unstubAllGlobals())

  it('drops a saved supplier filter once that supplier has no slots left', async () => {
    // 「退回全部」写在副作用里，静态渲染不跑副作用：这里用能跑副作用的夹具渲染两轮
    const items = Array.from({ length: 50 }, (_, i) => ({
      id: `vm-${String(i + 1).padStart(2, '0')}`,
      name: `slot-${i + 1}`,
      platform: 'openai',
    }))
    const h = await setupStatefulQueryHarness()
    h.client.setQueryData(['panel', 'me'], { role: 'admin' })
    h.client.setQueryData(['panel', 'vms'], { items })
    vi.stubGlobal('window', {
      scrollY: 0,
      addEventListener: () => {},
      removeEventListener: () => {},
      sessionStorage: {
        getItem: (k: string) =>
          k.endsWith(':alice')
            ? JSON.stringify({
                q: '',
                filter: 'all',
                kind: 'all',
                supplierFilter: 'gone-supplier',
                page: 1,
                sort: 'default',
                dir: 'asc',
              })
            : null,
      },
    })
    vi.stubGlobal('localStorage', {
      getItem: (k: string) => (k === 'kin_console_user' ? 'alice' : null),
    })
    const { VmListPage } = await import('./list-page')
    const { VmTable } = await import('./vm-list-table')
    const rowsOf = (node: unknown): unknown[] => {
      if (Array.isArray(node)) return node.flatMap(rowsOf)
      if (!node || typeof node !== 'object' || !('type' in node)) return []
      const el = node as {
        type: unknown
        props: { vms?: unknown[]; children?: unknown }
      }
      if (el.type === VmTable) return el.props.vms ?? []
      return rowsOf(el.props.children)
    }
    try {
      // 第一轮照存下来的号商筛，列表是空的；副作用发现这个号商已经没有槽，退回「全部」
      expect(rowsOf(h.render(VmListPage, {}))).toHaveLength(0)
      // 表格组件拿到的是整份筛选结果（分页在它内部做）：50 台都在
      expect(rowsOf(h.render(VmListPage, {}))).toHaveLength(items.length)
    } finally {
      h.unmount()
    }
  })
})
