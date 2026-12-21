import {
  Children,
  isValidElement,
  type ReactElement,
  type ReactNode,
} from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { Route as LogsRoute } from '@/routes/_authenticated/logs'
import type { ErrorCollection } from '@/types/panel-logs'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import * as apiModule from '@/lib/api'
import { opsSince } from '@/lib/ops-window'
import { Collapsible, CollapsibleContent } from '@/components/ui/collapsible'
import { ErrorCollectionPanel } from './error-collection-panel'
import { UsageLogsFilters } from './filters/usage-logs-filters'
import { LogsPage } from './index'
import { logStatsQueryOptions, usageLogsBatchQueryOptions } from './queries'

const state = {
  isLoading: false,
  isError: false,
  data: undefined as unknown,
  search: {} as Record<string, unknown>,
  queriedKeys: [] as Array<readonly unknown[]>,
  navigateCalls: [] as Array<unknown>,
  stateHarness: null as null | { values: unknown[]; cursor: number },
}
vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      const h = state.stateHarness
      if (!h) return actual.useState(initial as never)
      const i = h.cursor++
      if (i >= h.values.length) {
        h.values[i] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        h.values[i],
        (next: unknown) => {
          h.values[i] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(h.values[i])
              : next
        },
      ]
    },
  }
})
vi.mock('@tanstack/react-router', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-router')>()
  return {
    ...actual,
    getRouteApi: () => ({
      useNavigate: () => (opts: unknown) => {
        state.navigateCalls.push(opts)
      },
      useSearch: () => state.search,
    }),
  }
})
vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: (options: Parameters<typeof actual.useQuery>[0]) => {
      state.queriedKeys.push(options.queryKey)
      return options.queryKey[1] === 'request-logs-stats'
        ? state
        : actual.useQuery(options)
    },
  }
})

beforeEach(() => {
  state.search = {}
  state.queriedKeys = []
  state.navigateCalls = []
  state.stateHarness = null
  vi.stubGlobal('localStorage', { getItem: () => null, setItem: () => {} })
})

afterEach(() => {
  state.stateHarness = null
  vi.restoreAllMocks()
})

describe('log error collection missing wording', () => {
  it('shows a failed first stats load without exposing a confirmed empty collection', () => {
    state.isError = true
    state.data = undefined
    const failed = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <LogsPage />
      </QueryClientProvider>
    )
    expect(failed).toContain('错误统计加载失败')
    // Review suggestion B: the stats error offers a retry button.
    expect(failed).toMatch(
      /data-slot="log-stats-error"[\s\S]*?<button[^>]*>(?:<span[^>]*>)?重试(?:<\/span>)?<\/button>/
    )

    state.isError = false
    state.data = {
      window: { error_collection: { by_class: [], ingress_hits: [] } },
    }
    state.queriedKeys = []
    const empty = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <LogsPage />
      </QueryClientProvider>
    )
    expect(empty).not.toContain('错误统计加载失败')
    expect(empty).not.toContain('错误集合')
    expect(empty).not.toContain('应用筛选')
    expect(state.queriedKeys.some((key) => key[2] === 'filter-options')).toBe(
      false
    )

    state.search = { model: 'claude' }
    state.queriedKeys = []
    const filtered = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <LogsPage />
      </QueryClientProvider>
    )
    expect(filtered).toContain('应用筛选')
    expect(state.queriedKeys.some((key) => key[2] === 'filter-options')).toBe(
      true
    )
  })

  it('keeps filter form mounted and hidden after first expand so unapplied draft survives collapse', () => {
    state.isError = false
    state.data = undefined
    const harness = { values: [] as unknown[], cursor: 0 }
    state.stateHarness = harness

    function findByType(
      node: ReactNode,
      targetType: unknown
    ): ReactElement<Record<string, unknown>> | undefined {
      if (!isValidElement<Record<string, unknown>>(node)) return undefined
      if (node.type === targetType) return node
      const kids = Children.toArray(node.props.children as ReactNode)
      for (const child of kids) {
        const hit = findByType(child, targetType)
        if (hit) return hit
      }
      return undefined
    }

    function renderProbe() {
      harness.cursor = 0
      let captured: ReactElement | null = null
      function Probe() {
        captured = LogsPage() as ReactElement
        return null
      }
      renderToStaticMarkup(
        <QueryClientProvider client={new QueryClient()}>
          <Probe />
        </QueryClientProvider>
      )
      return captured!
    }

    // 1. 首次折叠：不挂载 UsageLogsFilters、不设 forceMount。
    const initialTree = renderProbe()
    const initialContent = findByType(initialTree, CollapsibleContent)
    expect(initialContent?.props.forceMount).toBeUndefined()
    expect(findByType(initialContent, UsageLogsFilters)).toBeUndefined()

    // 2. 首次展开：挂载 UsageLogsFilters 且开启 forceMount 锁存。
    const collapsible = findByType(initialTree, Collapsible)
    ;(collapsible?.props.onOpenChange as (open: boolean) => void)(true)
    const expandedTree = renderProbe()
    const expandedContent = findByType(expandedTree, CollapsibleContent)
    expect(expandedContent?.props.forceMount).toBe(true)
    expect(String(expandedContent?.props.className ?? '')).not.toContain(
      'hidden'
    )
    expect(findByType(expandedContent, UsageLogsFilters)).toBeDefined()

    // 3. 未应用即折叠：保持挂载（forceMount=true），仅通过 hidden 隐藏。
    ;(
      findByType(expandedTree, Collapsible)?.props.onOpenChange as (
        open: boolean
      ) => void
    )(false)
    const collapsedAgainTree = renderProbe()
    const collapsedAgainContent = findByType(
      collapsedAgainTree,
      CollapsibleContent
    )
    expect(collapsedAgainContent?.props.forceMount).toBe(true)
    expect(String(collapsedAgainContent?.props.className ?? '')).toContain(
      'hidden'
    )
    expect(findByType(collapsedAgainContent, UsageLogsFilters)).toBeDefined()

    // 4. 再次展开：hidden 移除且表单从未卸载；应用与重置仍同步 URL。
    ;(
      findByType(collapsedAgainTree, Collapsible)?.props.onOpenChange as (
        open: boolean
      ) => void
    )(true)
    const reopenedTree = renderProbe()
    const reopenedContent = findByType(reopenedTree, CollapsibleContent)
    expect(String(reopenedContent?.props.className ?? '')).not.toContain(
      'hidden'
    )
    const reopenedFilters = findByType(reopenedContent, UsageLogsFilters)
    expect(reopenedFilters).toBeDefined()
    ;(
      reopenedFilters?.props.onApply as (f: {
        minRetry?: number
        q?: string
      }) => void
    )({ minRetry: 1, q: 'sample' })
    expect(state.navigateCalls).toContainEqual({
      search: { minRetry: 1, q: 'sample' },
    })
    ;(reopenedFilters?.props.onReset as () => void)()
    expect(state.navigateCalls).toContainEqual({ search: {} })
  })
})

const SAMPLE_COLLECTION: ErrorCollection = {
  by_class: [
    { id: 'quota', label: '触发限流', owner: 'provider', count: 12 },
    { id: 'auth', label: '鉴权失败', owner: 'client', count: 5 },
  ],
  by_code: [
    {
      error_class: 'quota',
      error_label: '触发限流',
      error_owner: 'provider',
      error_code: 'rate_limit_exceeded',
      count: 12,
      last_message: 'upstream overloaded',
      last_model: 'claude-sonnet-4-20250514',
      last_vm_code: 'vm-a-01',
      last_vm_id: 'vm-1',
    },
  ],
  ingress_hits: [],
}

describe('ErrorCollectionPanel default collapsed behavior', () => {
  it('defaults to collapsed when kin_logs_errors_open is unset and renders summary bar without error rows', () => {
    const html = renderToStaticMarkup(
      <ErrorCollectionPanel
        collection={SAMPLE_COLLECTION}
        muted={['auth']}
        activeClass=''
        onToggleMute={() => {}}
        onSelectClass={() => {}}
      />
    )
    expect(html).toContain('aria-expanded="false"')
    expect(html).toContain('错误集合')
    expect(html).toContain('触发限流')
    expect(html).toContain('12')
    expect(html).toContain('已屏蔽 1 类')
    expect(html).not.toContain('rate_limit_exceeded')
    expect(html).not.toContain('upstream overloaded')
  })

  it('falls back to collapsed when localStorage access throws', () => {
    vi.stubGlobal('localStorage', {
      getItem: () => {
        throw new Error('storage disabled')
      },
      setItem: () => {},
    })
    const html = renderToStaticMarkup(
      <ErrorCollectionPanel
        collection={SAMPLE_COLLECTION}
        muted={[]}
        activeClass=''
        onToggleMute={() => {}}
        onSelectClass={() => {}}
      />
    )
    expect(html).toContain('aria-expanded="false"')
    expect(html).not.toContain('rate_limit_exceeded')
  })

  it('expands when kin_logs_errors_open is "1" in localStorage', () => {
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => (key === 'kin_logs_errors_open' ? '1' : null),
      setItem: () => {},
    })
    const html = renderToStaticMarkup(
      <ErrorCollectionPanel
        collection={SAMPLE_COLLECTION}
        muted={[]}
        activeClass=''
        onToggleMute={() => {}}
        onSelectClass={() => {}}
      />
    )
    expect(html).toContain('aria-expanded="true"')
    expect(html).toContain('rate_limit_exceeded')
    expect(html).toContain('upstream overloaded')
    expect(html).toContain('<table')
    expect(html).toContain('<th scope="col"')
    expect(html).toContain('role="region"')
    expect(html).not.toContain('role="button"')
  })

  it('respects explicit defaultOpen prop over localStorage', () => {
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => (key === 'kin_logs_errors_open' ? '0' : null),
      setItem: () => {},
    })
    const expanded = renderToStaticMarkup(
      <ErrorCollectionPanel
        collection={SAMPLE_COLLECTION}
        muted={[]}
        activeClass=''
        defaultOpen
        onToggleMute={() => {}}
        onSelectClass={() => {}}
      />
    )
    expect(expanded).toContain('aria-expanded="true"')
    expect(expanded).toContain('rate_limit_exceeded')

    vi.stubGlobal('localStorage', {
      getItem: (key: string) => (key === 'kin_logs_errors_open' ? '1' : null),
      setItem: () => {},
    })
    const collapsed = renderToStaticMarkup(
      <ErrorCollectionPanel
        collection={SAMPLE_COLLECTION}
        muted={[]}
        activeClass=''
        defaultOpen={false}
        onToggleMute={() => {}}
        onSelectClass={() => {}}
      />
    )
    expect(collapsed).toContain('aria-expanded="false"')
    expect(collapsed).not.toContain('rate_limit_exceeded')
  })
})

function deferred<T>() {
  let resolve!: (value: T) => void
  let reject!: (reason?: unknown) => void
  const promise = new Promise<T>((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

describe('/logs route loader prefetch', () => {
  it('returns immediately while hover prefetch is in-flight and reuses the same stats request on click', async () => {
    const statsDeferred = deferred<{ muted_error_classes: string[] }>()
    const batchDeferred = deferred<{
      logs: unknown[]
      nextCursor: null
      hasMore: boolean
    }>()
    const calls: string[] = []
    vi.spyOn(apiModule, 'api').mockImplementation((path) => {
      calls.push(path)
      if (path.startsWith('/api/panel/request-logs/stats')) {
        return statsDeferred.promise
      }
      if (path.startsWith('/api/panel/usage-logs?')) {
        return batchDeferred.promise
      }
      return Promise.resolve({})
    })

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false, staleTime: 30_000 } },
    })
    const loader = LogsRoute.options.loader as unknown as (ctx: {
      context: { queryClient: QueryClient }
      deps: Record<string, unknown>
      preload: boolean
    }) => Promise<void>

    // 悬停触发预取：必须在 stats/batch 返回前立即结束 loader，不能阻塞导航。
    await loader({ context: { queryClient }, deps: {}, preload: true })
    expect(calls).toHaveLength(1)
    expect(calls[0]).toMatch(/^\/api\/panel\/request-logs\/stats\?/)

    // 预取进行中点击进入：立即返回且复用在途 stats 请求，不重复发起。
    await loader({ context: { queryClient }, deps: {}, preload: false })
    expect(calls).toHaveLength(1)

    // stats 返回后按服务端 muted_error_classes 在后台链式预取首屏列表。
    statsDeferred.resolve({ muted_error_classes: ['quota'] })
    await vi.waitFor(() => {
      expect(calls).toHaveLength(2)
    })
    expect(calls[1]).toContain('exclude_error_class=quota')

    batchDeferred.resolve({ logs: [], nextCursor: null, hasMore: false })
    await vi.waitFor(() => {
      const statsKey = logStatsQueryOptions(opsSince('1h')).queryKey
      const batchKey = usageLogsBatchQueryOptions({
        filters: { excludeErrorClass: 'quota' },
        pollMs: 5000,
        shouldPoll: () => false,
      }).queryKey
      expect(queryClient.getQueryData(statsKey)).toEqual({
        muted_error_classes: ['quota'],
      })
      expect(queryClient.getQueryData(batchKey)).toBeDefined()
    })
  })

  it('hits cached stats and batch without extra requests when clicked after prefetch completes', async () => {
    const calls: string[] = []
    vi.spyOn(apiModule, 'api').mockImplementation((path) => {
      calls.push(path)
      if (path.startsWith('/api/panel/request-logs/stats')) {
        return Promise.resolve({ muted_error_classes: ['quota'] })
      }
      if (path.startsWith('/api/panel/usage-logs?')) {
        return Promise.resolve({ logs: [], nextCursor: null, hasMore: false })
      }
      return Promise.resolve({})
    })

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false, staleTime: 30_000 } },
    })
    const loader = LogsRoute.options.loader as unknown as (ctx: {
      context: { queryClient: QueryClient }
      deps: Record<string, unknown>
      preload: boolean
    }) => Promise<void>

    await loader({ context: { queryClient }, deps: {}, preload: true })
    await vi.waitFor(() => {
      expect(calls).toHaveLength(2)
    })

    // 预取完成后点击：stats 与首屏列表均命中缓存，不再发网络请求。
    await loader({ context: { queryClient }, deps: {}, preload: false })
    expect(calls).toHaveLength(2)
  })
})
