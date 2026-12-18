import { type ReactElement, type ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { useCreateExit } from './create-exit-field'
import { VmDetailBody, VmDetailPage } from './detail-page'
import { VmListEmptyState, VmListPage } from './list-page'
import {
  geminiCragSubscriptionQueryOptions,
  officialCcBootstrapQueryOptions,
  vmSeedQueryOptions,
  vmSeedUploadLogQueryOptions,
} from './queries'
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
  }
})

vi.mock('@/lib/api', () => ({ api: vi.fn(), isApiError: () => false }))
vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: ReactNode }) => <a>{children}</a>,
  useNavigate: () => vi.fn(),
  useParams: () => ({ id: 'vm-01' }),
}))
vi.mock('@/features/vm/create-vm-dialog', () => ({
  CreateVmDialog: () => null,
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

  // #4052 (@dumplin233): the desktop tab follows the server's capability, so a
  // Docker-backed GPT slot can host a companion. A GPT slot on host runtime —
  // and an older server that sends no `desktop_supported` at all — must keep
  // the tab hidden rather than offering an entry that 409s `no_container`.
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

    // Docker-backed GPT slot, server says supported -> tab is offered.
    expect(renderTabs({ vm: gpt, desktop_supported: true })).toContain('桌面')
    // Host-runtime GPT slot, server says unsupported -> no tab.
    expect(renderTabs({ vm: gpt, desktop_supported: false })).not.toContain(
      '桌面'
    )
    // Older server omits the field -> fall back to the pre-#4052 rule.
    expect(renderTabs({ vm: gpt })).not.toContain('桌面')
    expect(
      renderTabs({
        vm: { id: 'vm-01', name: 'slot-01', platform: 'anthropic' },
      })
    ).toContain('桌面')
  })

  it('gates hidden account and desktop tab queries by active tab while keeping unified desktop queryKey', () => {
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
    expect(findQuery(['panel', 'vm', 'vm-01', 'official-cc'])?.enabled).toBe(
      false
    )
    expect(findQuery(['panel', 'model-policy', 'anthropic'])?.enabled).toBe(
      false
    )
    expect(findQuery(['panel', 'vm', 'vm-01', 'desktop'])?.enabled).toBe(false)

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
    expect(findQuery(['panel', 'vm', 'vm-01', 'desktop'])?.enabled).toBe(false)

    recordedQueries.length = 0
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <VmDetailBody id='vm-01' tab='desktop' onTabChange={() => {}} />
      </QueryClientProvider>
    )
    expect(findQuery(['panel', 'vm', 'vm-01', 'desktop'])?.enabled).toBe(true)
    expect(findQuery(['panel', 'vm', 'vm-01', 'official-cc'])?.enabled).toBe(
      false
    )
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
})

describe('OfficialCcCard cross-tab progress tracking', () => {
  afterEach(() => {
    vi.resetModules()
    vi.doUnmock('react')
    vi.doUnmock('@tanstack/react-query')
    vi.doUnmock('sonner')
    vi.doUnmock('@/lib/api')
  })

  async function setupStatefulQueryHarness() {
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
            typeof initial === 'function'
              ? (initial as () => unknown)()
              : initial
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
    }
    hookImpls = reactHooks
    vi.doMock('react', () => reactHooks)

    const apiMock = vi.fn()
    vi.doMock('@/lib/api', () => ({ api: apiMock, isApiError: () => false }))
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
      defaultOptions: { queries: { retry: false } },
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

  async function setupStatefulOfficialCcCard() {
    const h = await setupStatefulQueryHarness()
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

    const findButtons = (
      node: ReactNode,
      pred: (el: ReactElement<Record<string, unknown>>) => boolean
    ): Array<ReactElement<Record<string, unknown>>> => {
      if (!node || typeof node !== 'object') return []
      if (Array.isArray(node)) return node.flatMap((c) => findButtons(c, pred))
      const el = node as ReactElement<Record<string, unknown>>
      const out = pred(el) ? [el] : []
      return [...out, ...findButtons(el.props?.children as ReactNode, pred)]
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
      findButtons,
      latestBootstrapQueryOpts,
      getTree: () => lastTree,
      unmount: h.unmount,
    }
  }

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
      await new Promise((r) => setTimeout(r, 0))
      await h.flush({ vmId: 'vm-01', enabled: true })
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

      // 4. 下一次轮询返回终态 ok（模拟定时器触发 refetch）：发完成提示、失效详情/概览、停止轮询并关闭查询
      h.client.setQueryData(['panel', 'vm', 'vm-01'], { vm: { id: 'vm-01' } })
      h.client.setQueryData(['panel', 'dashboard'], { ok: true })
      h.apiMock.mockImplementation(async () => ({
        status: {
          status: 'ok',
          subscription_type: 'max',
          telemetry_official: true,
        },
      }))
      await q?.fetch()
      await h.flush({ vmId: 'vm-01', enabled: false })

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
      await new Promise((r) => setTimeout(r, 0))
      await h.flush({ vmId: 'vm-01', enabled: true })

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
      await q?.fetch()
      await h.flush({ vmId: 'vm-01', enabled: false })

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
      await new Promise((r) => setTimeout(r, 0))
      await h.flush({ vmId: 'vm-01', enabled: true })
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

      // 3. POST 返回已排队，随后 GET 读到 running，再下一轮 GET 读到 ok
      h.apiMock.mockImplementation(async (path: string) => {
        if (path.endsWith('/official-cc-bootstrap')) {
          return { status: { status: 'running', step: 'hello' } }
        }
        return {}
      })
      resolvePost({ scheduled: true })
      await new Promise((r) => setTimeout(r, 0))
      await h.flush({ vmId: 'vm-01', enabled: false })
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
      await q?.fetch()
      const callsBeforeFinishFlush = h.apiMock.mock.calls.length
      await h.flush({ vmId: 'vm-01', enabled: false })

      expect(h.toastMock.success).toHaveBeenCalledWith('官方初装完成 · max')
      expect(h.apiMock).toHaveBeenCalledTimes(callsBeforeFinishFlush)
      const intervalFn = h.latestBootstrapQueryOpts()?.refetchInterval as (
        query: unknown
      ) => number | false
      expect(intervalFn(q)).toBe(false)
      expect(h.latestBootstrapQueryOpts()?.enabled).toBe(false)
    } finally {
      h.unmount()
    }
  })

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
      const { VmDetailCard } = await import('./vm-detail-card')
      const findDetailCard = (
        node: ReactNode
      ): ReactElement<{ vm: { id: string; name?: string } | null }> | null => {
        if (!node || typeof node !== 'object') return null
        if (Array.isArray(node)) {
          for (const c of node) {
            const hit = findDetailCard(c)
            if (hit) return hit
          }
          return null
        }
        const el = node as ReactElement<{
          children?: ReactNode
          vm?: { id: string; name?: string } | null
        }>
        if (el.type === VmDetailCard) return el as never
        return findDetailCard(el.props?.children)
      }
      try {
        let tree = h.render(VmActionsProvider, { slots, children: null })
        const ctxEl = tree as ReactElement<{
          value: { openDetail: (vm: { id: string }) => void }
        }>
        ctxEl.props.value.openDetail({ id: 'vm-external' })
        tree = h.render(VmActionsProvider, { slots, children: null })
        const observers =
          h.client
            .getQueryCache()
            .find({ queryKey: ['panel', 'vms'] })
            ?.getObserversCount() ?? 0
        return {
          observers,
          detailVm: findDetailCard(tree)?.props.vm ?? null,
        }
      } finally {
        h.unmount()
      }
    }

    const withExternal = await mountWithSlots([
      { id: 'vm-external', name: 'from-prop' },
    ])
    expect(withExternal.observers).toBe(0)
    expect(withExternal.detailVm).toEqual({
      id: 'vm-external',
      name: 'from-prop',
    })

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
})
