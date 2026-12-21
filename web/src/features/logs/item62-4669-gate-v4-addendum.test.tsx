/**
 * #4669 gate v4 addendum — 15 cases. Keep v2 and v3 as separate gates.
 * Place at web/src/features/logs/item62-4669-gate-v4-addendum.test.tsx
 * From web/ run ./node_modules/.bin/vitest run src/features/logs/item62-4669-gate-v4-addendum.test.tsx
 * No additional exports, dependencies or hook options required.
 *
 * The public VirtualizedLogsTable owns useInfiniteQuery, refetchInterval, auto-scan
 * and the actual Retry onClick. The fullscreen host keeps the inactive main table
 * mounted, sharing its query. Only presentation/layout is stubbed for Node.
 * The malformed-body test uses the same production query options directly to
 * observe the cache before a rendering error can hide an invalid page.
 * Timings are virtual. Assertions use only HTTP requests, signals and cached rows.
 */
import { act, useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import { createRoot } from 'react-dom/client'
import {
  environmentManager,
  onlineManager,
  QueryClient,
  QueryClientProvider,
  useInfiniteQuery,
  type InfiniteData,
} from '@tanstack/react-query'
import type { UsageLogRow } from '@/types/panel-usage-logs'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import {
  USAGE_LOGS_BATCH_QUERY_KEY,
  usageLogsBatchQueryOptions,
} from './queries'
import { useLiveUsageLogs } from './use-live-usage-logs'
import { VirtualizedLogsTable } from './virtualized-logs-table'

// Capture only the currently mounted, enabled Retry control. Never choose a
// request direction here: a spinner or a missing button cannot issue a GET.
let retryClick: (() => void) | undefined
vi.mock('@/components/ui/button', () => ({
  Button({
    children,
    disabled,
    onClick,
  }: {
    children: ReactNode
    disabled?: boolean
    onClick?: () => void
  }) {
    useLayoutEffect(() => {
      if (children !== '重试' || disabled) return
      retryClick = onClick
      return () => {
        if (retryClick === onClick) retryClick = undefined
      }
    }, [children, disabled, onClick])
    return null
  },
}))
vi.mock('@/components/page-skeletons', () => ({ TableSkeleton: () => null }))
vi.mock('@/components/ui/tooltip', () => ({
  Tooltip: () => null,
  TooltipTrigger: () => null,
  TooltipContent: () => null,
}))
vi.mock('@/hooks/use-virtualized-infinite-list', () => ({
  useVirtualizedInfiniteList() {
    return {
      parentRef: useRef(null),
      virtualItems: [],
      rowVirtualizer: { getTotalSize: () => 0 },
      showScrollToTop: false,
      resetScrollPosition: () => {},
    }
  },
}))

const path = '/api/panel/usage-logs'
const filters = {}
const key = [...USAGE_LOGS_BATCH_QUERY_KEY, filters] as const
const base = row('base', 0)
const history = row('history', -10)
type Cursor = { id: string; createdAt: string }
type Page = { logs: UsageLogRow[]; hasMore: boolean; nextCursor: Cursor | null }
function row(name: string, time = 1): UsageLogRow {
  const wire = {
    id: `log_${name}`,
    requestId: name,
    request_id: name,
    createdAt: new Date(Date.UTC(2026, 11, 19, 10) + time * 1000).toISOString(),
    inFlight: false,
    in_flight: false,
    _live: null,
    statusCode: 200,
    outputTokens: 1,
    userId: 'u',
    userName: 'alice',
    keyId: 'k',
    keyName: 'key',
    sessionId: 's',
    clientSessionId: null,
    inboundDeviceId: null,
    providerName: 'provider',
    accountId: 'a',
    vmId: 'vm',
    vmName: 'slot',
    model: 'test',
    originalModel: 'test',
    actualResponseModel: null,
    modelMismatch: 0,
    endpoint: '/v1/messages',
    protocol: 'anthropic.messages',
    method: 'POST',
    logMode: 'normal' as const,
    inputTokens: 1,
    cacheCreationInputTokens: 0,
    cacheReadInputTokens: 0,
    cacheCreation5mInputTokens: 0,
    cacheCreation1hInputTokens: 0,
    cacheTtlApplied: null,
    totalTokens: 2,
    costUsd: 0,
    actualCostUsd: 0,
    groupCostMultiplier: 1,
    costBreakdown: null,
    durationMs: 500,
    firstByteMs: 100,
    ttftMs: 150,
    generationMs: 350,
    stopReason: 'end_turn',
    attemptCount: 1,
    finalState: 'verified',
    via: 'rust-gateway',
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
    clientIp: null,
    apiKeyPresented: null,
    specialSettings: [],
    providerChain: [],
  }
  return wire
}

function page(logs: UsageLogRow[], hasMore = false): Page {
  // An empty post-filter page can still have a scan cursor.
  const last = logs[logs.length - 1] ?? history
  return {
    logs,
    hasMore,
    nextCursor: hasMore ? { id: last.id, createdAt: last.createdAt } : null,
  }
}

function log(seq: number, value: UsageLogRow) {
  return `id: ul-a:${seq}\nevent: log\ndata: ${JSON.stringify(value)}\n\n`
}

function streamBody(signal: AbortSignal | undefined) {
  let controller!: ReadableStreamDefaultController<Uint8Array>
  let closed = false
  const body = new ReadableStream<Uint8Array>({
    start(c) {
      controller = c
    },
    cancel() {
      closed = true
    },
  })
  const close = () => {
    if (!closed) controller.close()
    closed = true
  }
  signal?.addEventListener('abort', close, { once: true })
  return {
    close,
    body,
    push(text: string) {
      if (!closed) controller.enqueue(new TextEncoder().encode(text))
    },
  }
}

type Call = { url: URL; signal?: AbortSignal; at: number }
type Reply = (signal?: AbortSignal) => Promise<Response>
const json = (data: Page) => Response.json({ ok: true, data })
const failed = () => Response.json({ ok: false }, { status: 500 })

function waitForAbort(signal?: AbortSignal): Promise<Response> {
  return new Promise((_, reject) => {
    const abort = () => reject(new DOMException('Aborted', 'AbortError'))
    if (signal?.aborted) abort()
    else signal?.addEventListener('abort', abort, { once: true })
  })
}

async function delay(ms: number, signal?: AbortSignal) {
  if (!ms) return
  await new Promise<void>((resolve, reject) => {
    const timer = setTimeout(resolve, ms)
    signal?.addEventListener(
      'abort',
      () => {
        clearTimeout(timer)
        reject(new DOMException('Aborted', 'AbortError'))
      },
      { once: true }
    )
  })
}

type Fault = '500' | 'timeout'
class Backend {
  first = page([base])
  next = page([row('found', -20)])
  status = 200
  firstSnapshotFault?: Fault
  headerMs = 0
  firstByteMs = 0
  streams: Call[] = []
  lists: Call[] = []
  firstReplies: Reply[] = []
  nextReplies: Reply[] = []
  client?: ReturnType<typeof streamBody>
  private generationWithSnapshot = 0

  get cursors() {
    return this.streams.map((c) => c.url.searchParams.get('after'))
  }
  get pagesRequested() {
    return this.lists.map((c) => c.url.searchParams.get('cursor_id'))
  }
  private async stream(call: Call) {
    this.streams.push(call)
    const { signal } = call
    await delay(this.headerMs, signal)
    if (this.status !== 200)
      return Response.json({ ok: false }, { status: this.status })
    const client = streamBody(signal)
    this.client = client
    const connect = () => {
      if (signal?.aborted) return
      client.push(': connected\n\n')
      const ping = setInterval(() => client.push(': ping\n\n'), 15_000)
      signal?.addEventListener('abort', () => clearInterval(ping), {
        once: true,
      })
    }
    if (this.firstByteMs) setTimeout(connect, this.firstByteMs)
    else connect()
    return new Response(client.body, {
      headers: { 'Content-Type': 'text/event-stream' },
    })
  }
  fetch = async (input: RequestInfo | URL, init?: RequestInit) => {
    const request = input instanceof Request ? input : undefined
    const url = new URL(request?.url ?? String(input), 'http://localhost')
    const signal = init?.signal ?? request?.signal
    const call = { url, signal, at: Date.now() }
    if ((init?.method ?? request?.method ?? 'GET') !== 'GET')
      throw Error(`Unexpected method ${url}`)
    if (url.pathname === `${path}/stream`) return this.stream(call)
    if (url.pathname !== path) throw Error(`Unexpected request ${url}`)
    this.lists.push(call)
    const next = url.searchParams.has('cursor_id')
    const reply = (next ? this.nextReplies : this.firstReplies).shift()
    if (reply) return reply(signal)
    if (next) return json(this.next)
    if (this.firstSnapshotFault && this.streams.length) {
      // The initial native GET succeeds. Each subscription's first GET fails.
      // All subsequent requests, even an accidental poll, take the same 6.5s.
      if (this.generationWithSnapshot !== this.streams.length) {
        this.generationWithSnapshot = this.streams.length
        if (this.streams.length === 1 && this.firstSnapshotFault === 'timeout')
          return waitForAbort(signal)
        return failed()
      }
      await delay(6500, signal)
    }
    return json(this.first)
  }
}

// Minimal DOM surface for ReactDOM in the repository's Node Vitest environment.
// No event dispatch or layout emulation is needed for the button callback.
function node(tag: string) {
  return Object.assign(new EventTarget(), {
    nodeType: tag === '#text' ? 3 : 1,
    nodeName: tag.toUpperCase(),
    tagName: tag.toUpperCase(),
    ownerDocument: document,
    style: { setProperty: () => {} },
    dataset: {},
    setAttribute: () => {},
    removeAttribute: () => {},
    appendChild: () => {},
    insertBefore: () => {},
    removeChild: () => {},
  })
}

const serverEnvironment = environmentManager.isServer()
const wasOnline = onlineManager.isOnline()
let dispose: (() => void) | undefined
beforeEach(() => {
  retryClick = undefined
  vi.useFakeTimers()
  environmentManager.setIsServer(() => false)
  onlineManager.setOnline(true)
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  vi.stubGlobal(
    'window',
    Object.assign(new EventTarget(), {
      HTMLIFrameElement: class {},
      matchMedia: () => Object.assign(new EventTarget(), { matches: false }),
      setInterval,
      clearInterval,
    })
  )
  vi.stubGlobal(
    'document',
    Object.assign(new EventTarget(), {
      nodeType: 9,
      visibilityState: 'visible',
      activeElement: null,
      defaultView: window,
      createElement: node,
      createElementNS: (_ns: string, tag: string) => node(tag),
      createTextNode: () => node('#text'),
    })
  )
  vi.stubGlobal('location', new URL('http://localhost/'))
  vi.stubGlobal('localStorage', {
    getItem: (name: string) =>
      name === 'kin_console_token' ? 'fixture' : null,
  })
  vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) =>
    setTimeout(() => cb(performance.now()), 16)
  )
  vi.stubGlobal('cancelAnimationFrame', clearTimeout)
})
afterEach(() => {
  dispose?.()
  dispose = undefined
  onlineManager.setOnline(wasOnline)
  environmentManager.setIsServer(() => serverEnvironment)
  vi.clearAllTimers()
  vi.useRealTimers()
  vi.unstubAllGlobals()
})

async function tick(ms = 0, action?: () => void) {
  await act(async () => {
    action?.()
    await vi.advanceTimersByTimeAsync(ms)
  })
  // Let React effects and TanStack's scheduled observer notifications both commit.
  await act(async () => {
    await vi.advanceTimersByTimeAsync(1)
  })
}

// Let committed renders reconfigure the real query observer between timers.
async function advance(ms: number) {
  const end = Date.now() + ms
  while (Date.now() < end) await tick(Math.min(250, end - Date.now()) - 1)
}

type Options = {
  fullscreen?: boolean
  enabled?: boolean
  autoRefresh?: boolean
  cacheOnly?: boolean
}

async function mount(api: Backend, options: Options = {}) {
  vi.stubGlobal('fetch', api.fetch)
  const qc = new QueryClient({
    defaultOptions: {
      queries: {
        retry: 1,
        staleTime: 30_000,
        gcTime: Infinity,
        refetchOnWindowFocus: false,
      },
    },
  })
  const root = createRoot(node('div') as unknown as HTMLDivElement)
  const fullscreen = options.fullscreen ?? false
  const autoRefresh = options.autoRefresh ?? true

  function CacheObserver({
    active,
    ready,
    fetching,
  }: {
    active: boolean
    ready: (value: boolean) => void
    fetching: (value: boolean) => void
  }) {
    const query = useInfiniteQuery(
      usageLogsBatchQueryOptions({
        filters,
        liveActive: active,
        pollMs: 5000,
        shouldPoll: () => autoRefresh && !active,
      })
    )
    const available = Boolean(query.data && !query.isPlaceholderData)
    const busy = query.fetchStatus !== 'idle'
    useLayoutEffect(() => ready(available), [ready, available])
    useLayoutEffect(() => fetching(busy), [fetching, busy])
    return null
  }
  function Host() {
    const scrollRef = useRef<HTMLDivElement>(null)
    const [mainReady, setMainReady] = useState(false)
    const [fullReady, setFullReady] = useState(false)
    const [mainFetching, setMainFetching] = useState(false)
    const [fullFetching, setFullFetching] = useState(false)
    const live = useLiveUsageLogs({
      filters,
      queryKey: key,
      enabled: options.enabled ?? true,
      scrollRef,
      detailOpen: false,
      snapshotReady: mainReady || (fullscreen && fullReady),
      isFetching: fullscreen ? fullFetching : mainFetching,
    })
    if (options.cacheOnly)
      return (
        <CacheObserver
          active={live.liveActive}
          ready={setMainReady}
          fetching={setMainFetching}
        />
      )
    const props = {
      filters,
      onOpenDetail: () => {},
      liveActive: live.liveActive,
      liveStatus: live.status,
      livePaginationError: live.paginationError,
      onRetryLogs: live.retryLogs,
      livePendingCount: live.pendingCount,
      onLiveFlush: live.flush,
    }
    return (
      <>
        <VirtualizedLogsTable
          {...props}
          autoRefreshEnabled={autoRefresh && !fullscreen}
          onSnapshotReadyChange={setMainReady}
          onFetchingChange={setMainFetching}
        />
        {fullscreen && (
          <VirtualizedLogsTable
            {...props}
            autoRefreshEnabled={autoRefresh}
            autoRefreshIntervalMs={3000}
            onSnapshotReadyChange={setFullReady}
            onFetchingChange={setFullFetching}
          />
        )}
      </>
    )
  }
  dispose = () => {
    act(() => root.unmount())
    qc.clear()
  }
  await act(async () =>
    root.render(
      <QueryClientProvider client={qc}>
        <Host />
      </QueryClientProvider>
    )
  )
  await tick(10)
  await tick(50)
  const data = () => qc.getQueryData<InfiniteData<Page, Cursor | null>>(key)
  return {
    data,
    rows: () => data()?.pages.map((p) => p.logs.map((r) => r.requestId)),
    send: async (seq: number, value: UsageLogRow) => {
      await tick(0, () => api.client?.push(log(seq, value)))
      await advance(500)
    },
    disconnect: () => tick(0, () => api.client?.close()),
    retry: () => tick(5, () => retryClick?.()),
  }
}

describe('#4669 gate v4', () => {
  for (const view of ['main', 'fullscreen'] as const) {
    const fullscreen = view === 'fullscreen'
    it.each(['500', 'timeout'] as const)(
      `P1-A ${view}: %s then a 6.5s successful retry survives polling`,
      async (fault) => {
        const api = new Backend()
        api.firstSnapshotFault = fault
        const h = await mount(api, { fullscreen })
        expect(api.lists).toHaveLength(2)
        expect(api.cursors).toEqual([null])
        api.first = page([row('snapshot', 1), base])
        await advance(90_000)
        // A healthy transport sends pings throughout. The only GETs are native
        // page one, failed snapshot and its retry. Zero SSE restarts in 90s.
        expect.soft(api.cursors).toEqual([null])
        expect.soft(api.lists.map((c) => c.at)).toHaveLength(3)
        if (fault === 'timeout')
          expect.soft(api.lists[1].signal?.aborted).toBe(true)
        expect.soft(api.lists[2]?.signal?.aborted).toBe(false)
        expect.soft(h.rows()).toEqual([['snapshot', 'base']])
        await h.send(1, row('after', 2))
        expect(h.rows()).toEqual([['after', 'snapshot', 'base']])
      }
    )

    it(`P1-B ${view}: a 6.5s reconnect keeps after and receives the next log without a list poll`, async () => {
      const api = new Backend()
      const h = await mount(api, { fullscreen })
      const applied = row('applied')
      await h.send(1, applied)
      expect(h.rows()).toEqual([['applied', 'base']])
      api.first = page([applied, base])
      api.headerMs = 6500
      const before = api.lists.length
      await h.disconnect()
      await advance(90_000)
      // Exactly one break: at most two subscriptions including the initial one.
      expect.soft(api.lists.map((c) => c.at)).toHaveLength(before)
      expect.soft(api.cursors).toEqual([null, 'ul-a:1'])
      expect.soft(api.streams[1]?.signal?.aborted).toBe(false)
      await h.send(2, row('resumed', 2))
      expect(h.rows()).toEqual([['resumed', 'applied', 'base']])
    })
  }

  it('404 enables periodic GETs, a successful probe and snapshot stop them', async () => {
    const api = new Backend()
    api.status = 404
    const h = await mount(api)
    api.first = page([row('polled')])
    await advance(16_000)
    expect(api.lists.length).toBeGreaterThanOrEqual(3)
    expect(h.rows()).toEqual([['polled']])
    const probes = api.streams.length
    api.status = 200
    api.first = page([row('restored')])
    await advance(21_000)
    expect(api.streams.length).toBeGreaterThan(probes)
    expect(h.rows()).toEqual([['restored']])
    const lists = api.lists.length
    await advance(30_000)
    expect(api.lists).toHaveLength(lists)
    await h.send(1, row('after', 2))
    expect(h.rows()).toEqual([['after', 'restored']])
  })

  it('SSE disabled while automatic refresh is enabled keeps ordinary periodic GETs', async () => {
    const api = new Backend()
    const h = await mount(api, { enabled: false })
    api.first = page([row('polled')])
    await advance(16_000)
    expect(api.streams).toHaveLength(0)
    expect(api.lists.length).toBeGreaterThanOrEqual(3)
    expect(h.rows()).toEqual([['polled']])
  })

  it('P2-1 control: the mounted Retry button retries a failed initial page', async () => {
    const api = new Backend()
    api.firstReplies.push(
      async () => failed(),
      async () => failed()
    )
    const h = await mount(api, { enabled: false, autoRefresh: false })
    await advance(1500)
    expect(api.pagesRequested).toEqual([null, null])
    await h.retry()
    await advance(200)
    expect(api.pagesRequested).toEqual([null, null, null])
    expect(h.rows()).toEqual([['base']])
  })

  it.each(['pending', 'complete'] as const)(
    'P2-1: scan cursor Retry while recovery snapshot is %s',
    async (phase) => {
      const api = new Backend()
      const scan = page([], true)
      // The table sees an empty scan page on handshake, then auto-fetches the
      // next cursor. Fail both the request and TanStack's one native retry.
      api.firstReplies.push(
        async () => json(page([base])),
        async () => json(scan),
        phase === 'pending' ? waitForAbort : async () => json(scan)
      )
      api.nextReplies.push(
        async () => failed(),
        async () => failed()
      )
      const h = await mount(api)
      await advance(2000)
      const cursor = history.id
      expect(h.rows()).toEqual([[]])
      expect(api.pagesRequested).toEqual([null, null, cursor, cursor, null])
      await h.retry()
      await advance(500)
      expect.soft(api.pagesRequested.slice(5)).toEqual([cursor])
      expect(h.rows()).toEqual([[], ['found']])
    }
  )

  it('P2-2: a truncated HTTP 200 on the fallback poll preserves the last valid page', async () => {
    const api = new Backend()
    api.status = 404
    const truncated = async () =>
      new Response('{"ok":true,"data":{"logs":[', {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      })
    api.firstReplies.push(async () => json(page([base])), truncated, truncated)
    const h = await mount(api, { cacheOnly: true })
    expect(h.rows()).toEqual([['base']])
    await advance(5200)
    expect(api.lists.length).toBeGreaterThanOrEqual(2)
    expect(h.data()?.pages.map((p) => Array.isArray(p.logs))).toEqual([true])
    expect(h.rows()).toEqual([['base']])
    api.first = page([row('healthy')])
    await advance(13_000)
    expect(h.rows()).toEqual([['healthy']])
  })

  // Disable the table's timer here to isolate header/body deadlines from P1-B.
  // A successful header starts a new 40s budget for the first body byte.
  it.each([35_000, 38_000])(
    'P2-3: HTTP 200 at %ims then connected 4s later survives',
    async (headerMs) => {
      const api = new Backend()
      const h = await mount(api, { autoRefresh: false })
      await h.send(1, row('applied'))
      api.headerMs = headerMs
      api.firstByteMs = 4000
      await h.disconnect()
      await advance(46_000)
      expect.soft(api.cursors).toEqual([null, 'ul-a:1'])
      expect.soft(api.streams[1]?.signal?.aborted).toBe(false)
      await h.send(2, row('resumed', 2))
      expect(h.rows()).toEqual([['resumed', 'applied', 'base']])
    }
  )

  it('P2-3: 40s of body silence after slow HTTP 200 aborts and resumes from the last applied id', async () => {
    const api = new Backend()
    const h = await mount(api, { autoRefresh: false })
    await h.send(1, row('applied'))
    api.headerMs = 38_000
    api.firstByteMs = 90_000
    await h.disconnect()
    await advance(2000)
    expect(api.cursors).toEqual([null, 'ul-a:1'])
    const slow = api.streams[1]
    const deadline = slow.at + 38_000 + 40_000
    // The next attempt can respond immediately after the stalled one times out.
    await advance(slow.at + 39_000 - Date.now())
    api.headerMs = 0
    api.firstByteMs = 0
    await advance(deadline - Date.now() - 100)
    expect
      .soft(slow.signal?.aborted, '100ms before the body deadline')
      .toBe(false)
    expect.soft(api.streams).toHaveLength(2)
    await advance(200)
    expect(slow.signal?.aborted, '100ms after the body deadline').toBe(true)
    await advance(3000)
    expect(api.cursors).toEqual([null, 'ul-a:1', 'ul-a:1'])
    expect(api.streams[2].at).toBeGreaterThanOrEqual(deadline)
    await h.send(2, row('resumed', 2))
    expect(h.rows()).toEqual([['resumed', 'applied', 'base']])
  })
})
