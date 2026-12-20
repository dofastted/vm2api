/**
 * #4669 gate v5 — 326 tests. Copy to web/src/features/logs/item62-4669-gate-v5-invariant.test.tsx
 * From web/ run ./node_modules/.bin/vitest run src/features/logs/item62-4669-gate-v5-invariant.test.tsx
 * Public contract: no new exports or options. Default visibility threshold T = 45s.
 * A: a new row must reach page one within T + pollMs (3s/5s) + 1.5s scheduling slack.
 * B: after fault removal allow 70s (503 probes take 60s). Require a useful connection,
 *    its snapshot or resumed replay, no more periodic GETs, and exact applied cursors.
 * C: normal recovery consumes no list polls, including the 30s snapshot timeout +
 *    1.2s retry + 6.5s GET (37.711s observed). The slowest valid v4 connection was
 *    1.2s backoff + 38s headers + 4s first frame (43.250s observed), leaving 1.75s.
 *    v2/v3 normal paths are shorter. v4's deliberate 40s body silence after 38s
 *    headers is a transport failure (80.549s through retry, polling disabled).
 *    T enables fallback reads independently of transport deadlines; preserve both
 *    watchdog windows and the resume cursor while the probe is pending.
 *
 * 14 faults × 3 seeds + C(14,2) staggered pairs × 3 seeds = 315 matrix cases.
 * Each pair shares one mounted host and cache. Revisit page one for a second GET
 * fault. Switch stream failures without a healthy interval; a short-lived
 * connected comment alone cannot reset the accumulated outage indefinitely.
 * 10 normal controls + one manual Retry control. Real VirtualizedLogsTable owns
 * usageLogsBatchQueryOptions, refetchInterval, and the Retry action. Only the
 * presentation layer and HTTP transport are stubbed. All time is virtual.
 */
import { act, useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import { createRoot } from 'react-dom/client'
import {
  environmentManager,
  onlineManager,
  QueryClient,
  QueryClientProvider,
  type InfiniteData,
} from '@tanstack/react-query'
import type { UsageLogRow } from '@/types/panel-usage-logs'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { USAGE_LOGS_BATCH_QUERY_KEY } from './queries'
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
const threshold = 45_000
const recoveryMs = 70_000
const seeds = [4669, 4671, 20261220]
const reads = [
  'first-500x1',
  'first-500x2',
  'first-500x3',
  'first-timeout',
  'snapshot-500x1',
  'snapshot-500x2',
  'snapshot-500x3',
  'snapshot-timeout',
] as const
const outages = [
  'short',
  'ping-only',
  'headers-hung',
  '503',
  'reject',
  '404',
] as const
const faults = [...reads, ...outages] as const
type Fault = (typeof faults)[number]
type Scenario = { seed: number; first: Fault; second: Fault | 'single' }
const cases: Scenario[] = []
for (const seed of seeds) {
  for (const [i, first] of faults.entries()) {
    cases.push({ seed, first, second: 'single' })
    for (const second of faults.slice(i + 1))
      cases.push({ seed, first, second })
  }
}

function randomSource(seed: number) {
  let state = seed
  return () => {
    state = (Math.imul(state, 1664525) + 1013904223) >>> 0
    return state / 4294967296
  }
}

function isRead(fault: Fault) {
  return fault.startsWith('first-') || fault.startsWith('snapshot-')
}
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

type Stream = ReturnType<typeof streamBody>
class Backend {
  readonly streams: Call[] = []
  readonly lists: Call[] = []
  private readonly rows = [base]
  private readonly journal: UsageLogRow[] = []
  private client?: Stream
  private healthy = false
  private fault?: Fault
  private remaining = 0
  private waitForSubscription = 0
  private clock = 0
  headerMs = 0
  firstByteMs = 0
  retryMs = 0
  injected: Call[] = []

  get cursors() {
    return this.streams.map((c) => c.url.searchParams.get('after'))
  }
  get cursor() {
    return `ul-a:${this.journal.length}`
  }
  get expected() {
    return this.rows.map((r) => r.requestId)
  }

  begin(fault: Fault) {
    this.fault = fault
    this.injected = []
    this.remaining = fault.endsWith('timeout')
      ? 1
      : Number(fault.split('x')[1] ?? 0)
    this.waitForSubscription = this.streams.length
    if (!isRead(fault)) this.disconnect()
  }
  restore() {
    this.fault = undefined
    this.remaining = 0
    // Do not close the socket or force a refetch: recovery is the client's job.
  }
  disconnect() {
    this.healthy = false
    this.client?.close()
  }
  insert(name: string) {
    const value = row(name, ++this.clock)
    this.rows.unshift(value)
    this.journal.push(value)
    if (this.healthy) this.client?.push(log(this.journal.length, value))
  }
  private async subscribe(call: Call) {
    this.streams.push(call)
    const { signal } = call
    const fault = this.fault
    if (fault && !isRead(fault)) this.injected.push(call)
    if (fault === 'headers-hung') return waitForAbort(signal)
    if (fault === 'reject') throw new TypeError('Network unavailable')
    if (fault === '503' || fault === '404')
      return Response.json({ ok: false }, { status: Number(fault) })
    await delay(this.headerMs, signal)
    const stream = streamBody(signal)
    this.client = stream
    this.healthy = false
    let heartbeat: ReturnType<typeof setInterval> | undefined
    const stop = () => {
      clearInterval(heartbeat)
      if (this.client === stream) this.healthy = false
    }
    signal?.addEventListener('abort', stop, { once: true })
    const connected = () => {
      if (signal?.aborted || stream !== this.client) return
      if (fault !== 'ping-only') stream.push(': connected\n\n')
      if (fault === 'short') {
        setTimeout(() => {
          stop()
          stream.close()
        }, 100)
        return
      }
      heartbeat = setInterval(() => stream.push(': ping\n\n'), 15_000)
      if (fault === 'ping-only') return
      this.healthy = true
      const after = call.url.searchParams.get('after')
      if (after) {
        const index = this.journal.findIndex(
          (_, i) => `ul-a:${i + 1}` === after
        )
        this.journal
          .slice(index + 1)
          .forEach((value, i) => stream.push(log(index + i + 2, value)))
      } else {
        // Only an HTTP snapshot can supply this row. It predates registration.
        this.rows.unshift(row(`snapshot-${this.streams.length}`, ++this.clock))
      }
    }
    if (this.firstByteMs) setTimeout(connected, this.firstByteMs)
    else connected()
    return new Response(stream.body, {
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
    if (url.pathname === `${path}/stream`) return this.subscribe(call)
    if (url.pathname !== path || url.searchParams.has('cursor_id'))
      throw Error(`Unexpected request ${url}`)
    this.lists.push(call)
    const fault = this.fault
    if (
      fault &&
      this.remaining > 0 &&
      (fault.startsWith('first-') ||
        this.streams.length > this.waitForSubscription)
    ) {
      this.remaining--
      this.injected.push(call)
      if (fault === 'snapshot-timeout') return waitForAbort(signal)
      if (fault === 'first-timeout') {
        // The native query uses the transport's deadline. The independent SSE
        // snapshot above must instead be cancelled by its own AbortController.
        await delay(30_000, signal)
        throw new DOMException('Transport timed out', 'TimeoutError')
      }
      return failed()
    }
    if (this.injected.length) await delay(this.retryMs, signal)
    return json({ logs: this.rows, hasMore: false, nextCursor: null })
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
  vi.restoreAllMocks()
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

async function mount(api: Backend, fullscreen: boolean, autoRefresh = true) {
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
  function Host() {
    const scrollRef = useRef<HTMLDivElement>(null)
    const [mainReady, setMainReady] = useState(false)
    const [fullReady, setFullReady] = useState(false)
    const [mainFetching, setMainFetching] = useState(false)
    const [fullFetching, setFullFetching] = useState(false)
    const live = useLiveUsageLogs({
      filters,
      queryKey: key,
      enabled: autoRefresh || fullscreen,
      scrollRef,
      detailOpen: false,
      snapshotReady: mainReady || (fullscreen && fullReady),
      isFetching: fullscreen ? fullFetching : mainFetching,
    })
    const props = {
      filters,
      onOpenDetail: () => {},
      liveActive: live.liveActive,
      liveStatus: live.status,
      livePollingFallback: live.pollingFallback,
      livePaginationError: live.paginationError,
      onRetryLogs: live.retryLogs,
      livePendingCount: live.pendingCount,
      onLiveFlush: live.flush,
    }
    return (
      <>
        <VirtualizedLogsTable
          {...props}
          liveStatus={autoRefresh ? live.status : undefined}
          livePollingFallback={autoRefresh ? live.pollingFallback : undefined}
          autoRefreshEnabled={autoRefresh && !fullscreen}
          onSnapshotReadyChange={setMainReady}
          onFetchingChange={setMainFetching}
        />
        {fullscreen && (
          <VirtualizedLogsTable
            {...props}
            autoRefreshEnabled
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
  const rows = () =>
    qc
      .getQueryData<InfiniteData<Page, Cursor | null>>(key)
      ?.pages[0]?.logs.map((r) => r.requestId) ?? []
  return {
    api,
    rows,
    pollMs: fullscreen ? 3000 : 5000,
    retry: () => tick(5, () => retryClick?.()),
    // Exercise a new native read on the same mounted page, as after a reset.
    reset: () =>
      tick(10, () => {
        void qc.resetQueries({ queryKey: key, exact: true })
      }),
    insert: async (name: string) => {
      await tick(0, () => api.insert(name))
      await advance(500)
    },
  }
}

type Host = Awaited<ReturnType<typeof mount>>

async function checkVisibility(h: Host, fault: Fault, random: () => number) {
  const { api } = h
  // A previous 503 can leave a 60s probe pending. Start A at insertion after
  // the new transport fault has actually been exercised, not during that wait.
  const until = Date.now() + 65_000
  while (!api.injected.length && Date.now() < until) await advance(100)
  expect(
    api.injected.length,
    `HTTP fault ${fault} must be reached`
  ).toBeGreaterThan(0)
  const measure = async (name: string) => {
    const deadline = Date.now() + threshold + h.pollMs + 1500
    await h.insert(name)
    while (!h.rows().includes(name) && Date.now() < deadline) {
      await advance(Math.min(500, deadline - Date.now()))
    }
    expect
      .soft(h.rows(), `A: ${name} invisible at T + ${h.pollMs}ms + 1500ms`)
      .toContain(name)
  }
  // First marker during a finite fault, before even the fastest 800ms retry.
  await advance(20 + Math.floor(random() * 420))
  await measure(`${fault}-early`)
  if (isRead(fault)) {
    const count = fault.endsWith('timeout') ? 1 : Number(fault.slice(-1))
    expect.soft(api.injected).toHaveLength(count)
    if (fault === 'snapshot-timeout')
      expect(api.injected[0].signal?.aborted).toBe(true)
  } else {
    // The second insertion samples a different phase of the polling interval.
    // Keep the fault active across both deadlines, including repeated EOFs.
    await advance(1 + Math.floor(random() * h.pollMs * 2))
    await measure(`${fault}-late`)
  }
}

async function checkRecovery(h: Host) {
  const { api } = h
  api.restore()
  await advance(recoveryMs)
  // A healthy subscription must both deliver a new SSE-only observation and
  // have applied the current generation. Ordinary polling cannot pass this.
  const before = api.lists.length
  const subscriptions = api.streams.length
  await h.insert('live-proof')
  expect(h.rows(), 'B: current snapshot, missed rows and live proof').toEqual(
    api.expected
  )
  expect(api.lists).toHaveLength(before)
  await advance(16_000)
  expect(api.lists, 'B: stable stream suppresses periodic GETs').toHaveLength(
    before
  )
  expect(api.streams).toHaveLength(subscriptions)
  // Check two successive applied IDs through real reconnect URLs. A stale id
  // would silently replay old rows even if row-key dedup hid the regression.
  for (const name of ['first-resume', 'second-resume']) {
    const cursor = api.cursor
    const count = api.streams.length
    await tick(0, () => api.disconnect())
    await advance(2000)
    expect(
      api.cursors.slice(count),
      'B: resume after last committed row'
    ).toEqual([cursor])
    await h.insert(name)
    expect(h.rows(), 'B: exactly one copy per request, in order').toEqual(
      api.expected
    )
    expect(api.lists).toHaveLength(before)
  }
}

describe('#4669 v5', () => {
  it.each(cases)(
    'seed $seed: $first / $second',
    async ({ seed, first, second }) => {
      const random = randomSource(
        seed +
          faults.indexOf(first) * 101 +
          faults.indexOf(second === 'single' ? first : second)
      )
      vi.spyOn(Math, 'random').mockImplementation(randomSource(seed))
      const api = new Backend()
      if (isRead(first)) api.begin(first)
      const h = await mount(api, seed === 4671)
      if (!isRead(first)) {
        // Force the resumed path. A cursorless short stream can mask lost
        // visibility by reloading page one on every connected comment.
        await h.insert('anchor')
        expect(h.rows()).toContain('anchor')
        api.begin(first)
      }
      await checkVisibility(h, first, random)
      if (second !== 'single') {
        await advance(350 + Math.floor(random() * 2600))
        if (isRead(first) && !isRead(second)) {
          // A failed bootstrap otherwise masks the second transport fault. Only
          // after recording A as failed, let a manual retry unblock the next phase.
          if (!h.rows().length) {
            await h.retry()
            await advance(2500)
          }
          await h.insert('anchor')
          expect(h.rows()).toContain('anchor')
        }
        api.begin(second)
        if (isRead(second)) await h.reset()
        await checkVisibility(h, second, random)
      }
      await checkRecovery(h)
    }
  )

  for (const view of ['main', 'fullscreen'] as const) {
    it.each(['snapshot-500x1', 'snapshot-timeout'] as const)(
      `C ${view}: %s and 6.5s retry`,
      async (fault) => {
        const api = new Backend()
        api.begin(fault)
        api.retryMs = 6500
        const h = await mount(api, view === 'fullscreen')
        await advance(threshold)
        expect(api.lists).toHaveLength(3)
        expect(api.lists[2].signal?.aborted).toBe(false)
        expect(api.cursors).toEqual([null])
        await h.insert('live')
        expect(h.rows()).toEqual(api.expected)
      }
    )
    it.each([
      [6500, 0],
      [35000, 4000],
      [38000, 4000],
    ])(
      `C ${view}: headers %ims, first frame +%ims`,
      async (headerMs, bodyMs) => {
        const api = new Backend()
        const h = await mount(api, view === 'fullscreen')
        await h.insert('anchor')
        api.headerMs = headerMs
        api.firstByteMs = bodyMs
        await tick(0, () => api.disconnect())
        await advance(threshold)
        expect(api.cursors).toEqual([null, 'ul-a:1'])
        expect(api.streams[1].signal?.aborted).toBe(false)
        expect(api.lists).toHaveLength(2)
        await h.insert('live')
        expect(h.rows()).toEqual(api.expected)
      }
    )
  }
  it('manual Retry remains available with auto-refresh off', async () => {
    const api = new Backend()
    api.begin('first-500x2')
    const h = await mount(api, false, false)
    await advance(1500)
    expect(api.lists).toHaveLength(2)
    await h.retry()
    await advance(500)
    expect(api.lists).toHaveLength(3)
    expect(h.rows()).toEqual(['base'])
  })
})
