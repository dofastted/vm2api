/**
 * #4669 gate v6 — 257 tests. Copy to web/src/features/logs/item62-4669-gate-v6-invariant.test.tsx
 * From web/ run ./node_modules/.bin/vitest run src/features/logs/item62-4669-gate-v6-invariant.test.tsx
 * No new exports or options. All deadlines are virtual and all counters are HTTP requests.
 * A: T=45s (v4 normal maximum 43.25s) + 5s main / 3s fullscreen + 1.5s slack.
 * Includes a first GET stuck at headers or mid-body. The individual request never
 * completes by itself. Other requests can succeed throughout the 60s/150s fault,
 * so the client must abort and recover by the same visibility deadline.
 * B: 125s after service restoration covers an old 40s watchdog, 18s max jittered
 * backoff, 38s headers, 6.5s snapshot, 15s heartbeat and 7.5s slack. Then require
 * live delivery, 16s with zero polls, and an applied cursor on a forced reconnect.
 * C: v5's ten normal paths and manual Retry control remain in force.
 * D: per rolling 60s during failure allow 10 subscriptions (1/2/4/8/15s capped
 * backoff with -20% jitter gives at most 8 starts, plus two transition slots),
 * 24 main / 32 fullscreen list GETs (12/20 polls + 10 handshakes + 2 retries).
 * From the third EOF, gaps must exceed initial jitter (1.2s) even for 15s streams.
 * Per seed: 20 EOF + 12 recovery + 8 hanging reads and 3 families x 14 staggered
 * v5 prefixes. Slow probes start only after observing a fallback GET. A resumed
 * probe uses replay; only a fresh probe needs a post-connect snapshot.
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
const seeds = [4669, 4671, 20261220]
const lifetimes = [100, 500, 1600, 5000, 15000]
const headers = [0, 6500, 20000, 38000]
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
type ReadFault = (typeof reads)[number]
type Outage = (typeof outages)[number]
type Fault = ReadFault | Outage
type Hang = {
  phase: 'first' | 'snapshot'
  part: 'headers' | 'body'
  duration: number
}
type Failure =
  | { kind: 'eof'; lifetime: number; preamble: 'connected' | 'ping' }
  | { kind: 'probe'; headerMs: number; snapshotMs: number }
  | { kind: 'hang'; hang: Hang }
type Case = {
  name: string
  seed: number
  fullscreen: boolean
  resume: boolean
  fault: Failure
  prior?: Fault
}
// Rotate hosts and pair each v5 prefix with one sample of every fault family
// per seed. The stride is coprime to all three family sizes (20, 12, 8).
const matrix: Case[] = []
for (const [s, seed] of seeds.entries()) {
  const add = (fault: Failure, resume: boolean, prior?: Fault) => {
    const fullscreen = (matrix.length + s) % 2 === 1
    const description =
      fault.kind === 'hang'
        ? `${fault.hang.phase} ${fault.hang.part} ${fault.hang.duration}`
        : fault.kind === 'probe'
          ? `headers ${fault.headerMs} snapshot ${fault.snapshotMs}`
          : `${fault.preamble} ${fault.lifetime}`
    const name = `${seed} ${fullscreen ? 'full' : 'main'} ${prior ?? 'single'} -> ${fault.kind} ${description} ${resume ? 'resume' : 'fresh'}`
    matrix.push({ name, seed, fullscreen, resume, fault, prior })
  }
  const families: { fault: Failure; resume: boolean }[][] = [[], [], []]
  for (const resume of [false, true]) {
    for (const preamble of ['connected', 'ping'] as const)
      for (const lifetime of lifetimes)
        families[0].push({ fault: { kind: 'eof', lifetime, preamble }, resume })
    for (const headerMs of headers)
      for (const snapshotMs of resume ? [0] : [0, 6500])
        families[1].push({
          fault: { kind: 'probe', headerMs, snapshotMs },
          resume,
        })
  }
  for (const phase of ['first', 'snapshot'] as const)
    for (const part of ['headers', 'body'] as const)
      for (const duration of [60000, 150000])
        families[2].push({
          fault: { kind: 'hang', hang: { phase, part, duration } },
          resume: false,
        })
  for (const family of families) {
    for (const { fault, resume } of family) add(fault, resume)
    for (const [i, prior] of [...reads, ...outages].entries()) {
      const { fault, resume } = family[(i * 11 + s * 7) % family.length]
      add(fault, resume, prior)
    }
  }
}
function randomSource(seed: number) {
  let state = seed
  return () => {
    state = (Math.imul(state, 1664525) + 1013904223) >>> 0
    return state / 4294967296
  }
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

// An individual TCP exchange can wedge while independent requests still work.
// There is no server timer. Only the caller's AbortSignal can end this exchange.
function wedge(part: Hang['part'], signal?: AbortSignal) {
  if (part === 'headers') return waitForAbort(signal)
  return new Response(
    new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(new TextEncoder().encode('{"ok":true,"data":'))
        signal?.addEventListener(
          'abort',
          () => controller.error(new DOMException('Aborted', 'AbortError')),
          { once: true }
        )
      },
    }),
    { headers: { 'Content-Type': 'application/json' } }
  )
}
type Stream = ReturnType<typeof streamBody>
class Backend {
  readonly streams: Call[] = []
  readonly lists: Call[] = []
  readonly rows = [base]
  readonly journal: UsageLogRow[] = []
  readonly failures: Call[] = []
  readonly slowReads: Call[] = []
  readonly watchdogDurations: number[] = []
  private client?: Stream
  private healthy = false
  private clock = 0
  private nextSnapshot = false
  private firstFailures = 0
  private snapshotFailures = 0
  private timeout = false
  outage?: Outage
  hang?: Hang
  wedged?: Call
  lifetime = 100
  headerMs = 0
  firstByteMs = 0
  snapshotMs = 0
  retryMs = 0
  get expected() {
    return this.rows.map((r) => r.requestId)
  }
  get cursor() {
    return `ul-a:${this.journal.length}`
  }
  beginRead(fault: ReadFault) {
    this.timeout = fault.endsWith('timeout')
    const count = this.timeout ? 1 : Number(fault.slice(-1))
    if (fault.startsWith('first')) this.firstFailures = count
    else this.snapshotFailures = count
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
    const outage = this.outage
    if (outage) this.failures.push(call)
    if (outage === 'headers-hung') {
      signal?.addEventListener(
        'abort',
        () => this.watchdogDurations.push(Date.now() - call.at),
        { once: true }
      )
      return waitForAbort(signal)
    }
    if (outage === 'reject') throw new TypeError('Network unavailable')
    if (outage === '503' || outage === '404')
      return Response.json({ ok: false }, { status: Number(outage) })
    await delay(this.headerMs, signal)
    const stream = streamBody(signal)
    this.client = stream
    this.healthy = false
    const connected = () => {
      if (signal?.aborted || stream !== this.client) return
      const after = call.url.searchParams.get('after')
      this.nextSnapshot = !after && outage !== 'ping-only'
      stream.push(outage === 'ping-only' ? ': ping\n\n' : ': connected\n\n')
      if (outage) {
        setTimeout(stream.close, this.lifetime)
        return
      }
      const heartbeat = setInterval(() => stream.push(': ping\n\n'), 15000)
      signal?.addEventListener('abort', () => clearInterval(heartbeat), {
        once: true,
      })
      this.healthy = true
      if (after) {
        const index = this.journal.findIndex(
          (_, i) => `ul-a:${i + 1}` === after
        )
        this.journal
          .slice(index + 1)
          .forEach((value, i) => stream.push(log(index + i + 2, value)))
      } else {
        // Registration marker only available through the current HTTP snapshot.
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
    const req = input instanceof Request ? input : undefined
    const url = new URL(req?.url ?? String(input), 'http://localhost')
    const signal = init?.signal ?? req?.signal
    const call = { url, signal, at: Date.now() }
    if ((init?.method ?? req?.method ?? 'GET') !== 'GET')
      throw Error(`Unexpected method ${url}`)
    if (url.pathname === `${path}/stream`) return this.subscribe(call)
    if (url.pathname !== path || url.searchParams.has('cursor_id'))
      throw Error(`Unexpected request ${url}`)
    this.lists.push(call)
    const snapshot = this.nextSnapshot
    this.nextSnapshot = false
    if (
      this.hang &&
      !this.wedged &&
      (this.hang.phase === 'snapshot') === snapshot
    ) {
      this.wedged = call
      return wedge(this.hang.part, signal)
    }
    // A reset must commit the empty query state before its fresh page arrives.
    if (this.hang?.phase === 'snapshot' && !this.wedged && !snapshot)
      await delay(300, signal)
    if (this.firstFailures || this.snapshotFailures) {
      if (this.firstFailures > 0) this.firstFailures--
      else if (!this.streams.length)
        return json({ logs: this.rows, hasMore: false, nextCursor: null })
      else this.snapshotFailures--
      this.failures.push(call)
      if (this.timeout) {
        if (snapshot) return waitForAbort(signal)
        await delay(30000, signal)
        throw new DOMException('Transport timed out', 'TimeoutError')
      }
      return failed()
    }
    if (snapshot && this.snapshotMs) {
      this.slowReads.push(call)
      await delay(this.snapshotMs, signal)
    }
    if (this.failures.length && this.retryMs) await delay(this.retryMs, signal)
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

const visibilityMs = (h: Host) => 45000 + h.pollMs + 1500
function windowPeak(calls: Call[]) {
  let left = 0,
    peak = 0
  for (const [i, call] of calls.entries()) {
    while (call.at - calls[left].at >= 60000) left++
    peak = Math.max(peak, i - left + 1)
  }
  return peak
}
async function until(deadline: number, predicate: () => boolean) {
  while (!predicate() && Date.now() < deadline)
    await advance(Math.min(250, deadline - Date.now()))
}
async function visible(h: Host, name: string, deadline: number) {
  await until(deadline, () => h.rows().includes(name))
  expect
    .soft(h.rows(), `A: ${name} missing at visibility deadline`)
    .toContain(name)
}
async function insertDuring(h: Host, name: string) {
  const deadline = Date.now() + visibilityMs(h)
  h.api.insert(name)
  await visible(h, name, deadline)
}
// A read prefix settles on this same mounted query. A transport prefix hands
// its still-active outage to the next failure without a healthy intervening SSE.
async function prepare(test: Case, api: Backend, random: () => number) {
  const { prior, resume, fullscreen, fault } = test
  const priorRead = reads.find((f) => f === prior)
  const priorOutage = outages.find((f) => f === prior)
  if (priorRead) api.beginRead(priorRead)
  if (!prior && fault.kind === 'hang') api.hang = fault.hang
  const h = await mount(api, fullscreen)
  if (!prior && fault.kind === 'hang') return h
  if (priorRead) {
    const expected = priorRead.endsWith('timeout')
      ? 1
      : Number(priorRead.slice(-1))
    await until(
      Date.now() + 70000,
      () =>
        api.failures.length >= expected &&
        h.rows().some((id) => id?.startsWith('snapshot-'))
    )
    expect(api.failures.length, 'prefix read injections').toBe(expected)
    expect(
      h.rows().some((id) => id?.startsWith('snapshot-')),
      'prefix snapshot'
    ).toBe(true)
  }
  if (resume) {
    await h.insert('anchor')
    expect(h.rows()).toContain('anchor')
  }
  await advance(2000)
  if (priorOutage) {
    api.outage = priorOutage
    api.lifetime = priorOutage === 'ping-only' ? 41000 : 100
    await tick(0, () => api.disconnect())
    await until(Date.now() + 4000, () => api.failures.length > 0)
    expect(api.failures.length, 'prefix stream injection').toBeGreaterThan(0)
  }
  if (prior) await advance(250 + Math.floor(random() * 600))
  api.outage = undefined
  if (fault.kind === 'hang') {
    api.hang = fault.hang
    await h.reset()
  }
  return h
}
function budget(h: Host, start: number, end: number) {
  const during = (call: Call) => call.at >= start && call.at < end
  expect
    .soft(
      windowPeak(h.api.streams.filter(during)),
      'D: subscriptions in rolling minute'
    )
    .toBeLessThanOrEqual(10)
  expect
    .soft(
      windowPeak(h.api.lists.filter(during)),
      'D: list GETs in rolling minute'
    )
    .toBeLessThanOrEqual(60000 / h.pollMs + 12)
}
async function recover(h: Host, anchor: string | null, probeStart: number) {
  const { api } = h
  const firstHealthy = api.streams.length
  api.outage = undefined
  api.hang = undefined
  await advance(125000)

  // A wedge can recover on its original stream, without any reconnect.
  if (probeStart >= 0) {
    const probes = api.streams.slice(probeStart)
    expect.soft(probes.length, 'B: missing probe').toBeGreaterThan(0)
    expect
      .soft(
        probes.every((c) => c.url.searchParams.get('after') === anchor),
        'B: changed cursor during fallback'
      )
      .toBe(true)
    expect
      .soft(
        api.streams.length - firstHealthy,
        'B: one healthy probe must survive polling'
      )
      .toBe(1)
    expect
      .soft(
        api.streams[firstHealthy]?.signal?.aborted,
        'B: healthy probe aborted'
      )
      .toBe(false)
    if (api.watchdogDurations.length) {
      expect
        .soft(
          api.watchdogDurations.every((ms) => ms >= 40000),
          'B: a poll cut short the header watchdog'
        )
        .toBe(true)
    }
    if (api.snapshotMs) {
      expect
        .soft(api.slowReads.length, 'B: slow snapshot must complete once')
        .toBe(1)
      expect
        .soft(api.slowReads[0]?.signal?.aborted, 'B: snapshot aborted')
        .toBe(false)
    }
  }
  api.headerMs = 0
  api.snapshotMs = 0
  const getCount = api.lists.length
  const subscriptionCount = api.streams.length
  await h.insert('live-proof')
  expect
    .soft(h.rows(), 'B: snapshot, missed rows and live delivery exactly once')
    .toEqual(api.expected)
  await advance(16000)
  expect.soft(api.lists.length, 'B: polling after recovery').toBe(getCount)
  expect
    .soft(api.streams.length, 'B: subscription churn')
    .toBe(subscriptionCount)
  await tick(0, () => api.disconnect())
  await advance(2000)
  expect
    .soft(
      api.streams[subscriptionCount]?.url.searchParams.get('after'),
      'B: last applied cursor'
    )
    .toBe(api.cursor)
}
async function exercise(test: Case) {
  const { seed, resume, fault } = test
  const random = randomSource(seed + test.name.length * 71)
  vi.spyOn(Math, 'random').mockImplementation(randomSource(seed))
  const api = new Backend()
  const h = await prepare(test, api, random)
  if (fault.kind === 'hang') {
    await until(Date.now() + 3000, () => Boolean(api.wedged))
    const stuck = api.wedged
    if (!stuck) throw Error('expected a wedged HTTP request')
    await advance(50 + Math.floor(random() * 300))
    await insertDuring(h, 'early')
    expect.soft(stuck.signal?.aborted, 'A: wedged GET still pending').toBe(true)
    const end = stuck.at + fault.hang.duration
    await advance(end - Date.now() - 2000)
    api.insert('late')
    const deadline = Date.now() + visibilityMs(h)
    await advance(end - Date.now())
    budget(h, stuck.at, end)
    api.hang = undefined
    await visible(h, 'late', deadline)
    await recover(h, null, -1)
    return
  }
  const anchor = resume ? api.cursor : null
  const firstStream = api.streams.length
  const firstFailure = api.failures.length
  if (fault.kind === 'eof') {
    api.lifetime = fault.lifetime
    api.outage = fault.preamble === 'ping' ? 'ping-only' : 'short'
  } else api.outage = 'headers-hung'
  await tick(0, () => api.disconnect())
  await until(Date.now() + 65000, () => api.failures.length > firstFailure)
  expect(api.failures.length, 'HTTP fault reached').toBeGreaterThan(
    firstFailure
  )
  const start = api.streams[firstStream].at
  await advance(20 + Math.floor(random() * 450))
  await insertDuring(h, 'early')
  if (fault.kind === 'eof') {
    await advance(start + 58000 + Math.floor(random() * 7000) - Date.now())
    await insertDuring(h, 'late')
    await advance(start + 120000 - Date.now())
    const attempts = api.streams.slice(firstStream)
    // Long lifetimes alone may hide a reset even within the per-minute cap.
    const gaps = attempts
      .slice(3)
      .map((c, i) => c.at - attempts[i + 2].at - fault.lifetime)
    expect.soft(gaps.length, 'D: sustained probes').toBeGreaterThan(0)
    expect
      .soft(
        gaps.every((gap) => gap >= 1500),
        'D: repeated EOF resets backoff'
      )
      .toBe(true)
  } else {
    await advance(start + 56000 - Date.now())
    expect(
      api.lists.some((c) => c.at >= start),
      'B: fallback GET before restoring transport'
    ).toBe(true)
    api.headerMs = fault.headerMs
    api.snapshotMs = fault.snapshotMs
  }
  budget(h, start, Date.now())
  await recover(h, anchor, firstStream)
}
describe('#4669 v6', () => {
  it.each(matrix.map((test) => [test.name, test] as const))(
    '%s',
    (_name, test) => exercise(test)
  )
  for (const view of ['main', 'fullscreen'] as const) {
    it.each(['snapshot-500x1', 'snapshot-timeout'] as const)(
      `C ${view}: %s and 6.5s retry`,
      async (fault) => {
        const api = new Backend()
        api.beginRead(fault)
        api.retryMs = 6500
        const h = await mount(api, view === 'fullscreen')
        await advance(45000)
        expect(api.lists).toHaveLength(3)
        expect(api.lists[2].signal?.aborted).toBe(false)
        expect(api.streams.map((c) => c.url.searchParams.get('after'))).toEqual(
          [null]
        )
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
        await advance(45000)
        expect(api.streams.map((c) => c.url.searchParams.get('after'))).toEqual(
          [null, 'ul-a:1']
        )
        expect(api.streams[1].signal?.aborted).toBe(false)
        expect(api.lists).toHaveLength(2)
        await h.insert('live')
        expect(h.rows()).toEqual(api.expected)
      }
    )
  }
  it('manual Retry remains available with auto-refresh off', async () => {
    const api = new Backend()
    api.beginRead('first-500x2')
    const h = await mount(api, false, false)
    await advance(1500)
    expect(api.lists).toHaveLength(2)
    await h.retry()
    await advance(500)
    expect(api.lists).toHaveLength(3)
    expect(h.rows()).toEqual(['base'])
  })
})
