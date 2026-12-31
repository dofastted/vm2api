import {
  Children,
  isValidElement,
  type ReactElement,
  type ReactNode,
} from 'react'
import {
  InfiniteQueryObserver,
  QueryClient,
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
  listHasNextPage: false,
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
  capturedItemKeys: [] as Array<string | number>,
  hookHarness: null as null | {
    values: unknown[]
    cursor: number
    effects: Array<() => void | (() => void)>
  },
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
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
    useEffect: (
      effect: () => void | (() => void),
      deps?: readonly unknown[]
    ) => {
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
    useInfiniteQuery: () => mockState.infiniteResult,
    useQuery: (options: Record<string, unknown>) => {
      mockState.lastUseQueryOptions = options
      return mockState.activeSessionsResult
    },
  }
})

vi.mock('@/hooks/use-mobile', () => ({
  useIsMobile: () => mockState.isMobile,
}))

vi.mock('@/hooks/use-virtualized-infinite-list', () => ({
  useVirtualizedInfiniteList: (opts: {
    itemCount: number
    hasNextPage: boolean
    estimateSize: (index: number) => number
    getItemKey?: (index: number) => string | number
  }) => {
    const size = opts.estimateSize(0)
    mockState.listHasNextPage = opts.hasNextPage
    mockState.capturedRowHeight = size
    const keys: Array<string | number> = []
    const virtualItems = Array.from({ length: opts.itemCount }, (_, index) => {
      const key = opts.getItemKey ? opts.getItemKey(index) : index
      keys.push(key)
      return { index, key, start: index * size, size }
    })
    mockState.capturedItemKeys = keys
    return {
      parentRef: { current: null },
      rowVirtualizer: { getTotalSize: () => opts.itemCount * size },
      virtualItems,
      showScrollToTop: false,
      handleScroll: () => {},
      scrollToTop: () => {},
      resetScrollPosition: () => {},
    }
  },
}))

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
    totalActualCost: 0.05,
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
})

afterEach(() => {
  mockState.hookHarness = null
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
      fetchNextPage: () => {},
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
      // 后端对 in-flight 行始终返回当前计算后的 durationMs。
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
      fetchNextPage: () => {},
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
      fetchNextPage: () => {},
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
      fetchNextPage: () => {},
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
      fetchNextPage: () => {},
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
      fetchNextPage: () => {},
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
  it('stops both auto-fetch paths on 400 cursor_expired until a fresh first page', async () => {
    const qc = new QueryClient()
    const opts = usageLogsBatchQueryOptions({
      filters: {},
      pollMs: 5000,
      shouldPoll: () => true,
    })
    const page = {
      logs: [],
      hasMore: true,
      nextCursor: { id: 'expired', createdAt: '2026-12-01T00:00:00Z' },
    }
    const api = vi
      .spyOn(apiModule, 'api')
      .mockResolvedValueOnce(page)
      .mockRejectedValue(
        new apiModule.ApiError('游标已过期', 400, 'cursor_expired')
      )
    const observer = new InfiniteQueryObserver(qc, opts)
    const unsubscribe = observer.subscribe(() => {})
    const fetchNextPage = vi.fn()
    const render = () => {
      mockState.infiniteResult = {
        ...observer.getCurrentResult(),
        fetchNextPage,
      }
      const effects: Array<() => void | (() => void)> = []
      mockState.hookHarness = { values: [], cursor: 0, effects }
      const html = renderToStaticMarkup(
        <VirtualizedLogsTable
          filters={{}}
          autoRefreshEnabled
          onOpenDetail={() => {}}
        />
      )
      effects.forEach((effect) => effect())
      return html
    }
    try {
      await observer.refetch()
      const failed = await observer.fetchNextPage()
      expect(failed).toMatchObject({
        isFetchNextPageError: true,
        hasNextPage: true,
      })
      if (typeof opts.refetchInterval === 'function') {
        expect(opts.refetchInterval(observer.getCurrentQuery())).toBe(false)
      }
      const html = render()
      expect(fetchNextPage).not.toHaveBeenCalled()
      expect(mockState.listHasNextPage).toBe(false)
      expect(html).toContain('刷新列表')
      expect(api).toHaveBeenCalledTimes(2)
      api.mockResolvedValueOnce({
        ...page,
        nextCursor: { ...page.nextCursor, id: 'fresh' },
      })
      await refreshUsageLogsQueries(qc)
      expect(api).toHaveBeenLastCalledWith(api.mock.calls[0][0], {
        signal: expect.any(AbortSignal),
      })
      render()
      expect(fetchNextPage).toHaveBeenCalledTimes(1)
    } finally {
      unsubscribe()
      api.mockRestore()
      qc.clear()
    }
  })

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

  it('disables refetchInterval when liveActive is true', () => {
    const opts = usageLogsBatchQueryOptions({
      filters: {},
      pollMs: 5000,
      shouldPoll: () => true,
      liveActive: true,
    })
    const intervalFn = opts.refetchInterval as (query: {
      state: { fetchStatus: string; data?: { pages: unknown[] } }
    }) => number | false
    expect(
      intervalFn({ state: { fetchStatus: 'idle', data: { pages: [{}] } } })
    ).toBe(false)
  })

  it('renders live empty state, error retry action, pending-logs prompt, and inner animation wrapper', () => {
    mockState.infiniteResult = {
      data: { pages: [{ logs: [], nextCursor: null, hasMore: false }] },
      error: null,
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => {},
    }
    const emptyLiveHtml = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled
        liveStatus='live'
        liveActive
        onOpenDetail={() => {}}
      />
    )
    expect(emptyLiveHtml).toContain('暂无日志 · 实时监听中')
    expect(emptyLiveHtml).not.toContain('animate-ping')

    mockState.infiniteResult = {
      data: undefined,
      error: new Error('网络超时'),
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => {},
      refetch: () => {},
    }
    const errorHtml = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled={false}
        onOpenDetail={() => {}}
      />
    )
    expect(errorHtml).toContain('网络超时')
    expect(errorHtml).toContain('重试')

    // P2-2: pagination error while rows exist (including SSE rows) keeps rows visible AND shows pagination error + retry
    const sseRow = makeLogRow({
      id: 'log_sse_1',
      requestId: 'req_sse_1',
      model: 'claude-sonnet-4-6',
    })
    mockState.infiniteResult = {
      data: {
        pages: [{ logs: [sseRow], nextCursor: null, hasMore: true }],
      },
      error: null,
      isLoading: false,
      hasNextPage: true,
      isFetchingNextPage: false,
      fetchNextPage: () => {},
      refetch: () => {},
    }
    const paginationErrorHtml = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled
        liveStatus='live'
        liveActive
        livePaginationError={new Error('第 2 页加载失败')}
        onOpenDetail={() => {}}
      />
    )
    expect(paginationErrorHtml).toContain('第 2 页加载失败')
    expect(paginationErrorHtml).toContain('重试')
    expect(paginationErrorHtml).toContain('claude-sonnet-4-6')

    mockState.infiniteResult = {
      data: {
        pages: [{ logs: [makeLogRow()], nextCursor: null, hasMore: false }],
      },
      error: null,
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => {},
    }
    const pendingHtml = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled
        liveStatus='paused'
        liveActive
        livePendingCount={120}
        liveScrolledPastHalfRow
        onLiveFlush={() => {}}
        onOpenDetail={() => {}}
      />
    )
    expect(pendingHtml).toContain('99+ 条新日志')
    expect(pendingHtml).toContain('data-logs-row-inner=""')

    const classTokens = (el: ReactElement<Record<string, unknown>>) =>
      String(el.props.className ?? '')
        .split(/\s+/)
        .filter(Boolean)
    const findElement = (
      node: ReactNode,
      predicate: (el: ReactElement<Record<string, unknown>>) => boolean
    ): ReactElement<Record<string, unknown>> | undefined => {
      if (!isValidElement<Record<string, unknown>>(node)) return undefined
      if (predicate(node)) return node
      for (const child of Children.toArray(node.props.children as ReactNode)) {
        const hit = findElement(child, predicate)
        if (hit) return hit
      }
      return undefined
    }
    const captureTableTree = (
      props: React.ComponentProps<typeof VirtualizedLogsTable>
    ): ReactElement<Record<string, unknown>> => {
      let tree: ReactElement<Record<string, unknown>> | null = null
      function Probe() {
        tree = VirtualizedLogsTable(props) as ReactElement<
          Record<string, unknown>
        >
        return null
      }
      renderToStaticMarkup(<Probe />)
      return tree!
    }

    const onLiveFlush = vi.fn()
    const defaultTree = captureTableTree({
      filters: {},
      autoRefreshEnabled: true,
      liveStatus: 'paused',
      liveActive: true,
      livePendingCount: 14,
      liveScrolledPastHalfRow: false,
      columnWidths: { model: 3200 },
      onLiveFlush,
      onOpenDetail: () => {},
    })
    const frameEl = findElement(
      defaultTree,
      (el) => el.props['data-slot'] === 'logs-table-frame'
    )
    expect(frameEl).toBeDefined()
    expect(classTokens(frameEl!)).toContain('flex')
    expect(classTokens(frameEl!)).toContain('flex-col')
    expect(classTokens(frameEl!)).toContain('h-[calc(min(65dvh,600px)+2rem)]')
    expect(classTokens(frameEl!)).toContain('sm:h-[632px]')

    const frameChildren = Children.toArray(
      frameEl!.props.children as ReactNode
    ).filter((c): c is ReactElement<Record<string, unknown>> =>
      isValidElement<Record<string, unknown>>(c)
    )
    expect(frameChildren).toHaveLength(2)
    const [bannerEl, focusAnchorEl] = frameChildren
    expect(bannerEl.props['data-slot']).toBe('live-pending-banner')
    expect(classTokens(bannerEl)).toEqual(
      expect.arrayContaining(['flex', 'shrink-0', 'justify-center'])
    )
    expect(classTokens(bannerEl)).not.toContain('absolute')
    expect(classTokens(bannerEl)).not.toContain('sticky')
    expect(
      (bannerEl.props.style as Record<string, unknown> | undefined)?.minWidth
    ).toBeUndefined()
    const flushBtn = findElement(
      bannerEl,
      (el) => typeof el.props.onClick === 'function'
    )
    expect(flushBtn).toBeDefined()
    ;(flushBtn!.props.onClick as () => void)()
    expect(onLiveFlush).toHaveBeenCalledTimes(1)

    expect(focusAnchorEl.props['data-logs-focus-anchor']).toBe('')
    expect(focusAnchorEl.props.role).toBe('region')
    expect(focusAnchorEl.props.tabIndex).toBe(0)
    expect(classTokens(focusAnchorEl)).toEqual(
      expect.arrayContaining([
        'min-h-0',
        'flex-1',
        'overflow-x-auto',
        'overflow-y-hidden',
      ])
    )
    expect(
      findElement(
        focusAnchorEl,
        (el) => el.props['data-slot'] === 'live-pending-banner'
      )
    ).toBeUndefined()

    const tableEl = findElement(
      focusAnchorEl,
      (el) => el.props.role === 'table'
    )
    expect(tableEl).toBeDefined()
    expect(classTokens(tableEl!)).toEqual(
      expect.arrayContaining(['flex', 'h-full', 'flex-col'])
    )
    const tableChildren = Children.toArray(
      tableEl!.props.children as ReactNode
    ).filter((c): c is ReactElement<Record<string, unknown>> =>
      isValidElement<Record<string, unknown>>(c)
    )
    expect(tableChildren).toHaveLength(2)
    const [headerEl, scrollEl] = tableChildren
    expect(headerEl.props['data-logs-header']).toBe('')
    expect(classTokens(headerEl)).toContain('shrink-0')
    expect(classTokens(scrollEl)).toEqual(
      expect.arrayContaining(['min-h-0', 'flex-1', 'overflow-auto'])
    )
    expect(
      findElement(scrollEl, (el) => el.props['data-logs-row'] === '')
    ).toBeDefined()
    expect(
      findElement(
        scrollEl,
        (el) => el.props['data-slot'] === 'live-pending-banner'
      )
    ).toBeUndefined()

    const fsHeight =
      'h-[calc(100dvh_-_56px_-_16px_-_env(safe-area-inset-top)_-_env(safe-area-inset-bottom))]'
    const fsSmHeight =
      'sm:h-[calc(100dvh_-_56px_-_32px_-_env(safe-area-inset-top)_-_env(safe-area-inset-bottom))]'
    const fullscreenTree = captureTableTree({
      filters: {},
      autoRefreshEnabled: true,
      liveStatus: 'paused',
      liveActive: true,
      livePendingCount: 14,
      liveScrolledPastHalfRow: false,
      bodyClassName: `${fsHeight} ${fsSmHeight}`,
      onLiveFlush: () => {},
      onOpenDetail: () => {},
    })
    const fsFrameEl = findElement(
      fullscreenTree,
      (el) => el.props['data-slot'] === 'logs-table-frame'
    )
    expect(fsFrameEl).toBeDefined()
    expect(classTokens(fsFrameEl!)).toEqual(
      expect.arrayContaining(['flex', 'flex-col', fsHeight, fsSmHeight])
    )
    const fsFrameChildren = Children.toArray(
      fsFrameEl!.props.children as ReactNode
    ).filter((c): c is ReactElement<Record<string, unknown>> =>
      isValidElement<Record<string, unknown>>(c)
    )
    expect(fsFrameChildren[0]?.props['data-slot']).toBe('live-pending-banner')
    expect(fsFrameChildren[1]?.props['data-logs-focus-anchor']).toBe('')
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
      fetchNextPage: () => {},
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
      fetchNextPage: () => {},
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
      fetchNextPage: () => {},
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
      fetchNextPage: () => {},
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
      fetchNextPage: () => {},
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

  it('always renders the 「端点」 column header and cells, even when every hideable column is hidden', () => {
    mockState.infiniteResult = {
      data: {
        pages: [
          {
            logs: [
              makeLogRow({ id: 'log_ep_1', requestId: 'req_ep_1' }),
              makeLogRow({
                id: 'log_ep_2',
                requestId: 'req_ep_2',
                endpoint: null,
                method: null,
                via: null,
              }),
            ],
            nextCursor: null,
            hasMore: false,
          },
        ],
      },
      error: null,
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => {},
    }

    const html = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled={false}
        hiddenColumns={[
          'user',
          'key',
          'sessionId',
          'ip',
          'provider',
          'reasoningEffort',
          'tokens',
          'cache',
          'performance',
          'cost',
        ]}
        columnWidths={{ endpoint: 320 }}
        onOpenDetail={() => {}}
      />
    )

    expect(html).toContain('aria-label="调整端点列宽"')
    expect(html).toContain('title="端点就是这条请求发到号池的地址')
    // Header + 2 rows share the custom width.
    expect(
      html.match(
        /data-col="endpoint" style="width:320px;min-width:320px;flex:0 0 320px"/g
      )
    ).toHaveLength(3)
    expect(html).toContain('>POST</span>')
    expect(html).toContain('>/v1/messages</span>')
    expect(html).toContain(
      '内部通道 <span class="font-mono">go-worker-pool</span>'
    )
    expect(html).toContain(
      '<span class="logs-text-mono font-mono text-muted-foreground">-</span>'
    )
    // Header order: 时间 → 状态 → 计费模型 → 端点.
    const time = html.indexOf('aria-label="调整时间列宽"')
    const status = html.indexOf('aria-label="调整状态列宽"')
    const model = html.indexOf('aria-label="调整计费模型列宽"')
    const endpoint = html.indexOf('aria-label="调整端点列宽"')
    expect(time).toBeLessThan(status)
    expect(status).toBeLessThan(model)
    expect(model).toBeLessThan(endpoint)
  })

  it('clips the 性能 cell so long TTFT / rate text cannot spill into 状态', () => {
    mockState.infiniteResult = {
      data: {
        pages: [
          {
            logs: [makeLogRow({ id: 'log_perf_1', requestId: 'req_perf_1' })],
            nextCursor: null,
            hasMore: false,
          },
        ],
      },
      error: null,
      isLoading: false,
      hasNextPage: false,
      isFetchingNextPage: false,
      fetchNextPage: () => {},
    }
    const html = renderToStaticMarkup(
      <VirtualizedLogsTable
        filters={{}}
        autoRefreshEnabled={false}
        onOpenDetail={() => {}}
      />
    )
    expect(html).toContain(
      'class="logs-text-mono min-w-0 overflow-hidden px-1.5 text-right font-mono"'
    )
    expect(html).toMatch(
      /class="logs-text-meta truncate text-muted-foreground" style="max-width:100%">TTFT /
    )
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
      fetchNextPage: () => {},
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
