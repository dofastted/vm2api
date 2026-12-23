import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  Tooltip,
  TooltipContent,
  TooltipProvider,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { ActiveSessionsList } from './active-sessions-list'
import type { LiveMergeMeta } from './live-merge'
import { RelativeTime } from './relative-time'
import {
  VirtualizedLogsTable,
  type LiveAnimationBus,
} from './virtualized-logs-table'

const mockState = vi.hoisted(() => ({
  captureHooks: false,
  effects: [] as Array<() => void | (() => void)>,
  refs: [] as Array<{ current: unknown }>,
  refCursor: 0,
  stateValues: [] as unknown[],
  stateCursor: 0,
  stateUpdaterCalls: [] as Array<{ idx: number; prev: unknown; next: unknown }>,
  lastUseQueryOptions: undefined as
    | { refetchInterval?: unknown; refetchIntervalInBackground?: boolean }
    | undefined,
  parentEl: null as unknown as HTMLDivElement | null,
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useEffect: (
      effect: () => void | (() => void),
      deps?: readonly unknown[]
    ) => {
      if (mockState.captureHooks) {
        mockState.effects.push(effect)
        return
      }
      return actual.useEffect(effect, deps)
    },
    useRef: (initial: unknown) => {
      if (!mockState.captureHooks) {
        return actual.useRef(initial)
      }
      const idx = mockState.refCursor++
      if (idx >= mockState.refs.length) {
        mockState.refs[idx] = { current: initial }
      }
      return mockState.refs[idx]
    },
    useState: (initial: unknown) => {
      if (!mockState.captureHooks) {
        return actual.useState(initial)
      }
      const idx = mockState.stateCursor++
      if (idx >= mockState.stateValues.length) {
        mockState.stateValues[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      const setter = (next: unknown) => {
        const cur = mockState.stateValues[idx]
        const resolved =
          typeof next === 'function'
            ? (next as (prev: unknown) => unknown)(cur)
            : next
        mockState.stateUpdaterCalls.push({ idx, prev: cur, next: resolved })
        mockState.stateValues[idx] = resolved
      }
      return [mockState.stateValues[idx], setter]
    },
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: (opts: {
      refetchInterval?: unknown
      refetchIntervalInBackground?: boolean
    }) => {
      mockState.lastUseQueryOptions = opts
      return {
        data: { minutes: 5, total: 0, oneOffTotal: 0, sessions: [] },
        isLoading: false,
        isError: false,
        error: null,
      }
    },
    useInfiniteQuery: () => ({
      data: {
        pages: [
          {
            logs: [
              {
                id: 'l1',
                requestId: 'r1',
                createdAt: new Date().toISOString(),
                statusCode: 200,
                inputTokens: 1,
                outputTokens: 1,
                cacheReadInputTokens: 0,
              },
            ],
            nextCursor: null,
            hasMore: false,
          },
        ],
      },
      error: null,
      isLoading: false,
      isFetching: false,
      isFetchingNextPage: false,
      hasNextPage: false,
      isPlaceholderData: false,
      fetchNextPage: () => {},
      refetch: () => {},
    }),
  }
})

vi.mock('@/hooks/use-mobile', () => ({
  useIsMobile: () => false,
}))

vi.mock('@/hooks/use-virtualized-infinite-list', () => ({
  useVirtualizedInfiniteList: () => ({
    parentRef: {
      get current() {
        return mockState.parentEl
      },
      set current(_v: HTMLDivElement | null) {},
    },
    rowVirtualizer: {
      getTotalSize: () => 36,
      measure: () => {},
    },
    virtualItems: [{ index: 0, start: 0, size: 36, key: 'req:r1' }],
    showScrollToTop: false,
    handleScroll: () => {},
    scrollToTop: () => {},
    resetScrollPosition: () => {},
  }),
}))

afterEach(() => {
  mockState.captureHooks = false
  mockState.effects = []
  mockState.refs = []
  mockState.refCursor = 0
  mockState.stateValues = []
  mockState.stateCursor = 0
  mockState.stateUpdaterCalls = []
  mockState.lastUseQueryOptions = undefined
  mockState.parentEl = null
  vi.unstubAllGlobals()
  vi.useRealTimers()
})

describe('logs performance optimizations', () => {
  it('renders real Radix Tooltip inside shared TooltipProvider and standalone without throwing', () => {
    const sharedHtml = renderToStaticMarkup(
      <TooltipProvider delayDuration={0}>
        <Tooltip>
          <TooltipTrigger asChild>
            <button type='button'>shared</button>
          </TooltipTrigger>
          <TooltipContent>shared content</TooltipContent>
        </Tooltip>
      </TooltipProvider>
    )
    expect(sharedHtml).toContain('data-slot="tooltip-trigger"')
    expect(sharedHtml).toContain('shared')

    const standaloneHtml = renderToStaticMarkup(
      <Tooltip>
        <TooltipTrigger asChild>
          <button type='button'>standalone</button>
        </TooltipTrigger>
        <TooltipContent>standalone content</TooltipContent>
      </Tooltip>
    )
    expect(standaloneHtml).toContain('data-slot="tooltip-trigger"')
    expect(standaloneHtml).toContain('standalone')
  })

  it('skips redundant state changes on 10s ticks for old RelativeTime values while updating recent ones', () => {
    vi.useFakeTimers()
    const baseMs = Date.parse('2026-12-22T03:00:00.000Z')
    vi.setSystemTime(baseMs)
    vi.stubGlobal('window', {
      setInterval: globalThis.setInterval.bind(globalThis),
      clearInterval: globalThis.clearInterval.bind(globalThis),
    })

    // 1. 3-hour-old timestamp: 10s tick returns identical string reference ("3时前").
    mockState.captureHooks = true
    mockState.effects = []
    mockState.stateValues = []
    mockState.stateCursor = 0
    mockState.stateUpdaterCalls = []
    const oldDate = new Date(baseMs - 3 * 3600_000).toISOString()
    renderToStaticMarkup(<RelativeTime date={oldDate} mode='relative' />)
    const oldCleanups = mockState.effects
      .map((e) => e())
      .filter((c): c is () => void => typeof c === 'function')
    expect(mockState.stateValues[0]).toBe('3时前')

    mockState.stateUpdaterCalls = []
    vi.advanceTimersByTime(10_000)
    expect(mockState.stateValues[0]).toBe('3时前')
    expect(
      mockState.stateUpdaterCalls.every((c) => Object.is(c.prev, c.next))
    ).toBe(true)
    for (const c of oldCleanups) c()

    // 2. 10-second-old timestamp: 10s tick advances from "10秒前" to "20秒前".
    vi.setSystemTime(baseMs)
    mockState.effects = []
    mockState.stateValues = []
    mockState.stateCursor = 0
    mockState.stateUpdaterCalls = []
    const recentDate = new Date(baseMs - 10_000).toISOString()
    renderToStaticMarkup(<RelativeTime date={recentDate} mode='relative' />)
    const recentCleanups = mockState.effects
      .map((e) => e())
      .filter((c): c is () => void => typeof c === 'function')
    expect(mockState.stateValues[0]).toBe('10秒前')

    vi.advanceTimersByTime(10_000)
    expect(mockState.stateValues[0]).toBe('20秒前')
    for (const c of recentCleanups) c()
  })

  it('polls ActiveSessionsList at 30s when collapsed, 5s when expanded, and disables when autoRefreshEnabled=false', () => {
    const queryInterval = () => {
      const fn = mockState.lastUseQueryOptions?.refetchInterval
      return typeof fn === 'function'
        ? fn({ state: { fetchStatus: 'idle' } })
        : fn
    }

    renderToStaticMarkup(
      <ActiveSessionsList autoRefreshEnabled onSelectSession={() => {}} />
    )
    expect(queryInterval()).toBe(30_000)

    renderToStaticMarkup(
      <ActiveSessionsList
        autoRefreshEnabled
        defaultOpen
        onSelectSession={() => {}}
      />
    )
    expect(queryInterval()).toBe(5_000)

    renderToStaticMarkup(
      <ActiveSessionsList
        autoRefreshEnabled={false}
        defaultOpen
        onSelectSession={() => {}}
      />
    )
    expect(queryInterval()).toBe(false)
  })

  it('deduplicates nested Radix TooltipProvider instances while keeping standalone fallback', async () => {
    vi.resetModules()
    let providerRenders = 0
    vi.doMock('@radix-ui/react-tooltip', async () => {
      const actual = await vi.importActual<
        typeof import('@radix-ui/react-tooltip')
      >('@radix-ui/react-tooltip')
      return {
        ...actual,
        Provider: (props: React.ComponentProps<typeof actual.Provider>) => {
          providerRenders += 1
          return <actual.Provider {...props} />
        },
      }
    })
    try {
      const mod = await import('@/components/ui/tooltip')
      renderToStaticMarkup(
        <mod.TooltipProvider delayDuration={0}>
          <mod.Tooltip>
            <mod.TooltipTrigger>a</mod.TooltipTrigger>
            <mod.TooltipContent>1</mod.TooltipContent>
          </mod.Tooltip>
          <mod.Tooltip>
            <mod.TooltipTrigger>b</mod.TooltipTrigger>
            <mod.TooltipContent>2</mod.TooltipContent>
          </mod.Tooltip>
          <mod.Tooltip>
            <mod.TooltipTrigger>c</mod.TooltipTrigger>
            <mod.TooltipContent>3</mod.TooltipContent>
          </mod.Tooltip>
        </mod.TooltipProvider>
      )
      expect(providerRenders).toBe(1)

      providerRenders = 0
      renderToStaticMarkup(
        <mod.Tooltip>
          <mod.TooltipTrigger>solo</mod.TooltipTrigger>
          <mod.TooltipContent>s</mod.TooltipContent>
        </mod.Tooltip>
      )
      expect(providerRenders).toBe(1)
    } finally {
      vi.doUnmock('@radix-ui/react-tooltip')
      vi.resetModules()
    }
  })

  it('toggles data-live-shifting synchronously on enteredKeys and clears on timeout without extra rAF', () => {
    vi.useFakeTimers()
    vi.stubGlobal('window', {
      setInterval: globalThis.setInterval.bind(globalThis),
      clearInterval: globalThis.clearInterval.bind(globalThis),
    })
    const rafQueue = new Map<number, FrameRequestCallback>()
    let nextRafId = 1
    vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) => {
      const id = nextRafId++
      rafQueue.set(id, cb)
      return id
    })
    vi.stubGlobal('cancelAnimationFrame', (id: number) => {
      rafQueue.delete(id)
    })

    const rootEl = { dataset: {} as Record<string, string | undefined> }
    mockState.parentEl = {
      querySelectorAll: () => [],
    } as unknown as HTMLDivElement

    let busListener: ((meta: LiveMergeMeta) => void) | null = null
    const liveAnimationBus: LiveAnimationBus = {
      subscribe: (fn) => {
        busListener = fn
        return () => {
          busListener = null
        }
      },
    }

    mockState.captureHooks = true
    mockState.effects = []
    mockState.refs = []
    mockState.refCursor = 0
    mockState.stateValues = []
    mockState.stateCursor = 0
    const html = renderToStaticMarkup(
      <TooltipProvider>
        <VirtualizedLogsTable
          filters={{}}
          autoRefreshEnabled
          onOpenDetail={() => {}}
          liveAnimationBus={liveAnimationBus}
        />
      </TooltipProvider>
    )
    expect(html).toContain('data-logs-table=""')
    expect(html).not.toContain('transition-colors')

    // Inject fake root element into `tableRootRef` (first ref in VirtualizedLogsTable).
    mockState.refs[0].current = rootEl

    const cleanups = mockState.effects
      .map((e) => e())
      .filter((c): c is () => void => typeof c === 'function')
    expect(busListener).not.toBeNull()

    // Drain any mount-time rAFs (remeasure).
    for (const [id, cb] of [...rafQueue.entries()]) {
      rafQueue.delete(id)
      cb(16)
    }

    const beforeCount = rafQueue.size
    busListener!({ enteredKeys: ['req:r2'], settledKeys: [] })
    expect(rootEl.dataset.liveShifting).toBe('true')
    // Exactly 1 rAF scheduled (for data-live-enter); no extra rAF for data-live-shifting.
    expect(rafQueue.size - beforeCount).toBe(1)

    vi.advanceTimersByTime(220)
    expect(rootEl.dataset.liveShifting).toBeUndefined()

    // Re-trigger and verify unmount cleanup clears it immediately.
    busListener!({ enteredKeys: ['req:r3'], settledKeys: [] })
    expect(rootEl.dataset.liveShifting).toBe('true')
    for (const c of cleanups) c()
    expect(rootEl.dataset.liveShifting).toBeUndefined()
  })
})
