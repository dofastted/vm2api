import {
  Children,
  isValidElement,
  type ReactElement,
  type ReactNode,
} from 'react'
import {
  QueryClient,
  QueryClientProvider,
  keepPreviousData,
  type InfiniteData,
} from '@tanstack/react-query'
import type {
  ActiveSession,
  ActiveSessionsData,
  UsageLogCursor,
  UsageLogRow,
  UsageLogsBatchResult,
} from '@/types/panel-usage-logs'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import * as apiModule from '@/lib/api'
import {
  ActiveSessionsList,
  conversationsFirst,
  sessionInflightState,
} from './active-sessions-list'
import { SummaryTab } from './log-detail/summary-tab'
import { cacheReadTokenStyle } from './log-display'
import {
  DEFAULT_LOGS_APPEARANCE,
  LOGS_COLUMN_ORDER,
  LOGS_COLUMN_SPECS,
  clampColumnWidth,
  computeTableMinWidth,
  getColumnLayoutStyle,
  getLogsRowHeights,
  getLogsThemeClass,
  loadColumnWidths,
  loadLogsAppearance,
  saveColumnWidths,
  saveLogsAppearance,
} from './logs-display-prefs'
import {
  USAGE_LOGS_BATCH_QUERY_KEY,
  USAGE_LOGS_QUERY_KEY,
  activeSessionsQueryOptions,
  fetchUsageLogsPage,
  isUsageLogsFirstPageFetching,
  logStatsQueryOptions,
  mergeFirstUsageLogsPage,
  refreshUsageLogsQueries,
  requestLogQueryOptions,
  usageLogsBatchQueryOptions,
  usageLogsSummaryQueryOptions,
} from './queries'
import {
  LiveElapsedDuration,
  VirtualizedLogsTable,
} from './virtualized-logs-table'

const mockState = vi.hoisted(() => ({
  isMobile: false,
  capturedRowHeight: null as number | null,
  infiniteResult: null as null | Record<string, unknown>,
  activeSessionsResult: {
    data: undefined,
    isLoading: false,
    isError: false,
    error: null,
  } as {
    data: ActiveSessionsData | undefined
    isLoading: boolean
    isError?: boolean
    error?: Error | null
  },
  lastUseQueryOptions: null as null | Record<string, unknown>,
  lastInfiniteOptions: null as null | Record<string, unknown>,
  capturedItemKeys: [] as Array<string | number>,
  hookHarness: null as null | {
    values: unknown[]
    cursor: number
    effects: Array<() => void | (() => void)>
  },
  statefulHarness: null as null | {
    states: unknown[]
    stateCursor: number
    refs: Array<{ current: unknown }>
    refCursor: number
    memos: Array<{ value: unknown; deps: readonly unknown[] | undefined }>
    memoCursor: number
    callbacks: Array<{ fn: unknown; deps: readonly unknown[] | undefined }>
    callbackCursor: number
    effects: Array<{
      index: number
      fn: () => void | (() => void)
    }>
    cleanups: Array<(() => void) | undefined>
    prevDeps: Array<readonly unknown[] | undefined>
    effectCursor: number
  },
  showScrollToTop: false,
  parentEl: null as { scrollTop: number } | null,
  visibleIndices: null as number[] | null,
  scrollToTopSpy: vi.fn(),
  stableScrollToTop: () => {
    mockState.scrollToTopSpy()
  },
}))

function depsChanged(
  prev: readonly unknown[] | undefined,
  next: readonly unknown[] | undefined
) {
  return (
    !prev ||
    !next ||
    prev.length !== next.length ||
    next.some((d, idx) => !Object.is(d, prev[idx]))
  )
}

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      const sh = mockState.statefulHarness
      if (sh) {
        const index = sh.stateCursor++
        if (index >= sh.states.length) {
          sh.states[index] =
            typeof initial === 'function'
              ? (initial as () => unknown)()
              : initial
        }
        return [
          sh.states[index],
          (next: unknown) => {
            sh.states[index] =
              typeof next === 'function'
                ? (next as (prev: unknown) => unknown)(sh.states[index])
                : next
          },
        ]
      }
      const harness = mockState.hookHarness
      if (!harness) {
        return actual.useState(initial as never)
      }
      const index = harness.cursor++
      if (index >= harness.values.length) {
        harness.values[index] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        harness.values[index],
        (next: unknown) => {
          harness.values[index] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(harness.values[index])
              : next
        },
      ]
    },
    useRef: (initial: unknown) => {
      const sh = mockState.statefulHarness
      if (sh) {
        const index = sh.refCursor++
        if (index >= sh.refs.length) {
          sh.refs[index] = { current: initial }
        }
        return sh.refs[index]
      }
      return actual.useRef(initial)
    },
    useMemo: (factory: () => unknown, deps: readonly unknown[]) => {
      const sh = mockState.statefulHarness
      if (sh) {
        const index = sh.memoCursor++
        const prev = sh.memos[index]
        if (!prev || depsChanged(prev.deps, deps)) {
          sh.memos[index] = { value: factory(), deps }
        }
        return sh.memos[index].value
      }
      return actual.useMemo(factory, deps)
    },
    useCallback: (fn: unknown, deps: readonly unknown[]) => {
      const sh = mockState.statefulHarness
      if (sh) {
        const index = sh.callbackCursor++
        const prev = sh.callbacks[index]
        if (!prev || depsChanged(prev.deps, deps)) {
          sh.callbacks[index] = { fn, deps }
        }
        return sh.callbacks[index].fn
      }
      return actual.useCallback(fn as never, deps)
    },
    useEffect: (
      effect: () => void | (() => void),
      deps?: readonly unknown[]
    ) => {
      const sh = mockState.statefulHarness
      if (sh) {
        const index = sh.effectCursor++
        if (depsChanged(sh.prevDeps[index], deps)) {
          sh.prevDeps[index] = deps
          sh.effects.push({ index, fn: effect })
        }
        return
      }
      const harness = mockState.hookHarness
      if (harness) {
        harness.effects.push(effect)
        return
      }
      return actual.useEffect(effect, deps)
    },
  }
})

vi.mock('@/components/ui/tooltip', () => ({
  Tooltip: ({ children }: { children?: React.ReactNode }) => <>{children}</>,
  TooltipTrigger: ({ children }: { children?: React.ReactNode }) => (
    <>{children}</>
  ),
  TooltipContent: ({ children }: { children?: React.ReactNode }) => (
    <div data-slot='tooltip-content'>{children}</div>
  ),
  TooltipProvider: ({ children }: { children?: React.ReactNode }) => (
    <>{children}</>
  ),
}))

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children?: React.ReactNode }) => <a>{children}</a>,
}))

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useInfiniteQuery: (options: Record<string, unknown>) => {
      mockState.lastInfiniteOptions = options
      return mockState.infiniteResult
    },
    useQuery: (options: Record<string, unknown>) => {
      mockState.lastUseQueryOptions = options
      return mockState.activeSessionsResult
    },
  }
})

vi.mock('@/hooks/use-mobile', () => ({
  useIsMobile: () => mockState.isMobile,
}))

vi.mock('@/hooks/use-virtualized-infinite-list', async (importOriginal) => {
  const actual =
    await importOriginal<
      typeof import('@/hooks/use-virtualized-infinite-list')
    >()
  return {
    ...actual,
    useVirtualizedInfiniteList: (opts: {
      itemCount: number
      estimateSize: (index: number) => number
      getItemKey?: (index: number) => string | number
    }) => {
      const size = opts.estimateSize(0)
      mockState.capturedRowHeight = size
      const indices =
        mockState.visibleIndices ??
        Array.from({ length: opts.itemCount }, (_, index) => index)
      const keys: Array<string | number> = []
      const virtualItems = indices
        .filter((index) => index >= 0 && index < opts.itemCount)
        .map((index) => {
          const key = opts.getItemKey ? opts.getItemKey(index) : index
          keys.push(key)
          return { index, key, start: index * size, size }
        })
      mockState.capturedItemKeys = keys
      return {
        parentRef: { current: mockState.parentEl },
        rowVirtualizer: { getTotalSize: () => opts.itemCount * size },
        virtualItems,
        showScrollToTop: mockState.showScrollToTop,
        handleScroll: () => {},
        scrollToTop: mockState.stableScrollToTop,
        resetScrollPosition: () => {},
      }
    },
  }
})

function makeLogRow(overrides: Partial<UsageLogRow> = {}): UsageLogRow {
  return {
    id: 'log_001',
    requestId: 'req_001',
    createdAt: '2026-11-28T10:00:00.000Z',
    userId: 'u-1',
    userName: 'alice',
    keyId: 'k-1',
    keyName: 'key-main',
    sessionId: 'sess-1',
    clientSessionId: null,
    inboundDeviceId: null,
    providerName: 'acct-1',
    accountId: 'acc-1',
    vmId: 'vm-1',
    vmName: 'slot-01',
    model: 'claude-sonnet-4-6',
    originalModel: 'claude-sonnet-4-6',
    actualResponseModel: null,
    modelMismatch: 0,
    endpoint: '/v1/messages',
    protocol: 'anthropic.messages',
    method: 'POST',
    statusCode: 200,
    logMode: 'normal',
    inputTokens: 1200,
    outputTokens: 340,
    cacheCreationInputTokens: 0,
    cacheReadInputTokens: 0,
    cacheCreation5mInputTokens: 0,
    cacheCreation1hInputTokens: 0,
    cacheTtlApplied: null,
    totalTokens: 1540,
    costUsd: 0.012,
    actualCostUsd: 0.012,
    groupCostMultiplier: 1,
    costBreakdown: null,
    durationMs: 2450,
    firstByteMs: 300,
    ttftMs: 420,
    generationMs: 1900,
    stopReason: 'end_turn',
    attemptCount: 1,
    finalState: 'verified',
    via: 'go-worker-pool',
    stream: true,
    hasTools: false,
    serviceTier: null,
    upstreamServiceTier: null,
    speed: null,
    context1mApplied: null,
    reasoningEffort: null,
    errorClass: null,
    errorLabel: null,
    errorOwner: null,
    errorCode: null,
    errorMessage: null,
    jevState: null,
    blockedBy: null,
    blockedReason: null,
    userAgent: null,
    clientIp: '127.0.0.1',
    apiKeyPresented: null,
    specialSettings: [],
    providerChain: [],
    ...overrides,
  }
}

function makeSession(overrides: Partial<ActiveSession> = {}): ActiveSession {
  return {
    sessionId: 'sess-live-1',
    oneOff: false,
    clientSessionId: null,
    userName: 'alice',
    keyName: 'key-main',
    providerName: 'acct-1',
    vmId: 'vm-1',
    vmName: 'slot-01',
    model: 'claude-sonnet-4-6',
    firstAt: '2026-11-28T10:00:00.000Z',
    lastAt: '2026-11-28T10:01:00.000Z',
    requests: 3,
    lastStatus: 200,
    lastDurationMs: 1500,
    totalTokens: 4500,
    totalCost: 0.05,
    ...overrides,
  }
}

beforeEach(() => {
  mockState.isMobile = false
  mockState.capturedRowHeight = null
  mockState.infiniteResult = null
  mockState.activeSessionsResult = { data: undefined, isLoading: false }
  mockState.lastUseQueryOptions = null
  mockState.capturedItemKeys = []
  mockState.hookHarness = null
  mockState.statefulHarness = null
  mockState.showScrollToTop = false
  mockState.parentEl = null
  mockState.visibleIndices = null
  mockState.scrollToTopSpy = vi.fn()
})

afterEach(() => {
  mockState.hookHarness = null
  mockState.statefulHarness = null
  mockState.showScrollToTop = false
  mockState.parentEl = null
  mockState.visibleIndices = null
  vi.unstubAllGlobals()
  vi.useRealTimers()
})

describe('in-flight log row rendering and stable key transitions', () => {
  it('renders spinner, live phase label, active attempt node, attempt count, elapsed duration, and TTFT', () => {
    const startedAt = Date.now() - 3200
    const liveRow = makeLogRow({
      id: '0',
      requestId: 'req_live_42',
      statusCode: null,
      durationMs: null,
      ttftMs: null,
      costUsd: null,
      actualCostUsd: null,
      inputTokens: 0,
      outputTokens: 0,
      totalTokens: 0,
      vmId: null,
      vmName: null,
      providerName: null,
      in_flight: true,
      _live: {
        phase: 'streaming',
        attempt_count: 2,
        started_at: startedAt,
        ttft_ms: 480,
        vm_id: 'vm-live-2',
        active_provider: 'slot-live-02',
      },
    })
    mockState.infiniteResult = {
      data: { pages: [{ logs: [liveRow], nextCursor: null, hasMore: false }] },
      error: null,
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }

    const html = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled
        onOpenDetail={() => {}}
      />
    )

    expect(html).toContain('data-in-flight="true"')
    expect(html).toContain('data-live-phase="streaming"')
    expect(html).toContain('data-live-elapsed="true"')
    expect(html).toContain('animate-spin')
    expect(html).toContain('输出中')
    expect(html).toContain('slot-live-02')
    expect(html).toContain('第2次')
    expect(html).toContain('TTFT 480ms')
    expect(mockState.capturedItemKeys).toEqual(['req:req_live_42'])
  })

  it('mounts LiveElapsedDuration and ticks elapsed time even when backend returns non-null durationMs', () => {
    vi.useFakeTimers()
    const baseNow = new Date('2026-11-28T10:00:10.000Z').getTime()
    vi.setSystemTime(baseNow)
    vi.stubGlobal('window', {
      setInterval: (...args: Parameters<typeof setInterval>) =>
        globalThis.setInterval(...args),
      clearInterval: (id: ReturnType<typeof setInterval>) =>
        globalThis.clearInterval(id),
    })

    const liveRow = makeLogRow({
      id: 'live_req_backend_dur',
      requestId: 'req_backend_dur',
      statusCode: null,
      // 后端 usage-logs-view.mjs:765 对 in-flight 行始终返回当前计算后的 durationMs。
      durationMs: 1200,
      ttftMs: 420,
      costUsd: null,
      actualCostUsd: null,
      inputTokens: 0,
      outputTokens: 0,
      totalTokens: 0,
      in_flight: true,
      _live: {
        phase: 'streaming',
        attempt_count: 1,
        started_at: baseNow - 1200,
        ttft_ms: 420,
        vm_id: 'vm-live-1',
        active_provider: 'slot-live-01',
      },
    })
    mockState.infiniteResult = {
      data: { pages: [{ logs: [liveRow], nextCursor: null, hasMore: false }] },
      error: null,
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }

    const harness = {
      values: [] as unknown[],
      cursor: 0,
      effects: [] as Array<() => void | (() => void)>,
    }
    mockState.hookHarness = harness

    const renderTable = () => {
      harness.cursor = 0
      return renderToStaticMarkup(
        <VirtualizedLogsTable
          filters={{}}
          autoRefreshEnabled
          onOpenDetail={() => {}}
        />
      )
    }

    const initialHtml = renderTable()
    // 表格单元格与 Tooltip 两处均应挂载 LiveElapsedDuration，不被非空 durationMs 门控拦截。
    expect(initialHtml.match(/data-live-elapsed="true"/g)).toHaveLength(2)
    expect(
      initialHtml.match(/data-live-elapsed="true"[^>]*>1\.20s<\/span>/g)
    ).toHaveLength(2)

    const cleanups = harness.effects
      .map((effect) => effect())
      .filter((cleanup): cleanup is () => void => typeof cleanup === 'function')

    // 即使后端快照 row.durationMs 仍停留在 1200，每秒心跳也应持续递增展示耗时。
    vi.advanceTimersByTime(1000)
    const afterOneSecondHtml = renderTable()
    expect(
      afterOneSecondHtml.match(/data-live-elapsed="true"[^>]*>2\.20s<\/span>/g)
    ).toHaveLength(2)
    expect(afterOneSecondHtml).not.toContain('>1.20s</span>')

    vi.advanceTimersByTime(2000)
    const afterThreeSecondsHtml = renderTable()
    expect(
      afterThreeSecondsHtml.match(
        /data-live-elapsed="true"[^>]*>4\.20s<\/span>/g
      )
    ).toHaveLength(2)

    // 卸载清理后共享 1s 心跳定时器应停止，不再推进状态。
    for (const cleanup of cleanups) cleanup()
    vi.advanceTimersByTime(3000)
    const afterCleanupHtml = renderTable()
    expect(
      afterCleanupHtml.match(/data-live-elapsed="true"[^>]*>4\.20s<\/span>/g)
    ).toHaveLength(2)
  })

  it('falls back to row.durationMs when in-flight row lacks startedAtMs and avoids mounting live ticker', () => {
    const liveRowWithoutStart = makeLogRow({
      id: 'live_no_start',
      requestId: 'req_no_start',
      createdAt: '',
      statusCode: null,
      durationMs: 1200,
      in_flight: true,
      _live: { phase: 'routing' },
    })
    mockState.infiniteResult = {
      data: {
        pages: [
          { logs: [liveRowWithoutStart], nextCursor: null, hasMore: false },
        ],
      },
      error: null,
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }

    const html = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled
        onOpenDetail={() => {}}
      />
    )

    expect(html).toContain('data-in-flight="true"')
    expect(html).not.toContain('data-live-elapsed="true"')
    expect(html).toContain('1.20s')

    // LiveElapsedDuration 本身在无 startedAtMs 时亦回退显示 fallbackDurationMs 且不订阅定时器。
    const setIntervalSpy = vi.fn()
    vi.stubGlobal('window', {
      setInterval: setIntervalSpy,
      clearInterval: vi.fn(),
    })
    const harness = {
      values: [] as unknown[],
      cursor: 0,
      effects: [] as Array<() => void | (() => void)>,
    }
    mockState.hookHarness = harness
    const fallbackHtml = renderToStaticMarkup(
      <LiveElapsedDuration startedAtMs={null} fallbackDurationMs={1200} />
    )
    expect(fallbackHtml).toBe('<span>1.20s</span>')
    for (const effect of harness.effects) effect()
    expect(setIntervalSpy).not.toHaveBeenCalled()

    harness.cursor = 0
    expect(
      renderToStaticMarkup(<LiveElapsedDuration startedAtMs={null} />)
    ).toBe('<span>-</span>')
  })

  it('supports statusCode==null && _live fallback and distinct phase labels (routing/retrying/finalizing)', () => {
    const rows = [
      makeLogRow({
        id: 'tmp-1',
        requestId: 'req_routing',
        statusCode: null,
        durationMs: null,
        in_flight: undefined,
        _live: { phase: 'routing', started_at: Date.now() - 500 },
      }),
      makeLogRow({
        id: 'tmp-2',
        requestId: 'req_retrying',
        statusCode: null,
        durationMs: null,
        in_flight: true,
        _live: {
          phase: 'retrying',
          attempt_count: 3,
          started_at: Date.now() - 1500,
          vm_id: 'vm-retry-3',
        },
      }),
      makeLogRow({
        id: 'tmp-3',
        requestId: 'req_finalizing',
        statusCode: null,
        durationMs: null,
        in_flight: true,
        _live: { phase: 'finalizing', started_at: Date.now() - 2500 },
      }),
    ]
    mockState.infiniteResult = {
      data: { pages: [{ logs: rows, nextCursor: null, hasMore: false }] },
      error: null,
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }

    const html = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled
        onOpenDetail={() => {}}
      />
    )

    expect(html).toContain('路由中')
    expect(html).toContain('重试中')
    expect(html).toContain('vm-retry-3')
    expect(html).toContain('第3次')
    expect(html).toContain('收尾中')
    expect(mockState.capturedItemKeys).toEqual([
      'req:req_routing',
      'req:req_retrying',
      'req:req_finalizing',
    ])
  })

  it('preserves identical virtual item key when a row switches from Redis temp id to PG finalized id', () => {
    const inFlightRow = makeLogRow({
      id: 'live_req_switch_1',
      requestId: 'req_switch_1',
      statusCode: null,
      durationMs: 1000,
      in_flight: true,
      _live: { phase: 'streaming', started_at: Date.now() - 1000 },
    })
    mockState.infiniteResult = {
      data: {
        pages: [{ logs: [inFlightRow], nextCursor: null, hasMore: false }],
      },
      error: null,
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }
    const inFlightHtml = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled
        onOpenDetail={() => {}}
      />
    )
    const keyBefore = mockState.capturedItemKeys[0]
    expect(inFlightHtml).toContain('data-in-flight="true"')
    expect(inFlightHtml).toContain('data-live-elapsed="true"')

    const persistedRow = makeLogRow({
      id: 'log_998877665544',
      requestId: 'req_switch_1',
      statusCode: 200,
      durationMs: 1850,
      in_flight: false,
      _live: null,
    })
    mockState.infiniteResult = {
      data: {
        pages: [{ logs: [persistedRow], nextCursor: null, hasMore: false }],
      },
      error: null,
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }
    const finalizedHtml = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled
        onOpenDetail={() => {}}
      />
    )
    const keyAfter = mockState.capturedItemKeys[0]

    expect(keyBefore).toBe('req:req_switch_1')
    expect(keyAfter).toBe(keyBefore)
    expect(finalizedHtml).not.toContain('data-in-flight="true"')
    expect(finalizedHtml).not.toContain('data-live-elapsed="true"')
    expect(finalizedHtml).toContain('>200<')
    expect(finalizedHtml).toContain('1.85s')
  })

  it('renders SummaryTab in-flight banner instead of failure state when inspecting an active row', () => {
    const html = renderToStaticMarkup(
      <SummaryTab
        row={makeLogRow({
          id: '0',
          requestId: 'req_inspect_live',
          statusCode: null,
          durationMs: null,
          in_flight: true,
          _live: { phase: 'retrying', attempt_count: 2 },
        })}
        scrollToRedirect={false}
      />
    )
    expect(html).toContain('重试中')
    expect(html).toContain('进行中')
    expect(html).not.toContain('请求失败')
  })
})

describe('polling guards, multi-page anti-amplification, and summary decoupling', () => {
  it('enforces background pause, idle fetchStatus guard, and stops native multi-page cascade refetch', () => {
    let pollAllowed = true
    const opts = usageLogsBatchQueryOptions({
      filters: {},
      pollMs: 5000,
      shouldPoll: () => pollAllowed,
    })
    expect(opts.refetchIntervalInBackground).toBe(false)
    expect(opts.refetchOnWindowFocus).toBe(false)

    const intervalFn = opts.refetchInterval as (query: {
      state: { fetchStatus: string; data?: { pages: unknown[] } }
    }) => number | false

    // Single page + idle + poll allowed -> polls at 5000ms
    expect(
      intervalFn({ state: { fetchStatus: 'idle', data: { pages: [{}] } } })
    ).toBe(5000)

    // Overlapping fetch in progress -> pauses
    expect(
      intervalFn({ state: { fetchStatus: 'fetching', data: { pages: [{}] } } })
    ).toBe(false)

    // Multi-page loaded -> disables native infinite cascade refetch (handled by head-only merge)
    expect(
      intervalFn({
        state: { fetchStatus: 'idle', data: { pages: [{}, {}, {}] } },
      })
    ).toBe(false)

    // Auto-refresh off or scrolled >500px -> pauses
    pollAllowed = false
    expect(
      intervalFn({ state: { fetchStatus: 'idle', data: { pages: [{}] } } })
    ).toBe(false)
  })

  it('merges refreshed page 0 into multi-page cache without dropping bridged rows or retaining vanished in-flight rows', () => {
    const r3Live = makeLogRow({
      id: 'live_3',
      requestId: 'req_3',
      statusCode: null,
      in_flight: true,
      _live: { phase: 'streaming' },
    })
    const rVanishedLive = makeLogRow({
      id: 'live_vanished',
      requestId: 'req_vanished',
      statusCode: null,
      in_flight: true,
      _live: { phase: 'routing' },
    })
    const r2 = makeLogRow({ id: 'log_2', requestId: 'req_2' })
    const r1 = makeLogRow({ id: 'log_1', requestId: 'req_1' })
    const r0 = makeLogRow({ id: 'log_0', requestId: 'req_0' })

    const prev: InfiniteData<UsageLogsBatchResult, UsageLogCursor | null> = {
      pages: [
        {
          logs: [rVanishedLive, r3Live, r2, r1],
          nextCursor: { createdAt: r1.createdAt, id: r1.id },
          hasMore: true,
        },
        {
          logs: [r0],
          nextCursor: null,
          hasMore: false,
        },
      ],
      pageParams: [null, { createdAt: r1.createdAt, id: r1.id }],
    }

    const r4New = makeLogRow({
      id: 'live_4',
      requestId: 'req_4',
      statusCode: null,
      in_flight: true,
      _live: { phase: 'routing' },
    })
    const r3Finalized = makeLogRow({
      id: 'log_3',
      requestId: 'req_3',
      statusCode: 200,
      in_flight: false,
    })

    const merged = mergeFirstUsageLogsPage(prev, {
      logs: [r4New, r3Finalized, r2],
      nextCursor: { createdAt: r2.createdAt, id: r2.id },
      hasMore: true,
    })

    // Page 1 preserved untouched; page 0 has new live row + finalized req_3 + overlapping r2 + bridged r1, without vanished in-flight row
    expect(merged.pages).toHaveLength(2)
    expect(merged.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_4',
      'req_3',
      'req_2',
      'req_1',
    ])
    expect(merged.pages[0].logs[1].id).toBe('log_3')
    expect(merged.pages[0].logs[1].in_flight).toBe(false)
    expect(merged.pages[1].logs.map((r) => r.requestId)).toEqual(['req_0'])
  })

  it('resets disconnected multi-page cache when fresh page 0 no longer overlaps, and preserves empty filtered scan chunks', () => {
    const oldRow = makeLogRow({ id: 'log_old_1', requestId: 'req_old_1' })
    const page2Row = makeLogRow({ id: 'log_old_2', requestId: 'req_old_2' })
    const prev: InfiniteData<UsageLogsBatchResult, UsageLogCursor | null> = {
      pages: [
        {
          logs: [oldRow],
          nextCursor: { createdAt: oldRow.createdAt, id: oldRow.id },
          hasMore: true,
        },
        { logs: [page2Row], nextCursor: null, hasMore: false },
      ],
      pageParams: [null, { createdAt: oldRow.createdAt, id: oldRow.id }],
    }

    // Empty filtered scan chunk with hasMore=true preserves existing pages
    const preserved = mergeFirstUsageLogsPage(prev, {
      logs: [],
      nextCursor: { createdAt: oldRow.createdAt, id: oldRow.id },
      hasMore: true,
    })
    expect(preserved).toBe(prev)

    // Completely newer page with zero overlap resets cleanly to page 0
    const brandNew = makeLogRow({ id: 'log_new_1', requestId: 'req_new_1' })
    const reset = mergeFirstUsageLogsPage(prev, {
      logs: [brandNew],
      nextCursor: { createdAt: brandNew.createdAt, id: brandNew.id },
      hasMore: true,
    })
    expect(reset.pages).toHaveLength(1)
    expect(reset.pages[0].logs.map((r) => r.requestId)).toEqual(['req_new_1'])
  })

  it('keeps summary statistics query decoupled from 5s list polling and enables keepPreviousData', () => {
    const summaryOpts = usageLogsSummaryQueryOptions({ model: 'claude' })
    expect(summaryOpts.refetchInterval).toBe(false)
    expect(summaryOpts.refetchOnWindowFocus).toBe(false)
    expect(summaryOpts.placeholderData).toBe(keepPreviousData)

    const batchOpts = usageLogsBatchQueryOptions({
      filters: { model: 'claude' },
      pollMs: 5000,
      shouldPoll: () => false,
    })
    expect(batchOpts.placeholderData).toBe(keepPreviousData)

    mockState.infiniteResult = {
      data: {
        pages: [
          {
            logs: [makeLogRow({ id: 'log_prev', requestId: 'req_prev' })],
            nextCursor: null,
            hasMore: false,
          },
        ],
      },
      error: null,
      isLoading: false,
      isPlaceholderData: true,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }
    const html = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{ model: 'claude' }}
        autoRefreshEnabled
        onOpenDetail={() => {}}
      />
    )
    expect(html).toContain('data-placeholder="true"')
    expect(html).toContain('opacity-60')
    expect(html).toContain('motion-reduce:transition-none')
    expect(html).toContain('更新中...')
    expect(html).not.toContain('animate-spin')
    expect(html).toContain('data-logs-header=""')
  })
})

describe('ActiveSessionsList auto-refresh control and in_progress rendering', () => {
  it('stops polling when autoRefreshEnabled is false and guards idle/background when true', () => {
    const disabledOpts = activeSessionsQueryOptions(false)
    expect(disabledOpts.refetchInterval).toBe(false)
    expect(disabledOpts.refetchIntervalInBackground).toBe(false)

    const enabledOpts = activeSessionsQueryOptions(true)
    expect(enabledOpts.refetchIntervalInBackground).toBe(false)
    const intervalFn = enabledOpts.refetchInterval as (query: {
      state: { fetchStatus: string }
    }) => number | false
    expect(intervalFn({ state: { fetchStatus: 'idle' } })).toBe(5000)
    expect(intervalFn({ state: { fetchStatus: 'fetching' } })).toBe(false)
  })

  it('passes autoRefreshEnabled=false to useQuery when disabled on ActiveSessionsList', () => {
    mockState.activeSessionsResult = {
      data: { minutes: 5, total: 0, oneOffTotal: 0, sessions: [] },
      isLoading: false,
    }
    renderToStaticMarkup(
      <ActiveSessionsList
        autoRefreshEnabled={false}
        onSelectSession={() => {}}
      />
    )
    expect(mockState.lastUseQueryOptions?.refetchInterval).toBe(false)
  })

  it('lists one-offs after conversations itself, keeping the newest-first feed order within each group', () => {
    // The API is newest first and no longer demotes one-offs (the statistics
    // panel reads the same feed); this list does the demotion.
    const feed = [
      makeSession({ sessionId: 'side-new', oneOff: true, requests: 1 }),
      makeSession({ sessionId: 'conv-a' }),
      makeSession({ sessionId: 'side-old', oneOff: true, requests: 1 }),
      makeSession({ sessionId: 'conv-b' }),
    ]
    expect(conversationsFirst(feed).map((s) => s.sessionId)).toEqual([
      'conv-a',
      'conv-b',
      'side-new',
      'side-old',
    ])
    expect(feed.map((s) => s.sessionId)).toEqual([
      'side-new',
      'conv-a',
      'side-old',
      'conv-b',
    ])

    mockState.activeSessionsResult = {
      data: { minutes: 5, total: 4, oneOffTotal: 2, sessions: feed },
      isLoading: false,
    }
    const collapsedHtml = renderToStaticMarkup(
      <ActiveSessionsList autoRefreshEnabled onSelectSession={() => {}} />
    )
    expect(collapsedHtml).toContain('2 个 Session')
    expect(collapsedHtml).toContain(' + 2 个一次性')
    expect(collapsedHtml).not.toContain('title="Session conv-a')

    const html = renderToStaticMarkup(
      <ActiveSessionsList
        autoRefreshEnabled
        defaultOpen
        onSelectSession={() => {}}
      />
    )
    const at = (id: string) => html.indexOf(`title="Session ${id}`)
    expect(at('conv-a')).toBeGreaterThan(-1)
    expect(at('conv-a')).toBeLessThan(at('conv-b'))
    expect(at('conv-b')).toBeLessThan(at('side-new'))
    expect(at('side-new')).toBeLessThan(at('side-old'))
    expect(html).toContain('2 个 Session')
    expect(html).toContain(' + 2 个一次性')
  })

  it('renders in_progress badge with inflight_count and distinguishes completed sessions', () => {
    expect(
      sessionInflightState(
        makeSession({ in_progress: true, inflight_count: 3 })
      )
    ).toEqual({ inProgress: true, inflightCount: 3 })
    expect(sessionInflightState(makeSession({ inflight_count: 1 }))).toEqual({
      inProgress: true,
      inflightCount: 1,
    })
    expect(
      sessionInflightState(
        makeSession({ in_progress: false, inflight_count: 0 })
      )
    ).toEqual({ inProgress: false, inflightCount: 0 })

    mockState.activeSessionsResult = {
      data: {
        minutes: 5,
        total: 3,
        oneOffTotal: 0,
        sessions: [
          makeSession({
            sessionId: 'sess-concurrent',
            userName: 'bob',
            in_progress: true,
            inflight_count: 2,
          }),
          makeSession({
            sessionId: 'sess-single',
            userName: 'carol',
            in_progress: true,
            inflight_count: 1,
          }),
          makeSession({
            sessionId: 'sess-done',
            userName: 'dave',
            in_progress: false,
            inflight_count: 0,
            lastStatus: 200,
          }),
        ],
      },
      isLoading: false,
    }

    const collapsedHtml = renderToStaticMarkup(
      <ActiveSessionsList autoRefreshEnabled onSelectSession={() => {}} />
    )
    expect(collapsedHtml).toContain('3 个 Session')
    expect(collapsedHtml).toContain('2 进行中')
    expect(collapsedHtml).not.toContain('进行中 ×2')
    expect(collapsedHtml).not.toContain('title="Session sess-concurrent')

    const html = renderToStaticMarkup(
      <ActiveSessionsList
        autoRefreshEnabled
        defaultOpen
        onSelectSession={() => {}}
      />
    )

    expect(typeof mockState.lastUseQueryOptions?.refetchInterval).toBe(
      'function'
    )
    expect(html).toContain('2 进行中')
    expect(html).toContain('进行中 ×2')
    expect(html).toContain('data-slot="session-in-progress"')
    expect(html).toContain('animate-spin')
    expect(html).toContain('bob')
    expect(html).toContain('carol')
    expect(html).toContain('dave')
  })

  it('renders error state instead of empty state when active sessions load fails without stale data', () => {
    mockState.activeSessionsResult = {
      data: undefined,
      isLoading: false,
      isError: true,
      error: new Error('network down'),
    }
    const collapsedError = renderToStaticMarkup(
      <ActiveSessionsList autoRefreshEnabled onSelectSession={() => {}} />
    )
    expect(collapsedError).toContain('活跃 Session 加载失败')
    expect(collapsedError).not.toContain('0 个 Session')

    const expandedError = renderToStaticMarkup(
      <ActiveSessionsList
        autoRefreshEnabled
        defaultOpen
        onSelectSession={() => {}}
      />
    )
    expect(expandedError).toContain('活跃 Session 加载失败：network down')
    expect(expandedError).not.toContain('暂无活跃 Session')

    mockState.activeSessionsResult = {
      data: {
        minutes: 5,
        total: 1,
        oneOffTotal: 0,
        sessions: [makeSession({ sessionId: 'sess-ok', userName: 'alice' })],
      },
      isLoading: false,
      isError: true,
      error: new Error('transient refresh error'),
    }
    const staleHtml = renderToStaticMarkup(
      <ActiveSessionsList
        autoRefreshEnabled
        defaultOpen
        onSelectSession={() => {}}
      />
    )
    expect(staleHtml).toContain('alice')
    expect(staleHtml).not.toContain('活跃 Session 加载失败')
  })
})

describe('request log detail fetch, log stats key, and batch-only reset refresh', () => {
  it('fetches request-log item only without unused /attempts request', async () => {
    const calls: string[] = []
    const apiSpy = vi.spyOn(apiModule, 'api').mockImplementation((path) => {
      calls.push(path)
      return Promise.resolve({ item: { id: 'req/1' } })
    })
    try {
      const opts = requestLogQueryOptions('req/1')
      const result = await (opts.queryFn as () => Promise<unknown>)()
      expect(calls).toEqual(['/api/panel/request-logs/req%2F1'])
      expect(result).toEqual({ item: { id: 'req/1' } })

      apiSpy.mockRejectedValueOnce(new Error('not found'))
      await expect(
        (requestLogQueryOptions('req_2').queryFn as () => Promise<unknown>)()
      ).rejects.toThrow('not found')
    } finally {
      apiSpy.mockRestore()
    }
  })

  it('omits unused bucket parameter in logStatsQueryOptions while keeping bucket=hour endpoint', async () => {
    const apiSpy = vi.spyOn(apiModule, 'api').mockResolvedValue({})
    try {
      const opts = logStatsQueryOptions('2026-12-01T00:00:00.000Z')
      expect(opts.queryKey).toEqual([
        'panel',
        'request-logs-stats',
        '2026-12-01T00:00:00.000Z',
      ])
      await (opts.queryFn as () => Promise<unknown>)()
      expect(apiSpy).toHaveBeenCalledWith(
        '/api/panel/request-logs/stats?bucket=hour&since=2026-12-01T00%3A00%3A00.000Z'
      )
    } finally {
      apiSpy.mockRestore()
    }
  })

  it('resets only batch infinite queries and invalidates non-batch usage-logs subkeys', async () => {
    const qc = new QueryClient()
    const resetSpy = vi.spyOn(qc, 'resetQueries').mockResolvedValue()
    const invalidateSpy = vi.spyOn(qc, 'invalidateQueries').mockResolvedValue()

    await refreshUsageLogsQueries(qc)

    expect(resetSpy).toHaveBeenCalledTimes(1)
    expect(resetSpy).toHaveBeenCalledWith({
      queryKey: USAGE_LOGS_BATCH_QUERY_KEY,
    })
    expect(invalidateSpy).toHaveBeenCalledTimes(1)
    const arg = invalidateSpy.mock.calls[0]?.[0] as {
      queryKey: readonly unknown[]
      predicate: (query: { queryKey: readonly unknown[] }) => boolean
    }
    expect(arg.queryKey).toEqual(USAGE_LOGS_QUERY_KEY)
    expect(
      arg.predicate({ queryKey: ['panel', 'usage-logs', 'batch', {}] })
    ).toBe(false)
    expect(
      arg.predicate({ queryKey: ['panel', 'usage-logs', 'summary', {}] })
    ).toBe(true)
    expect(
      arg.predicate({ queryKey: ['panel', 'usage-logs', 'active-sessions'] })
    ).toBe(true)
    expect(
      arg.predicate({ queryKey: ['panel', 'usage-logs', 'overview', 'UTC'] })
    ).toBe(true)
  })

  it('renders 0 instead of dash for completed Codex/Gemini rows with null cacheCreationInputTokens, while keeping reported values and in-flight dash', () => {
    const codexRow = makeLogRow({
      id: 'log_codex_null_cw',
      requestId: 'req_codex_null_cw',
      model: 'gpt-5.4',
      endpoint: '/v1/responses',
      protocol: 'openai.responses',
      inputTokens: 823,
      outputTokens: 58,
      cacheCreationInputTokens: null,
      cacheReadInputTokens: 240128,
    })
    const geminiWriteRow = makeLogRow({
      id: 'log_gem_cw',
      requestId: 'req_gem_cw',
      model: 'gemini-4-neon',
      endpoint: '/v1beta/models/gemini-4-neon:generateContent',
      protocol: 'google.gemini',
      inputTokens: 300,
      outputTokens: 60,
      cacheCreationInputTokens: 1500,
      cacheReadInputTokens: 700,
    })
    const inFlightRow = makeLogRow({
      id: '0',
      requestId: 'req_inflight_cw',
      statusCode: null,
      inputTokens: 0,
      outputTokens: 0,
      cacheCreationInputTokens: null,
      cacheReadInputTokens: 0,
      in_flight: true,
      _live: {
        phase: 'streaming',
        started_at: Date.now() - 1000,
        attempt_count: 2,
      },
    })
    const errDesktopRow = makeLogRow({
      id: 'log_desktop_err',
      requestId: 'req_desktop_err',
      statusCode: 429,
      errorCode: 'rate_limit_error',
      errorLabel: '触发限流',
    })
    mockState.infiniteResult = {
      data: {
        pages: [
          {
            logs: [codexRow, geminiWriteRow, inFlightRow, errDesktopRow],
            nextCursor: null,
            hasMore: false,
          },
        ],
      },
      error: null,
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }

    const html = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled={false}
        onOpenDetail={() => {}}
      />
    )

    // The cell reads "写<value>"; the label sits in its own span.
    expect(html).toContain('写</span>0</span>')
    expect(html).toContain('写</span>1.5K</span>')
    expect(html).not.toContain('写</span>-</span>')
    // Tokens column displays actual total loaded input tokens (uncached + cache write + cache read).
    expect(html).toContain('↑</span>240.95K</span>')
    expect(html).toContain('↑</span>2.5K</span>')
    // Desktop rows keep status tooltips for both in-flight (phase + attempt) and error rows.
    expect(html).toContain('请求进行中 · 输出中（第 2 次尝试）')
    expect(html).toContain('触发限流（rate_limit_error）')
  })

  it('displays actualInputTokens in Tokens column when persona prompt tokens are hidden from billed inputTokens', () => {
    const hiddenPromptRow = makeLogRow({
      id: 'log_hidden_prompt',
      requestId: 'req_hidden_prompt',
      model: 'claude-sonnet-5-5',
      inputTokens: 13,
      actualInputTokens: 12413,
      outputTokens: 25,
      cacheCreationInputTokens: 0,
      cacheReadInputTokens: 0,
    })
    mockState.infiniteResult = {
      data: {
        pages: [{ logs: [hiddenPromptRow], nextCursor: null, hasMore: false }],
      },
      error: null,
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }

    const html = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled={false}
        onOpenDetail={() => {}}
      />
    )
    expect(html).toContain('↑</span>12.41K</span>')
    expect(html).toContain('注入提示词(不计费): 12.4K')
  })

  it('renders compact mobile card rows without min-w-[900px] table header when useIsMobile is true', () => {
    mockState.isMobile = true
    const errRow = makeLogRow({
      id: 'log_mobile_1',
      requestId: 'req_mobile_1',
      statusCode: 429,
      errorCode: 'rate_limit_error',
      errorLabel: '限流',
      model: 'claude-opus-4-6',
      originalModel: 'claude-opus-4-6',
      vmName: 'slot-m1',
      durationMs: 1850,
      ttftMs: 320,
      inputTokens: 2000,
      outputTokens: 500,
      costUsd: 0.025,
      actualCostUsd: 0.025,
    })
    const liveMobileRow = makeLogRow({
      id: 'log_mobile_live',
      requestId: 'req_mobile_live',
      statusCode: null,
      in_flight: true,
      _live: {
        phase: 'retrying',
        started_at: Date.now() - 1000,
        attempt_count: 3,
      },
    })
    mockState.infiniteResult = {
      data: {
        pages: [
          { logs: [errRow, liveMobileRow], nextCursor: null, hasMore: false },
        ],
      },
      error: null,
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }

    const html = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled={false}
        onOpenDetail={() => {}}
      />
    )
    expect(mockState.capturedRowHeight).toBe(88)
    expect(html).toContain('data-layout="mobile-cards"')
    expect(html).toContain('data-slot="mobile-log-row"')
    expect(html).not.toContain('min-w-[900px]')
    expect(html).toContain('429')
    expect(html).toContain('限流')
    expect(html).toContain('限流（rate_limit_error）')
    expect(html).toContain('请求进行中 · 重试中（第 3 次尝试）')
    expect(html).not.toMatch(/<button\b[^>]*>(?:(?!<\/button>).)*<button\b/s)
    expect(html).toContain('claude-opus-4-6')
    expect(html).toContain('slot-m1')
    expect(html).toContain('1.85s')
    expect(html).toContain('TTFT 320ms')
    expect(html).toContain('↑2K ↓500')
    expect(html).toContain('$0.025')

    const hiddenVmHtml = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled={false}
        hiddenColumns={['provider']}
        onOpenDetail={() => {}}
      />
    )
    expect(hiddenVmHtml).not.toContain('slot-m1')
  })
})

function createMemoryStorage() {
  const store = new Map<string, string>()
  return {
    getItem: (key: string) => (store.has(key) ? store.get(key)! : null),
    setItem: (key: string, value: string) => {
      store.set(key, String(value))
    },
    removeItem: (key: string) => {
      store.delete(key)
    },
    clear: () => {
      store.clear()
    },
    store,
  }
}

describe('logs display prefs (column widths, font size, themes)', () => {
  it('clamps column widths, computes layout styles, and computes table minWidth', () => {
    expect(clampColumnWidth('model', 20)).toBe(LOGS_COLUMN_SPECS.model.minWidth)
    expect(clampColumnWidth('model', 9999)).toBe(
      LOGS_COLUMN_SPECS.model.maxWidth
    )
    expect(clampColumnWidth('model', 224.6)).toBe(225)
    expect(clampColumnWidth('model', Number.NaN)).toBe(
      LOGS_COLUMN_SPECS.model.defaultWidth
    )

    expect(getColumnLayoutStyle('model')).toEqual({
      minWidth: LOGS_COLUMN_SPECS.model.minWidth,
      flex: `${LOGS_COLUMN_SPECS.model.defaultFlex} 1 0%`,
    })
    expect(getColumnLayoutStyle('model', { model: 260 })).toEqual({
      width: 260,
      minWidth: 260,
      flex: '0 0 260px',
    })
    expect(getColumnLayoutStyle('model', { model: 10 })).toEqual({
      width: LOGS_COLUMN_SPECS.model.minWidth,
      minWidth: LOGS_COLUMN_SPECS.model.minWidth,
      flex: `0 0 ${LOGS_COLUMN_SPECS.model.minWidth}px`,
    })

    expect(computeTableMinWidth(['time', 'model', 'status'])).toBe(900)
    expect(
      computeTableMinWidth(LOGS_COLUMN_ORDER, {
        provider: 420,
        model: 480,
      })
    ).toBeGreaterThan(900)
  })

  it('round-trips and sanitizes column widths and appearance prefs in localStorage', () => {
    const storage = createMemoryStorage()
    vi.stubGlobal('localStorage', storage)

    expect(loadColumnWidths('alice')).toEqual({})
    saveColumnWidths('alice', { model: 310, time: 10 })
    expect(loadColumnWidths('alice')).toEqual({
      model: 310,
      time: LOGS_COLUMN_SPECS.time.minWidth,
    })
    saveColumnWidths('alice', {})
    expect(storage.getItem('vm2api-column-widths:usage-logs:alice')).toBeNull()

    storage.setItem('vm2api-column-widths:usage-logs:alice', '{not-json')
    expect(loadColumnWidths('alice')).toEqual({})

    storage.setItem(
      'vm2api-column-widths:usage-logs:alice',
      JSON.stringify({ model: 280, unknownCol: 200, time: 'bad' })
    )
    expect(loadColumnWidths('alice')).toEqual({ model: 280 })

    expect(loadLogsAppearance('alice')).toEqual(DEFAULT_LOGS_APPEARANCE)
    saveLogsAppearance('alice', { fontSize: 'lg', colorTheme: 'claude' })
    expect(loadLogsAppearance('alice')).toEqual({
      fontSize: 'lg',
      colorTheme: 'claude',
    })

    storage.setItem('vm2api-logs-appearance:alice', 'invalid{json')
    expect(loadLogsAppearance('alice')).toEqual(DEFAULT_LOGS_APPEARANCE)

    storage.setItem(
      'vm2api-logs-appearance:alice',
      JSON.stringify({ fontSize: 'giant', colorTheme: 'neon-pink' })
    )
    expect(loadLogsAppearance('alice')).toEqual(DEFAULT_LOGS_APPEARANCE)

    expect(getLogsRowHeights('xs')).toEqual({ desktop: 44, mobile: 80 })
    expect(getLogsRowHeights('lg')).toEqual({ desktop: 66, mobile: 104 })
    expect(getLogsThemeClass('gemini')).toBe('logs-theme-gemini')
  })
})

describe('VirtualizedLogsTable column resize, appearance, and progressive cache-read tiers', () => {
  it('renders resize handles, syncs custom column widths across header and rows, and applies font size & theme classes', () => {
    const row = makeLogRow({
      id: 'log_appearance_1',
      requestId: 'req_appearance_1',
      vmName: 'slot-scale-01',
      cacheReadInputTokens: 0,
    })
    const nonBillingEvenRow = makeLogRow({
      id: 'log_appearance_non_billing',
      requestId: 'req_appearance_non_billing',
      endpoint: '/v1/messages/count_tokens',
      cacheReadInputTokens: 0,
    })
    mockState.infiniteResult = {
      data: {
        pages: [
          {
            logs: [row, nonBillingEvenRow],
            nextCursor: null,
            hasMore: false,
          },
        ],
      },
      error: null,
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }

    const claudeHtml = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled={false}
        hiddenColumns={['ip', 'sessionId']}
        columnWidths={{ model: 260, provider: 240 }}
        appearance={{ fontSize: 'lg', colorTheme: 'claude' }}
        onOpenDetail={() => {}}
      />
    )

    expect(mockState.capturedRowHeight).toBe(66)
    expect(claudeHtml).toContain('data-logs-table=""')
    expect(claudeHtml).toContain('role="table"')
    expect(claudeHtml).toContain('role="columnheader"')
    expect(claudeHtml).toContain('role="cell"')
    expect(claudeHtml).not.toContain('role="button"')
    expect(claudeHtml).toContain('data-logs-font-size="lg"')
    expect(claudeHtml).toContain('logs-theme-claude')
    expect(claudeHtml).toContain('data-logs-header=""')
    expect(claudeHtml).toContain('data-logs-row=""')
    expect(claudeHtml).toContain('data-logs-resize-handle=""')
    expect(claudeHtml).toContain('role="separator"')
    expect(claudeHtml).toContain('aria-orientation="vertical"')
    expect(claudeHtml).toContain('aria-label="调整计费模型列宽"')
    // Hidden columns should not render handles.
    expect(claudeHtml).not.toContain('aria-label="调整IP列宽"')
    // ProviderCell must use logs-text-mono instead of hardcoded text-xs so font-size presets scale it.
    expect(claudeHtml).toContain(
      'class="logs-text-mono min-w-0 truncate font-mono">slot-scale-01</span>'
    )
    // Even non-billing rows should keep their muted background without data-row-even striping override.
    expect(claudeHtml).not.toContain('data-row-even="true"')
    // Custom width style must apply to both header cell and body row cells for the same column.
    const modelWidthMatches = claudeHtml.match(
      /data-col="model" style="width:260px;min-width:260px;flex:0 0 260px"/g
    )
    expect(modelWidthMatches).toHaveLength(3)
    const providerWidthMatches = claudeHtml.match(
      /data-col="provider" style="width:240px;min-width:240px;flex:0 0 240px"/g
    )
    expect(providerWidthMatches).toHaveLength(3)

    const geminiHtml = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled={false}
        appearance={{ fontSize: 'xs', colorTheme: 'gemini' }}
        onOpenDetail={() => {}}
      />
    )
    expect(mockState.capturedRowHeight).toBe(44)
    expect(geminiHtml).toContain('data-logs-font-size="xs"')
    expect(geminiHtml).toContain('logs-theme-gemini')
  })

  it('renders progressive data-cache-read-tier attributes and Tailwind color classes on desktop and mobile cache-read spans', () => {
    const tierCases = [
      { id: 'cr_0', tokens: 0, tier: 'none' },
      { id: 'cr_400k', tokens: 420_000, tier: 't400k' },
      { id: 'cr_500k', tokens: 560_000, tier: 't500k' },
      { id: 'cr_1m', tokens: 1_250_000, tier: 't1m' },
      { id: 'cr_2m', tokens: 2_500_000, tier: 't2m' },
    ] as const

    const rows = tierCases.map((tc) =>
      makeLogRow({
        id: tc.id,
        requestId: `req_${tc.id}`,
        cacheReadInputTokens: tc.tokens,
      })
    )
    mockState.infiniteResult = {
      data: { pages: [{ logs: rows, nextCursor: null, hasMore: false }] },
      error: null,
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }

    const desktopHtml = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled={false}
        onOpenDetail={() => {}}
      />
    )

    for (const tc of tierCases) {
      const style = cacheReadTokenStyle(tc.tokens)
      expect(style.tier).toBe(tc.tier)
      expect(desktopHtml).toContain(
        `data-cache-read-tier="${tc.tier}" class="${style.className}"`
      )
      if (tc.tier !== 'none') {
        expect(desktopHtml).toContain(`(${style.label})`)
      }
    }

    mockState.isMobile = true
    const mobileHtml = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled={false}
        appearance={{ fontSize: 'md', colorTheme: 'ops' }}
        onOpenDetail={() => {}}
      />
    )
    expect(mockState.capturedRowHeight).toBe(96)
    expect(mobileHtml).toContain('logs-theme-ops')
    expect(mobileHtml).toContain('data-cache-read-tier="t400k"')
    expect(mobileHtml).toContain('data-cache-read-tier="t500k"')
    expect(mobileHtml).toContain('data-cache-read-tier="t1m"')
    expect(mobileHtml).toContain('data-cache-read-tier="t2m"')
    expect(mobileHtml).toContain(cacheReadTokenStyle(560_000).className)
  })
})

function createStatefulTableHarness(): NonNullable<
  typeof mockState.statefulHarness
> {
  return {
    states: [],
    stateCursor: 0,
    refs: [],
    refCursor: 0,
    memos: [],
    memoCursor: 0,
    callbacks: [],
    callbackCursor: 0,
    effects: [],
    cleanups: [],
    prevDeps: [],
    effectCursor: 0,
  }
}

function stepTable(
  harness: NonNullable<typeof mockState.statefulHarness>,
  props: Parameters<typeof VirtualizedLogsTable>[0],
  qc?: QueryClient
) {
  harness.stateCursor = 0
  harness.refCursor = 0
  harness.memoCursor = 0
  harness.callbackCursor = 0
  harness.effectCursor = 0
  let tree: ReactElement | null = null
  function Probe() {
    mockState.statefulHarness = harness
    try {
      tree = VirtualizedLogsTable(props) as ReactElement
    } finally {
      mockState.statefulHarness = null
    }
    return tree
  }
  const html = renderToStaticMarkup(
    qc ? (
      <QueryClientProvider client={qc}>
        <Probe />
      </QueryClientProvider>
    ) : (
      <Probe />
    )
  )
  const pending = harness.effects.splice(0, harness.effects.length)
  for (const effect of pending) {
    harness.cleanups[effect.index]?.()
    const cleanup = effect.fn()
    harness.cleanups[effect.index] =
      typeof cleanup === 'function' ? cleanup : undefined
  }
  return { html, tree: tree! }
}

function unmountTableHarness(
  harness: NonNullable<typeof mockState.statefulHarness>
) {
  for (const cleanup of harness.cleanups) {
    cleanup?.()
  }
}

function findElement(
  node: ReactNode,
  pred: (el: ReactElement<Record<string, unknown>>) => boolean
): ReactElement<Record<string, unknown>> | undefined {
  if (!isValidElement<Record<string, unknown>>(node)) return undefined
  if (pred(node)) return node
  for (const child of Children.toArray(node.props.children as ReactNode)) {
    const hit = findElement(child, pred)
    if (hit) return hit
  }
  return undefined
}

function findAllElements(
  node: ReactNode,
  pred: (el: ReactElement<Record<string, unknown>>) => boolean,
  acc: Array<ReactElement<Record<string, unknown>>> = []
): Array<ReactElement<Record<string, unknown>>> {
  if (!isValidElement<Record<string, unknown>>(node)) return acc
  if (pred(node)) acc.push(node)
  for (const child of Children.toArray(node.props.children as ReactNode)) {
    findAllElements(child, pred, acc)
  }
  return acc
}

function setupBrowserTimersStub() {
  vi.useFakeTimers()
  vi.stubGlobal('window', {
    setInterval: (...args: Parameters<typeof setInterval>) =>
      globalThis.setInterval(...args),
    clearInterval: (id: ReturnType<typeof setInterval>) =>
      globalThis.clearInterval(id),
    requestAnimationFrame: (cb: (ts: number) => void) =>
      globalThis.setTimeout(() => cb(Date.now()), 16),
    cancelAnimationFrame: (id: ReturnType<typeof setTimeout>) =>
      globalThis.clearTimeout(id),
  })
}

describe('logs waterfall entrance animation and scrolled-down new-logs banner', () => {
  it('does not animate on initial load, filter change (including placeholderData), or bottom pagination', () => {
    setupBrowserTimersStub()
    const harness = createStatefulTableHarness()
    const r1 = makeLogRow({ id: 'log_1', requestId: 'req_init_1' })
    const r2 = makeLogRow({ id: 'log_2', requestId: 'req_init_2' })
    const f1 = makeLogRow({
      id: 'log_3',
      requestId: 'req_filter_1',
      model: 'model-filter-1',
    })
    const hist1 = makeLogRow({
      id: 'log_4',
      requestId: 'req_hist_1',
      model: 'model-hist-1',
    })

    // 1. 首次加载中 -> 拿到第一批数据：不应播放入场动画。
    mockState.infiniteResult = {
      data: undefined,
      error: null,
      isLoading: true,
      isPlaceholderData: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }
    stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })

    mockState.infiniteResult = {
      data: { pages: [{ logs: [r1, r2], nextCursor: null, hasMore: false }] },
      error: null,
      isLoading: false,
      isPlaceholderData: false,
      hasNextPage: true,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }
    stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    vi.advanceTimersByTime(50)
    const afterInitial = stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    expect(afterInitial.html).not.toContain('data-log-entering="true"')
    expect(afterInitial.html).not.toContain('animate-log-row-enter')

    // 2. 切换筛选条件（先展示 keepPreviousData 占位，再切到新结果）：均不播放动画。
    mockState.infiniteResult = {
      data: { pages: [{ logs: [r1, r2], nextCursor: null, hasMore: false }] },
      error: null,
      isLoading: false,
      isPlaceholderData: true,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }
    stepTable(harness, {
      filters: { model: 'claude' },
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    vi.advanceTimersByTime(50)
    const duringPlaceholder = stepTable(harness, {
      filters: { model: 'claude' },
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    expect(duringPlaceholder.html).not.toContain('data-log-entering="true"')

    mockState.infiniteResult = {
      data: { pages: [{ logs: [f1], nextCursor: null, hasMore: true }] },
      error: null,
      isLoading: false,
      isPlaceholderData: false,
      hasNextPage: true,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }
    stepTable(harness, {
      filters: { model: 'claude' },
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    vi.advanceTimersByTime(50)
    const afterFilterLoaded = stepTable(harness, {
      filters: { model: 'claude' },
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    expect(afterFilterLoaded.html).not.toContain('data-log-entering="true"')

    // 3. 向下翻页底部追加历史页：不播放动画。
    mockState.infiniteResult = {
      data: {
        pages: [
          {
            logs: [f1],
            nextCursor: { createdAt: f1.createdAt, id: f1.id },
            hasMore: true,
          },
          { logs: [hist1], nextCursor: null, hasMore: false },
        ],
      },
      error: null,
      isLoading: false,
      isPlaceholderData: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }
    stepTable(harness, {
      filters: { model: 'claude' },
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    vi.advanceTimersByTime(50)
    const afterPagination = stepTable(harness, {
      filters: { model: 'claude' },
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    expect(afterPagination.html).not.toContain('data-log-entering="true"')
    expect(afterPagination.html).toContain('model-hist-1')
    expect(mockState.capturedItemKeys).toContain('req:req_hist_1')
    unmountTableHarness(harness)
  })

  it('animates only newly inserted top rowKeys in a batch without duplicating on settled in-flight rows or outer translateY wrapper', () => {
    setupBrowserTimersStub()
    const harness = createStatefulTableHarness()
    const liveRow = makeLogRow({
      id: 'live_1',
      requestId: 'req_live_same',
      model: 'model-live-existing',
      statusCode: null,
      in_flight: true,
      _live: { phase: 'streaming', started_at: Date.now() - 500 },
    })
    const oldRow = makeLogRow({
      id: 'log_old',
      requestId: 'req_old_existing',
      model: 'model-old-existing',
    })

    mockState.infiniteResult = {
      data: {
        pages: [{ logs: [liveRow, oldRow], nextCursor: null, hasMore: false }],
      },
      error: null,
      isLoading: false,
      isPlaceholderData: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }
    stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })

    // 同一筛选下顶部插入 1 条新行，且原在飞态 rowKey 落盘完成（id 变化但 requestId 未变）。
    const newTop = makeLogRow({
      id: 'log_new_1',
      requestId: 'req_new_top',
      model: 'model-brand-new',
    })
    const settledSameKey = makeLogRow({
      id: 'log_pg_1',
      requestId: 'req_live_same',
      model: 'model-live-existing',
      statusCode: 200,
      in_flight: false,
      _live: null,
    })
    mockState.infiniteResult = {
      data: {
        pages: [
          {
            logs: [newTop, settledSameKey, oldRow],
            nextCursor: null,
            hasMore: false,
          },
        ],
      },
      error: null,
      isLoading: false,
      isPlaceholderData: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }
    stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })

    // rAF 批量 flush 后仅新顶部行带入场动画标记。
    vi.advanceTimersByTime(16)
    const duringEnter = stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })

    expect(duringEnter.html.match(/data-log-entering="true"/g)).toHaveLength(1)
    expect(duringEnter.html.match(/animate-log-row-enter/g)).toHaveLength(1)

    // 校验外层虚拟定位壳（含 transform: translateY）与内层 animate-log-row-enter 严格分离。
    const outerShells = findAllElements(
      duringEnter.tree,
      (el) =>
        el.props.role === 'presentation' &&
        typeof el.props.style === 'object' &&
        el.props.style !== null
    )
    expect(outerShells).toHaveLength(3)
    for (const shell of outerShells) {
      const styleObj = shell.props.style as { transform?: string }
      expect(styleObj.transform).toContain('translateY(')
      expect(String(shell.props.className ?? '')).not.toContain(
        'animate-log-row-enter'
      )
    }

    const rowNodes = findAllElements(
      duringEnter.tree,
      (el) => el.props['data-logs-row'] === ''
    )
    expect(rowNodes).toHaveLength(3)
    expect(rowNodes[0].props['data-log-entering']).toBe('true')
    expect(String(rowNodes[0].props.className)).toContain(
      'animate-log-row-enter'
    )
    expect(rowNodes[1].props['data-log-entering']).toBeUndefined()
    expect(String(rowNodes[1].props.className)).not.toContain(
      'animate-log-row-enter'
    )
    expect(rowNodes[2].props['data-log-entering']).toBeUndefined()

    // 动画过期（220ms）后自动清除入场标记，再次渲染不重播。
    vi.advanceTimersByTime(220)
    const afterExpiry = stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    expect(afterExpiry.html).not.toContain('data-log-entering="true"')
    expect(afterExpiry.html).not.toContain('animate-log-row-enter')

    // 同一批超出 20 条新行时，仅前 20 条加动画标记。
    const burst = Array.from({ length: 25 }, (_, i) =>
      makeLogRow({ id: `burst_${i}`, requestId: `req_burst_${i}` })
    )
    mockState.infiniteResult = {
      data: {
        pages: [
          {
            logs: [...burst, newTop, settledSameKey, oldRow],
            nextCursor: null,
            hasMore: false,
          },
        ],
      },
      error: null,
      isLoading: false,
      isPlaceholderData: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }
    stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    vi.advanceTimersByTime(16)
    const burstEnter = stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    expect(burstEnter.html.match(/data-log-entering="true"/g)).toHaveLength(20)

    vi.advanceTimersByTime(220)
    const burstExpired = stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    expect(burstExpired.html).not.toContain('data-log-entering="true"')
    unmountTableHarness(harness)
  })

  it('shows N new logs banner when scrolled down without mutating list, merges snapshot on click and scrolls to top, and clears on filter change', async () => {
    setupBrowserTimersStub()
    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const harness = createStatefulTableHarness()
    const oldRow = makeLogRow({ id: 'log_old', requestId: 'req_scroll_old' })
    const new1 = makeLogRow({ id: 'log_new_1', requestId: 'req_scroll_new_1' })
    const new2 = makeLogRow({ id: 'log_new_2', requestId: 'req_scroll_new_2' })

    const baseKey = usageLogsBatchQueryOptions({
      filters: {},
      pollMs: 5000,
      shouldPoll: () => false,
    }).queryKey
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      baseKey,
      {
        pages: [{ logs: [oldRow], nextCursor: null, hasMore: false }],
        pageParams: [null],
      }
    )

    const syncInfiniteFromCache = (filters: Record<string, unknown>) => {
      const key = usageLogsBatchQueryOptions({
        filters,
        pollMs: 5000,
        shouldPoll: () => false,
      }).queryKey
      const cached =
        qc.getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(key)
      mockState.infiniteResult = {
        data: cached ?? {
          pages: [{ logs: [], nextCursor: null, hasMore: false }],
          pageParams: [null],
        },
        error: null,
        isLoading: false,
        isPlaceholderData: false,
        hasNextPage: false,
        isFetchingNextPage: false,
        fetchNextPage: () => undefined,
      }
    }

    // 1. 顶部初始化基线。
    mockState.showScrollToTop = false
    syncInfiniteFromCache({})
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )

    // 2. 用户向下滚动后，探测到 2 条新日志，展示按钮但不改动当前缓存列表。
    mockState.showScrollToTop = true
    const apiSpy = vi.spyOn(apiModule, 'api').mockResolvedValue({
      logs: [new2, new1, oldRow],
      nextCursor: null,
      hasMore: false,
    })
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )

    await vi.advanceTimersByTimeAsync(5000)
    expect(apiSpy).toHaveBeenCalledTimes(1)
    expect(
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(baseKey)
        ?.pages[0]?.logs.map((r) => r.requestId)
    ).toEqual(['req_scroll_old'])

    const bannerStep = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    expect(bannerStep.html).toContain('aria-live="polite"')
    expect(bannerStep.html).toContain('data-new-logs-banner=""')
    expect(bannerStep.html).toContain('2 条新日志')

    // 3. 点击「2 条新日志」按钮：复用暂存快照直接合并（不重发请求），清空计数并回到顶部。
    const bannerBtn = findElement(
      bannerStep.tree,
      (el) => el.props['data-new-logs-banner'] === ''
    )
    expect(bannerBtn).toBeDefined()
    ;(bannerBtn!.props.onClick as () => void)()

    expect(apiSpy).toHaveBeenCalledTimes(1)
    expect(mockState.scrollToTopSpy).toHaveBeenCalledTimes(1)
    expect(
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(baseKey)
        ?.pages[0]?.logs.map((r) => r.requestId)
    ).toEqual(['req_scroll_new_2', 'req_scroll_new_1', 'req_scroll_old'])

    mockState.showScrollToTop = false
    syncInfiniteFromCache({})
    const afterClick = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    expect(afterClick.html).not.toContain('data-new-logs-banner=""')

    // 点击合并展开的新顶部行应播放一次入场动画并在 220ms 后清除。
    vi.advanceTimersByTime(16)
    const enteringStep = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    expect(enteringStep.html.match(/data-log-entering="true"/g)).toHaveLength(2)
    vi.advanceTimersByTime(220)

    // 4. 再次向下滚动并探测到 1 条新日志后切换筛选条件：立即清空待看计数且不串入新筛选。
    const new3 = makeLogRow({ id: 'log_new_3', requestId: 'req_scroll_new_3' })
    apiSpy.mockResolvedValue({
      logs: [new3, new2, new1, oldRow],
      nextCursor: null,
      hasMore: false,
    })
    mockState.showScrollToTop = true
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    await vi.advanceTimersByTimeAsync(5000)

    const secondBanner = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    expect(secondBanner.html).toContain('1 条新日志')

    const filteredKey = usageLogsBatchQueryOptions({
      filters: { model: 'claude' },
      pollMs: 5000,
      shouldPoll: () => false,
    }).queryKey
    const filteredRow = makeLogRow({
      id: 'log_filtered',
      requestId: 'req_filtered_only',
    })
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      filteredKey,
      {
        pages: [{ logs: [filteredRow], nextCursor: null, hasMore: false }],
        pageParams: [null],
      }
    )
    mockState.showScrollToTop = false
    syncInfiniteFromCache({ model: 'claude' })
    const afterFilterSwitch = stepTable(
      harness,
      {
        filters: { model: 'claude' },
        autoRefreshEnabled: true,
        onOpenDetail: () => {},
      },
      qc
    )
    expect(afterFilterSwitch.html).not.toContain('data-new-logs-banner=""')
    expect(
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(filteredKey)
        ?.pages[0]?.logs.map((r) => r.requestId)
    ).toEqual(['req_filtered_only'])

    // 5. 手动滚回顶部（不点击提示条）：也应立即合并暂存快照并清空提示条。
    const new4 = makeLogRow({ id: 'log_new_4', requestId: 'req_scroll_new_4' })
    apiSpy.mockResolvedValue({
      logs: [new4, filteredRow],
      nextCursor: null,
      hasMore: false,
    })
    mockState.showScrollToTop = true
    stepTable(
      harness,
      {
        filters: { model: 'claude' },
        autoRefreshEnabled: true,
        onOpenDetail: () => {},
      },
      qc
    )
    await vi.advanceTimersByTimeAsync(5000)

    const manualPending = stepTable(
      harness,
      {
        filters: { model: 'claude' },
        autoRefreshEnabled: true,
        onOpenDetail: () => {},
      },
      qc
    )
    expect(manualPending.html).toContain('1 条新日志')

    mockState.showScrollToTop = false
    stepTable(
      harness,
      {
        filters: { model: 'claude' },
        autoRefreshEnabled: true,
        onOpenDetail: () => {},
      },
      qc
    )
    expect(
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(filteredKey)
        ?.pages[0]?.logs.map((r) => r.requestId)
    ).toEqual(['req_scroll_new_4', 'req_filtered_only'])
    syncInfiniteFromCache({ model: 'claude' })
    const afterManualTop = stepTable(
      harness,
      {
        filters: { model: 'claude' },
        autoRefreshEnabled: true,
        onOpenDetail: () => {},
      },
      qc
    )
    expect(afterManualTop.html).not.toContain('data-new-logs-banner=""')

    apiSpy.mockRestore()
    unmountTableHarness(harness)
  })

  it('cancels in-flight pagination before merging new top rows on click/scroll-to-top and cancels scrolled-down poll without cancelling fetchNextPage', async () => {
    setupBrowserTimersStub()
    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const harness = createStatefulTableHarness()
    const oldRow = makeLogRow({ id: 'log_500', requestId: 'req_500' })
    const p2Row = makeLogRow({ id: 'log_450', requestId: 'req_450' })
    const newRow = makeLogRow({ id: 'log_502', requestId: 'req_502' })
    const nextCur: UsageLogCursor = { createdAt: p2Row.createdAt, id: p2Row.id }
    const baseKey = usageLogsBatchQueryOptions({
      filters: {},
      pollMs: 5000,
      shouldPoll: () => false,
    }).queryKey
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      baseKey,
      {
        pages: [
          {
            logs: [oldRow],
            nextCursor: { createdAt: oldRow.createdAt, id: oldRow.id },
            hasMore: true,
          },
          { logs: [p2Row], nextCursor: nextCur, hasMore: true },
        ],
        pageParams: [null, { createdAt: oldRow.createdAt, id: oldRow.id }],
      }
    )

    const syncInfiniteFromCache = () => {
      const cached =
        qc.getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(baseKey)!
      mockState.infiniteResult = {
        data: cached,
        error: null,
        isLoading: false,
        isPlaceholderData: false,
        hasNextPage: true,
        isFetchingNextPage: false,
        fetchNextPage: () => undefined,
      }
    }

    let queryFetchState:
      | undefined
      | {
          fetchStatus: 'fetching' | 'idle'
          fetchMeta?: { fetchMore?: { direction: 'forward' } }
          data?: unknown
        }
    const origGetState = qc.getQueryState.bind(qc)
    vi.spyOn(qc, 'getQueryState').mockImplementation(((key: unknown) =>
      queryFetchState && JSON.stringify(key) === JSON.stringify(baseKey)
        ? (queryFetchState as ReturnType<typeof origGetState>)
        : origGetState(key as never)) as typeof qc.getQueryState)

    const events: string[] = []
    const origSetQueryData = qc.setQueryData.bind(qc)
    vi.spyOn(qc, 'cancelQueries').mockImplementation((async () => {
      events.push('cancel')
      queryFetchState = { fetchStatus: 'idle', data: qc.getQueryData(baseKey) }
    }) as typeof qc.cancelQueries)
    vi.spyOn(qc, 'setQueryData').mockImplementation(((
      k: unknown,
      u: unknown
    ) => {
      events.push('setQueryData')
      return origSetQueryData(k as never, u as never)
    }) as typeof qc.setQueryData)

    mockState.showScrollToTop = false
    syncInfiniteFromCache()
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )

    // 1. 滚下 >500px 时，仅取消非 fetchMore 的在途轮询；fetchNextPage 不被取消。
    mockState.parentEl = { scrollTop: 900 }
    queryFetchState = {
      fetchStatus: 'fetching',
      fetchMeta: { fetchMore: { direction: 'forward' } },
      data: qc.getQueryData(baseKey),
    }
    const tree1 = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    const scroller = findElement(
      tree1.tree,
      (el) => typeof el.props.onScroll === 'function'
    )!
    ;(scroller.props.onScroll as () => void)()
    expect(events).toEqual([])

    queryFetchState = {
      fetchStatus: 'fetching',
      fetchMeta: undefined,
      data: qc.getQueryData(baseKey),
    }
    ;(scroller.props.onScroll as () => void)()
    expect(events).toEqual(['cancel'])

    // 2. 点击「N 条新日志」前取消在途 fetchNextPage，保留合并首行及末页游标。
    events.length = 0
    queryFetchState = undefined
    mockState.showScrollToTop = true
    const apiSpy = vi.spyOn(apiModule, 'api').mockResolvedValue({
      logs: [newRow, oldRow],
      nextCursor: null,
      hasMore: true,
    })
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    await vi.advanceTimersByTimeAsync(5000)

    queryFetchState = {
      fetchStatus: 'fetching',
      fetchMeta: { fetchMore: { direction: 'forward' } },
      data: qc.getQueryData(baseKey),
    }
    const bannerTree = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    const bannerBtn = findElement(
      bannerTree.tree,
      (el) => el.props['data-new-logs-banner'] === ''
    )!
    ;(bannerBtn.props.onClick as () => void)()
    expect(events).toEqual(['cancel', 'setQueryData'])
    const merged =
      qc.getQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(baseKey)!
    expect(merged.pages[0].logs[0].requestId).toBe('req_502')
    expect(merged.pages[1].nextCursor).toEqual(nextCur)

    // 3. 手动回顶路径同样先取消在途 fetchNextPage 再合并。
    events.length = 0
    const newRow2 = makeLogRow({ id: 'log_503', requestId: 'req_503' })
    apiSpy.mockResolvedValue({
      logs: [newRow2, newRow, oldRow],
      nextCursor: null,
      hasMore: true,
    })
    queryFetchState = undefined
    syncInfiniteFromCache()
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    await vi.advanceTimersByTimeAsync(5000)

    queryFetchState = {
      fetchStatus: 'fetching',
      fetchMeta: { fetchMore: { direction: 'forward' } },
      data: qc.getQueryData(baseKey),
    }
    mockState.showScrollToTop = false
    mockState.parentEl = { scrollTop: 0 }
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    expect(events).toEqual(['cancel', 'setQueryData'])
    expect(
      qc.getQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(baseKey)?.pages[0]?.logs[0]?.requestId
    ).toBe('req_503')

    apiSpy.mockRestore()
    unmountTableHarness(harness)
  })

  it('invalidates stale snapshots and in-flight probes on same-filter refresh, and keeps probe mutex across pageCount changes', async () => {
    setupBrowserTimersStub()
    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const harness = createStatefulTableHarness()
    const row500 = makeLogRow({ id: 'log_500', requestId: 'req_500' })
    const row450 = makeLogRow({ id: 'log_450', requestId: 'req_450' })
    const row502 = makeLogRow({ id: 'log_502', requestId: 'req_502' })
    const row505 = makeLogRow({ id: 'log_505', requestId: 'req_505' })
    const baseKey = usageLogsBatchQueryOptions({
      filters: {},
      pollMs: 5000,
      shouldPoll: () => false,
    }).queryKey

    let resolveProbe!: (v: UsageLogsBatchResult) => void
    const apiSpy = vi.spyOn(apiModule, 'api').mockImplementation(
      () =>
        new Promise((res) => {
          resolveProbe = res as (v: UsageLogsBatchResult) => void
        })
    )

    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      baseKey,
      {
        pages: [{ logs: [row500], nextCursor: null, hasMore: true }],
        pageParams: [null],
      }
    )
    mockState.infiniteResult = {
      data: qc.getQueryData(baseKey),
      error: null,
      isLoading: false,
      isPlaceholderData: false,
      hasNextPage: true,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )

    // 1. 滚下发出第 1 次慢探测，加载第 2 页使 pageCount 1->2 后仍互斥不重发。
    mockState.showScrollToTop = true
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    await vi.advanceTimersByTimeAsync(5000)
    expect(apiSpy).toHaveBeenCalledTimes(1)

    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      baseKey,
      {
        pages: [
          qc.getQueryData<
            InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
          >(baseKey)!.pages[0],
          { logs: [row450], nextCursor: null, hasMore: false },
        ],
        pageParams: [null, { createdAt: row500.createdAt, id: row500.id }],
      }
    )
    mockState.infiniteResult = {
      ...mockState.infiniteResult,
      data: qc.getQueryData(baseKey),
      hasNextPage: false,
    }
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    await vi.advanceTimersByTimeAsync(5000)
    expect(apiSpy).toHaveBeenCalledTimes(1)

    // 2. 同筛选手动刷新（pages[0] 变为 505）期间旧探测 502 返回应被作废。
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      baseKey,
      {
        pages: [{ logs: [row505], nextCursor: null, hasMore: false }],
        pageParams: [null],
      }
    )
    mockState.infiniteResult = {
      ...mockState.infiniteResult,
      data: qc.getQueryData(baseKey),
    }
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    resolveProbe({ logs: [row502, row500], nextCursor: null, hasMore: false })
    await Promise.resolve()
    await Promise.resolve()

    const afterRefresh = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    expect(afterRefresh.html).not.toContain('data-new-logs-banner=""')

    // 3. 已产生 502 提示条后若同筛选刷新为 506，提示条立即清空且回顶不覆盖 506。
    apiSpy.mockResolvedValueOnce({
      logs: [row502, row500],
      nextCursor: null,
      hasMore: false,
    })
    await vi.advanceTimersByTimeAsync(5000)
    const bannerStep = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    expect(bannerStep.html).toContain('data-new-logs-banner=""')

    const row506 = makeLogRow({ id: 'log_506', requestId: 'req_506' })
    const refreshed506 = { logs: [row506], nextCursor: null, hasMore: false }
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      baseKey,
      { pages: [refreshed506], pageParams: [null] }
    )
    mockState.infiniteResult = {
      ...mockState.infiniteResult,
      data: qc.getQueryData(baseKey),
    }
    const clearedBanner = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    const committedBanner = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    expect(clearedBanner.html).toContain('data-new-logs-banner=""')
    expect(committedBanner.html).not.toContain('data-new-logs-banner=""')
    mockState.showScrollToTop = false
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    expect(
      qc.getQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(baseKey)?.pages[0]?.logs[0]?.requestId
    ).toBe('req_506')

    apiSpy.mockRestore()
    unmountTableHarness(harness)
  })

  it('keeps rows visible at any scroll stop without opacity-0 waiting, uses auto scroll and skips enter animation under prefers-reduced-motion', async () => {
    setupBrowserTimersStub()
    // 1. 真实 useVirtualizedInfiniteList hook 校验 prefers-reduced-motion -> auto / smooth。
    const { useVirtualizedInfiniteList } = await vi.importActual<
      typeof import('@/hooks/use-virtualized-infinite-list')
    >('@/hooks/use-virtualized-infinite-list')
    const scrollToMock = vi.fn()
    let reduceMotion = true
    vi.stubGlobal('window', {
      setInterval: (...args: Parameters<typeof setInterval>) =>
        globalThis.setInterval(...args),
      clearInterval: (id: ReturnType<typeof setInterval>) =>
        globalThis.clearInterval(id),
      matchMedia: () => ({ matches: reduceMotion }),
    })

    const hookStateful = createStatefulTableHarness()
    let listRes!: ReturnType<typeof useVirtualizedInfiniteList>
    function HookProbe() {
      mockState.statefulHarness = hookStateful
      hookStateful.refCursor = 0
      hookStateful.stateCursor = 0
      hookStateful.memoCursor = 0
      hookStateful.callbackCursor = 0
      hookStateful.effectCursor = 0
      try {
        listRes = useVirtualizedInfiniteList({
          itemCount: 10,
          hasNextPage: false,
          isFetchingNextPage: false,
          fetchNextPage: () => undefined,
          estimateSize: () => 52,
        })
      } finally {
        mockState.statefulHarness = null
      }
      return null
    }
    renderToStaticMarkup(<HookProbe />)
    ;(listRes.parentRef as { current: unknown }).current = {
      scrollTop: 800,
      scrollTo: scrollToMock,
    }
    listRes.scrollToTop()
    expect(scrollToMock).toHaveBeenLastCalledWith({ top: 0, behavior: 'auto' })

    reduceMotion = false
    listRes.scrollToTop()
    expect(scrollToMock).toHaveBeenLastCalledWith({
      top: 0,
      behavior: 'smooth',
    })

    // 2. 手动滚到 340px 停住（跨过 500px 阈值）：合并后立即可见，无 opacity-0 等待态。
    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const harness = createStatefulTableHarness()
    const baseKey = usageLogsBatchQueryOptions({
      filters: {},
      pollMs: 5000,
      shouldPoll: () => false,
    }).queryKey
    const oldRow = makeLogRow({ id: 'log_old', requestId: 'req_old' })
    const new1 = makeLogRow({ id: 'log_n1', requestId: 'req_n1' })
    const syncCache = () => {
      mockState.infiniteResult = {
        data: qc.getQueryData(baseKey),
        error: null,
        isLoading: false,
        isPlaceholderData: false,
        hasNextPage: false,
        isFetchingNextPage: false,
        fetchNextPage: () => undefined,
      }
    }
    qc.setQueryData(baseKey, {
      pages: [{ logs: [oldRow], nextCursor: null, hasMore: false }],
      pageParams: [null],
    })
    mockState.parentEl = { scrollTop: 0 }
    syncCache()
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )

    mockState.parentEl = { scrollTop: 900 }
    mockState.showScrollToTop = true
    const apiSpy = vi.spyOn(apiModule, 'api').mockResolvedValue({
      logs: [new1, oldRow],
      nextCursor: null,
      hasMore: false,
    })
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    await vi.advanceTimersByTimeAsync(5000)

    mockState.parentEl = { scrollTop: 340 }
    mockState.showScrollToTop = false
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    syncCache()
    const at340 = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    const rowAt340 = findAllElements(
      at340.tree,
      (el) => el.props['data-logs-row'] === ''
    )[0]
    expect(String(rowAt340.props.className)).not.toContain('opacity-0')
    expect(rowAt340.props['data-log-entering']).toBeUndefined()

    // 3. 滚下后直接停在 40px（<= rowHeight）：只播放 180ms 入场动画并在 220ms 后清理，绝不卡透明。
    const new2 = makeLogRow({ id: 'log_n2', requestId: 'req_n2' })
    apiSpy.mockResolvedValue({
      logs: [new2, new1, oldRow],
      nextCursor: null,
      hasMore: false,
    })
    mockState.parentEl = { scrollTop: 900 }
    mockState.showScrollToTop = true
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    await vi.advanceTimersByTimeAsync(5000)

    mockState.parentEl = { scrollTop: 40 }
    mockState.showScrollToTop = false
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    syncCache()
    const at40 = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    const rowAt40 = findAllElements(
      at40.tree,
      (el) => el.props['data-logs-row'] === ''
    )[0]
    expect(String(rowAt40.props.className)).not.toContain('opacity-0')
    expect(rowAt40.props['data-log-entering']).toBe('true')
    expect(String(rowAt40.props.className)).toContain('animate-log-row-enter')

    vi.advanceTimersByTime(220)
    const expired40 = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    expect(expired40.html).not.toContain('data-log-entering="true"')

    // 4. 点击提示条回顶中途停在 340px 同样只播一次入场、不卡透明。
    const new3 = makeLogRow({ id: 'log_n3', requestId: 'req_n3' })
    apiSpy.mockResolvedValue({
      logs: [new3, new2, new1, oldRow],
      nextCursor: null,
      hasMore: false,
    })
    mockState.parentEl = { scrollTop: 900 }
    mockState.showScrollToTop = true
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    await vi.advanceTimersByTimeAsync(5000)

    const bannerTree = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    const bannerBtn = findElement(
      bannerTree.tree,
      (el) => el.props['data-new-logs-banner'] === ''
    )!
    ;(bannerBtn.props.onClick as () => void)()

    mockState.parentEl = { scrollTop: 340 }
    syncCache()
    const midBannerScroll = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    const rowMidBanner = findAllElements(
      midBannerScroll.tree,
      (el) => el.props['data-logs-row'] === ''
    )[0]
    expect(String(rowMidBanner.props.className)).not.toContain('opacity-0')
    expect(rowMidBanner.props['data-log-entering']).toBe('true')
    vi.advanceTimersByTime(220)

    // 5. prefers-reduced-motion: reduce 下立即显现（无 opacity-0、无 animate-log-row-enter）。
    reduceMotion = true
    const new4 = makeLogRow({ id: 'log_n4', requestId: 'req_n4' })
    apiSpy.mockResolvedValue({
      logs: [new4, new3, new2, new1, oldRow],
      nextCursor: null,
      hasMore: false,
    })
    mockState.parentEl = { scrollTop: 900 }
    mockState.showScrollToTop = true
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    await vi.advanceTimersByTimeAsync(5000)

    mockState.parentEl = { scrollTop: 40 }
    mockState.showScrollToTop = false
    stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    syncCache()
    const reducedAt40 = stepTable(
      harness,
      { filters: {}, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    const rowReduced = findAllElements(
      reducedAt40.tree,
      (el) => el.props['data-logs-row'] === ''
    )[0]
    expect(String(rowReduced.props.className)).not.toContain('opacity-0')
    expect(String(rowReduced.props.className)).not.toContain(
      'animate-log-row-enter'
    )
    expect(rowReduced.props['data-log-entering']).toBeUndefined()

    apiSpy.mockRestore()
    unmountTableHarness(harness)
  })

  it('applies enter class on first frame, prevents replay across virtual unmount/remount within 220ms, and bounds baseline keys', () => {
    setupBrowserTimersStub()
    const harness = createStatefulTableHarness()
    const r0 = makeLogRow({ id: 'log_r0', requestId: 'req_r0' })
    const r1 = makeLogRow({ id: 'log_r1', requestId: 'req_r1' })
    const n1 = makeLogRow({ id: 'log_n1', requestId: 'req_n1' })

    mockState.parentEl = { scrollTop: 0 }
    mockState.infiniteResult = {
      data: { pages: [{ logs: [r0, r1], nextCursor: null, hasMore: false }] },
      error: null,
      isLoading: false,
      isPlaceholderData: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }
    stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })

    // 1. 首帧即具备 animate-log-row-enter，不先闪为 opacity:1。
    mockState.infiniteResult = {
      ...mockState.infiniteResult,
      data: {
        pages: [{ logs: [n1, r0, r1], nextCursor: null, hasMore: false }],
      },
    }
    const frame1 = stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    const rowsFrame1 = findAllElements(
      frame1.tree,
      (el) => el.props['data-logs-row'] === ''
    )
    expect(rowsFrame1[0].props['data-log-entering']).toBe('true')
    expect(String(rowsFrame1[0].props.className)).toContain(
      'animate-log-row-enter'
    )

    // 提交 enteringKeys 渲染帧后，220ms 内虚拟卸载后再快速回顶重挂载，不重播入场动画。
    stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    mockState.visibleIndices = [1, 2]
    stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    vi.advanceTimersByTime(60)
    mockState.visibleIndices = [0, 1, 2]
    const remounted = stepTable(harness, {
      filters: {},
      autoRefreshEnabled: true,
      onOpenDetail: () => {},
    })
    const remountedRow0 = findAllElements(
      remounted.tree,
      (el) => el.props['data-logs-row'] === ''
    )[0]
    expect(remountedRow0.props['data-log-entering']).toBeUndefined()
    expect(String(remountedRow0.props.className)).not.toContain(
      'animate-log-row-enter'
    )

    // 3. 持续轮询超过 160 条瞬态键后，当前页残留旧键依然不误判为新行，且内部 baseline 受上界约束。
    vi.advanceTimersByTime(220)
    for (let batch = 0; batch < 10; batch++) {
      const windowRows = Array.from({ length: 20 }, (_, i) =>
        makeLogRow({
          id: `win_${batch}_${i}`,
          requestId: `req_win_${batch}_${i}`,
        })
      )
      mockState.infiniteResult = {
        ...mockState.infiniteResult,
        data: {
          pages: [
            { logs: [...windowRows, r1], nextCursor: null, hasMore: false },
          ],
        },
      }
      stepTable(harness, {
        filters: {},
        autoRefreshEnabled: true,
        onOpenDetail: () => {},
      })
      vi.advanceTimersByTime(220)
    }
    const lastSeenTuple = harness.refs.find(
      (r) => Array.isArray(r.current) && r.current[4] instanceof Set
    )?.current as unknown[] | undefined
    const lastSeenSet = lastSeenTuple?.[4] as Set<string> | undefined
    expect(lastSeenSet).toBeDefined()
    expect(lastSeenSet!.size).toBeLessThanOrEqual(171)

    unmountTableHarness(harness)
  })

  it('forwards AbortSignal for query cancellation and prevents overlapping page-1 requests across slow responses and scroll toggles', async () => {
    setupBrowserTimersStub()
    // 1. queryFn 透传 AbortSignal 到 api，cancelQueries 时底层 signal 立即 abort；分页游标不占用首页互斥。
    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    let resolveSlowNative!: (v: UsageLogsBatchResult) => void
    const observedSignals: Array<AbortSignal | null | undefined> = []
    const apiSpy = vi.spyOn(apiModule, 'api').mockImplementation((_p, opts) => {
      observedSignals.push(opts?.signal)
      return new Promise((res) => {
        resolveSlowNative = res as (v: UsageLogsBatchResult) => void
      })
    })

    const filters = { model: 'slow-test' }
    const baseOpts = usageLogsBatchQueryOptions({
      filters,
      pollMs: 5000,
      shouldPoll: () => true,
    })
    const queryPromise = qc.fetchInfiniteQuery(baseOpts)
    expect(isUsageLogsFirstPageFetching(filters)).toBe(true)
    expect(observedSignals[0]?.aborted).toBe(false)

    await qc.cancelQueries({ queryKey: baseOpts.queryKey, exact: true })
    expect(observedSignals[0]?.aborted).toBe(true)
    await expect(queryPromise).rejects.toThrow()
    // 即使 cancelQueries 已把 query 状态取消，只要底层未监听 signal 的请求仍未返回，首页互斥仍保持为 true。
    expect(isUsageLogsFirstPageFetching(filters)).toBe(true)

    resolveSlowNative({ logs: [], nextCursor: null, hasMore: false })
    await Promise.resolve()
    await Promise.resolve()
    expect(isUsageLogsFirstPageFetching(filters)).toBe(false)

    // 分页 cursor 请求不占用首页互斥。
    let resolveCursor!: (v: UsageLogsBatchResult) => void
    apiSpy.mockImplementationOnce(
      () =>
        new Promise((res) => {
          resolveCursor = res as (v: UsageLogsBatchResult) => void
        })
    )
    const cursorPromise = fetchUsageLogsPage(filters, {
      createdAt: '2026-11-28T10:00:00.000Z',
      id: 'log_cursor',
    })
    expect(isUsageLogsFirstPageFetching(filters)).toBe(false)
    resolveCursor({ logs: [], nextCursor: null, hasMore: false })
    await cursorPromise

    // 2. 原生慢首页（8.1s）刚被 cancelQueries 设为 idle 但底层仍未返回时，滚下后探测不得重发第二条请求。

    const harness = createStatefulTableHarness()
    const rowOld = makeLogRow({ id: 'log_s1', requestId: 'req_s1' })
    const rowNew = makeLogRow({ id: 'log_s2', requestId: 'req_s2' })
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      baseOpts.queryKey,
      {
        pages: [{ logs: [rowOld], nextCursor: null, hasMore: false }],
        pageParams: [null],
      }
    )
    mockState.infiniteResult = {
      data: qc.getQueryData(baseOpts.queryKey),
      error: null,
      isLoading: false,
      isPlaceholderData: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => undefined,
    }
    mockState.parentEl = { scrollTop: 0 }
    mockState.showScrollToTop = false
    stepTable(
      harness,
      { filters, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )

    let resolveNativePoll!: (v: UsageLogsBatchResult) => void
    apiSpy.mockReset()
    apiSpy.mockImplementation(
      () =>
        new Promise((res) => {
          resolveNativePoll = res as (v: UsageLogsBatchResult) => void
        })
    )
    const slowNative = fetchUsageLogsPage(filters, null)
    expect(apiSpy).toHaveBeenCalledTimes(1)
    expect(isUsageLogsFirstPageFetching(filters)).toBe(true)

    // 滚下 >500px，经过多个 5s 周期，只要慢原生请求仍在途，探测绝不重发。
    mockState.parentEl = { scrollTop: 900 }
    mockState.showScrollToTop = true
    stepTable(
      harness,
      { filters, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    await vi.advanceTimersByTimeAsync(10000)
    expect(apiSpy).toHaveBeenCalledTimes(1)

    resolveNativePoll({ logs: [rowOld], nextCursor: null, hasMore: false })
    await slowNative

    // 3. 滚下发出慢探测后反复滚动切换（下 -> 上 -> 下 -> 上），原生 refetchInterval 触发时复用同一在途探测；
    //    探测返回后在顶部自动提交，期间始终最多 1 个实际在途请求。
    let resolveSlowProbe!: (v: UsageLogsBatchResult) => void
    apiSpy.mockImplementation(
      (_p, opts) =>
        new Promise((res) => {
          observedSignals.push(opts?.signal)
          resolveSlowProbe = res as (v: UsageLogsBatchResult) => void
        })
    )
    await vi.advanceTimersByTimeAsync(5000)
    expect(apiSpy).toHaveBeenCalledTimes(2)
    expect(isUsageLogsFirstPageFetching(filters)).toBe(true)

    // 慢响应期间切回顶部 -> 原生 queryFn 若在探测在途时触发，直接复用同一在途 Promise 而不发第 3 次 api 请求。
    mockState.parentEl = { scrollTop: 0 }
    mockState.showScrollToTop = false
    stepTable(
      harness,
      { filters, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    const liveOpts = mockState.lastInfiniteOptions as ReturnType<
      typeof usageLogsBatchQueryOptions
    >
    qc.getQueryCache()
      .find({ queryKey: baseOpts.queryKey, exact: true })
      ?.setOptions(liveOpts as never)
    const refetchPromise = qc.refetchQueries({
      queryKey: baseOpts.queryKey,
      exact: true,
    })
    expect(apiSpy).toHaveBeenCalledTimes(2)
    expect(qc.getQueryState(baseOpts.queryKey)?.fetchStatus).toBe('fetching')

    // 若用户再次滚下取消原生轮询，仅取消 TanStack Query 状态而不中止探测本身；探测仍不重发。
    await qc.cancelQueries({ queryKey: baseOpts.queryKey, exact: true })
    await refetchPromise
    expect(qc.getQueryState(baseOpts.queryKey)?.fetchStatus).toBe('idle')
    expect(observedSignals[observedSignals.length - 1]?.aborted).toBe(false)

    mockState.parentEl = { scrollTop: 900 }
    mockState.showScrollToTop = true
    stepTable(
      harness,
      { filters, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    await vi.advanceTimersByTimeAsync(5000)
    expect(apiSpy).toHaveBeenCalledTimes(2)

    mockState.parentEl = { scrollTop: 0 }
    mockState.showScrollToTop = false
    stepTable(
      harness,
      { filters, autoRefreshEnabled: true, onOpenDetail: () => {} },
      qc
    )
    resolveSlowProbe({
      logs: [rowNew, rowOld],
      nextCursor: null,
      hasMore: false,
    })
    await vi.advanceTimersByTimeAsync(0)

    expect(isUsageLogsFirstPageFetching(filters)).toBe(false)
    expect(
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(baseOpts.queryKey)
        ?.pages[0]?.logs.map((r) => r.requestId)
    ).toEqual(['req_s2', 'req_s1'])

    apiSpy.mockRestore()
    unmountTableHarness(harness)
  })
})
