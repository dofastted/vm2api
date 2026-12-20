/**
 * #4669 gate v2 — 44 cases. Copy to web/src/features/logs/item62-4669-gate-v2.test.tsx
 * From web/: ./node_modules/.bin/vitest run src/features/logs/item62-4669-gate-v2.test.tsx
 * 实现必须接受这三个选项：maxBufferedRows、burstThreshold、snapshotTimeoutMs。
 * Uses the public hook with a real React root, QueryClient and useInfiniteQuery.
 * The host supplies the page's 5s polling interval and button actions. Only cache
 * rows and HTTP traffic are asserted. The first-page ordering check runs after
 * the hook's handshake. The host's native list loader returns unmodified JSON.
 * All time budgets are virtual. Reconnect checks allow the 1s ±20% jitter,
 * with a 20s budget for retries at the existing 15s backoff cap.
 */
import { act, useLayoutEffect, useRef } from 'react'
import { createRoot } from 'react-dom/client'
import {
  environmentManager,
  onlineManager,
  QueryClient,
  QueryClientProvider,
  useInfiniteQuery,
  type InfiniteData,
} from '@tanstack/react-query'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { UsageLogRow } from '@/types/panel-usage-logs'
import { USAGE_LOGS_BATCH_QUERY_KEY } from './queries'
import {
  useLiveUsageLogs,
  type UseLiveUsageLogsOptions,
} from './use-live-usage-logs'

const path = '/api/panel/usage-logs'
const filters = {}
const key = [...USAGE_LOGS_BATCH_QUERY_KEY, filters] as const
const gap = 'event: snapshot_required\ndata: {"code":"snapshot_required"}\n\n'
const base = row('base', 0)
const history = row('history', -10)
type Cursor = { id: string; createdAt: string }
type Page = { logs: UsageLogRow[]; hasMore: boolean; nextCursor: Cursor | null }
type Options = {
  maxBufferedRows?: number
  burstThreshold?: number
  snapshotTimeoutMs?: number
  poll?: boolean
  first?: Page
  enabled?: boolean
  streamStatus?: number
  manualConnect?: boolean
}

function row(
  name: string,
  time = 1,
  inFlight = false,
  version = 1
): UsageLogRow {
  const wire = {
    id: `${inFlight ? 'live' : 'log'}_${name}`,
    requestId: name,
    request_id: name,
    createdAt: new Date(Date.UTC(2026, 11, 19, 10) + time * 1000).toISOString(),
    inFlight,
    in_flight: inFlight,
    _live: inFlight ? { phase: 'streaming' } : null,
    statusCode: inFlight ? null : 200,
    outputTokens: version,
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
    totalTokens: 1 + version,
    costUsd: 0,
    actualCostUsd: 0,
    groupCostMultiplier: 1,
    costBreakdown: null,
    durationMs: 500,
    firstByteMs: 100,
    ttftMs: 150,
    generationMs: 350,
    stopReason: inFlight ? null : 'end_turn',
    attemptCount: 1,
    finalState: inFlight ? null : 'verified',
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

function log(seq: number, value: UsageLogRow, epoch = 'ul-a') {
  return `id: ${epoch}:${seq}\nevent: log\ndata: ${JSON.stringify(value)}\n\n`
}

function remove(seq: number, name: string) {
  return `id: ul-a:${seq}\nevent: log_remove\ndata: ${JSON.stringify({ requestId: name, request_id: name })}\n\n`
}

function wave(start: number, count = 301) {
  return Array.from({ length: count }, (_, i) =>
    log(start + i, row(`temp-${start + i}`, start + i, true))
  ).join('')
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
      controller.enqueue(new TextEncoder().encode(text))
    },
  }
}

type Call = { url: URL; signal?: AbortSignal; at: number }
type Reply = (signal?: AbortSignal) => Promise<Response>
const json = (data: Page) => Response.json({ ok: true, data })

class Backend {
  first: Page
  next = page([history])
  status: number
  streams: Call[] = []
  lists: Call[] = []
  clients: ReturnType<typeof streamBody>[] = []
  firstReplies: Reply[] = []
  nextReplies: Reply[] = []
  active = new Set<Call>()
  peak = 0

  constructor(private options: Options) {
    this.first = options.first ?? page([base], true)
    this.status = options.streamStatus ?? 200
  }
  get client() {
    return this.clients[this.clients.length - 1]
  }
  get cursors() {
    return this.streams.map((call) => call.url.searchParams.get('after'))
  }
  get firstCalls() {
    return this.lists.filter((call) => !call.url.searchParams.has('cursor_id'))
  }
  get nextCalls() {
    return this.lists.filter((call) => call.url.searchParams.has('cursor_id'))
  }
  get calls() {
    return this.streams.length + this.lists.length
  }

  // A late response models a fetch already fulfilled when the abort reaches the transport.
  hold(kind: 'first' | 'next' = 'first', late = false) {
    let finish!: (response: Response) => void
    const response = new Promise<Response>((resolve) => {
      finish = resolve
    })
    const queue = kind === 'first' ? this.firstReplies : this.nextReplies
    queue.push((signal) => {
      if (!late)
        signal?.addEventListener('abort', () => finish(Response.error()), {
          once: true,
        })
      return response
    })
    return (data: Page) => finish(json(data))
  }

  fetch = async (input: RequestInfo | URL, init?: RequestInit) => {
    const request = input instanceof Request ? input : undefined
    const url = new URL(request?.url ?? String(input), 'http://localhost')
    const signal = init?.signal ?? request?.signal
    const call = { url, signal, at: Date.now() }
    if ((init?.method ?? request?.method ?? 'GET') !== 'GET')
      throw Error(`Expected GET ${url}`)
    if (url.pathname === `${path}/stream`) {
      this.streams.push(call)
      if (this.status !== 200) {
        const code = this.status === 409 ? 'snapshot_required' : 'not_found'
        return Response.json({ ok: false, code }, { status: this.status })
      }
      const client = streamBody(signal)
      this.clients.push(client)
      if (!this.options.manualConnect || this.clients.length > 1)
        client.push(': connected\n\n')
      return new Response(client.body, {
        headers: { 'Content-Type': 'text/event-stream; charset=utf-8' },
      })
    }
    if (url.pathname !== path) throw Error(`Unexpected request ${url}`)
    this.lists.push(call)
    const next = url.searchParams.has('cursor_id')
    const reply = (next ? this.nextReplies : this.firstReplies).shift()
    this.active.add(call)
    this.peak = Math.max(this.peak, this.active.size)
    const release = () => this.active.delete(call)
    signal?.addEventListener('abort', release, { once: true })
    try {
      if (!reply) return json(next ? this.next : this.first)
      const response = await reply(signal)
      if (response.type === 'error')
        throw new DOMException('Aborted', 'AbortError')
      return response
    } finally {
      release()
    }
  }
}

// Vitest runs in Node. This null-rendering root needs an event target but no DOM renderer mocks.
const serverEnvironment = environmentManager.isServer()
const wasOnline = onlineManager.isOnline()
let dispose: (() => void) | undefined
beforeEach(() => {
  vi.useFakeTimers()
  environmentManager.setIsServer(() => false)
  onlineManager.setOnline(true)
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  vi.stubGlobal(
    'window',
    Object.assign(new EventTarget(), { HTMLIFrameElement: class {} })
  )
  vi.stubGlobal(
    'document',
    Object.assign(new EventTarget(), {
      nodeType: 9,
      visibilityState: 'visible',
      activeElement: null,
      defaultView: window,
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

async function waitForRequest(ready: () => boolean, limit = 20_000) {
  for (let ms = 0; !ready() && ms < limit; ms += 200) await tick(200)
  expect(ready(), 'expected fetch within backoff budget').toBe(true)
}

async function flood(api: Backend, start: number) {
  // Independent transport chunks so a parser cannot reduce the entire replay to one id.
  await tick(0, () => {
    for (let i = 1; i <= 12_000; i++) {
      api.client.push(log(start + i - 1, row('hot', 20, i < 12_000, i)))
    }
  })
}

async function mount(options: Options = {}) {
  const api = new Backend(options)
  vi.stubGlobal('fetch', api.fetch)
  const qc = new QueryClient({
    defaultOptions: {
      queries: {
        retry: false,
        staleTime: Infinity,
        gcTime: Infinity,
        refetchOnReconnect: false,
      },
    },
  })
  const root = createRoot(
    Object.assign(new EventTarget(), {
      nodeType: 1,
      tagName: 'DIV',
      nodeName: 'DIV',
      ownerDocument: document,
    }) as unknown as HTMLDivElement
  )
  let live!: ReturnType<typeof useLiveUsageLogs>
  let next!: () => void
  let refresh!: () => void
  function Host() {
    const scrollRef = useRef<HTMLDivElement>(null)
    const query = useInfiniteQuery({
      queryKey: key,
      initialPageParam: null as Cursor | null,
      queryFn: async ({ pageParam, signal }): Promise<Page> => {
        const qs = new URLSearchParams({ limit: '50' })
        if (pageParam) {
          qs.set('cursor_id', pageParam.id)
          qs.set('cursor_created_at', pageParam.createdAt)
        }
        const response = await fetch(`${path}?${qs}`, { signal })
        if (!response.ok) throw Error(`list HTTP ${response.status}`)
        return (await response.json()).data
      },
      getNextPageParam: (last: Page) => last.nextCursor ?? undefined,
      refetchInterval: options.poll
        ? (state) =>
            !live?.liveActive &&
            state.state.fetchStatus === 'idle' &&
            (state.state.data?.pages.length ?? 0) <= 1
              ? 5000
              : false
        : false,
    })
    const settings = {
      filters,
      queryKey: key,
      enabled: options.enabled ?? true,
      scrollRef,
      snapshotReady: !!query.data,
      isFetching: query.isFetching,
      detailOpen: false,
      maxBufferedRows: options.maxBufferedRows ?? 300,
      burstThreshold: options.burstThreshold ?? 40,
      snapshotTimeoutMs: options.snapshotTimeoutMs ?? 30_000,
    }
    const result = useLiveUsageLogs(settings satisfies UseLiveUsageLogsOptions)
    useLayoutEffect(() => {
      live = result
      next = () => {
        void query.fetchNextPage()
      }
      refresh = () => {
        void query.refetch()
      }
    })
    return null
  }
  let mounted = true
  const unmount = () => {
    if (mounted) act(() => root.unmount())
    mounted = false
  }
  dispose = () => {
    unmount()
    qc.clear()
  }
  await act(async () => {
    root.render(
      <QueryClientProvider client={qc}>
        <Host />
      </QueryClientProvider>
    )
  })
  await tick(10)
  await tick(50)
  expect(api.firstCalls.length, 'initial GET').toBeGreaterThan(0)
  if (options.enabled !== false)
    expect(api.cursors, 'initial subscription').toEqual([null])
  const data = () => qc.getQueryData<InfiniteData<Page, Cursor | null>>(key)
  const rows = () => data()?.pages.flatMap((p) => p.logs) ?? []
  const pages = () =>
    data()?.pages.map((p) => p.logs.map((r) => r.requestId)) ?? []
  return {
    api,
    rows,
    pages,
    unmount,
    send: (text: string, ms = 400) => tick(ms, () => api.client.push(text)),
    disconnect: (ms = 1500) => tick(ms, () => api.client.close()),
    pause: (paused: boolean) => tick(0, () => live.setPaused(paused)),
    next: () => tick(5, next),
    refresh: () => tick(5, refresh),
    retry: () => tick(5, live.paginationError ? next : refresh),
    retryPagination: () =>
      tick(5, () => {
        if (live.paginationError) next()
      }),
    flush: (ms = 50) => tick(ms, () => live.flush()),
    clickCount: (count: number) =>
      tick(50, () => {
        // Only a visible button with the requested label can be clicked.
        if (live.pendingCount === count) live.flush()
      }),
    single: () =>
      tick(10, () => {
        qc.setQueryData<InfiniteData<Page, Cursor | null>>(
          key,
          (old) =>
            old && {
              pages: old.pages.slice(0, 1),
              pageParams: old.pageParams.slice(0, 1),
            }
        )
      }),
  }
}

describe('#4669 v2', () => {
  it('§1/9 P1-1: connected precedes snapshot and current-generation frames survive it', async () => {
    const h = await mount({ manualConnect: true })
    expect(h.api.firstCalls).toHaveLength(1)
    const finish = h.api.hold()
    await h.send(': connected\n\n' + log(1, row('during', 10)))
    expect(h.api.firstCalls).toHaveLength(2)
    expect(h.pages()).toEqual([['base']])
    await tick(500, () =>
      finish(page([row('new', 5), row('flight', 2, true), base]))
    )
    expect(h.pages()).toEqual([['flight', 'during', 'new', 'base']])
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, 'ul-a:1'])
  })

  it('§1 P1-1: first visible handshake partitions the time-ordered native page before any event', async () => {
    const h = await mount({
      first: page([row('new', 3), row('older-live', 2, true), base]),
    })
    expect(h.pages()).toEqual([['older-live', 'new', 'base']])
  })

  it('§1/9 P1-5e: upsert by request_id across changed row ids and reject late in-flight frames', async () => {
    const h = await mount()
    await h.send(log(1, row('x', 2, true)))
    expect(h.rows().map((r) => r.inFlight)).toEqual([true, false])
    await h.send(log(2, row('x', 3)) + log(3, row('x', 2, true)))
    await h.send(log(4, row('x', 2, true)))
    expect(h.pages()).toEqual([['x', 'base']])
    expect(h.rows()[0]).toMatchObject({ id: 'log_x', inFlight: false })
  })

  it('§9: a terminal snapshot wins over an older in-flight frame buffered during handshake', async () => {
    const h = await mount({ manualConnect: true })
    const finish = h.api.hold()
    await h.send(': connected\n\n' + log(1, row('x', 1, true)))
    await tick(500, () => finish(page([row('x', 2), base])))
    expect(h.pages()).toEqual([['x', 'base']])
    expect(h.rows()[0].inFlight).toBe(false)
  })

  it('§7 P2-3: reconnect after the last applied id, including a late update to the same request', async () => {
    const h = await mount()
    await h.send(log(9, row('x')))
    await h.send(log(10, row('x', 1, false, 10)))
    expect(h.rows()[0].outputTokens).toBe(10)
    const count = h.api.lists.length
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, 'ul-a:10'])
    expect(h.api.lists).toHaveLength(count)
  })

  it('§7: receipt while paused cannot advance after beyond the last cache write', async () => {
    const h = await mount()
    await h.send(log(1, row('committed')))
    await h.pause(true)
    await h.send(log(2, row('unapplied', 2)))
    await h.disconnect()
    expect(h.pages()).toEqual([['committed', 'base']])
    expect(h.api.cursors).toEqual([null, 'ul-a:1'])
  })

  it('§3/7 P1-2: cursorless reconnect discards a paused row and its pending cursor', async () => {
    const h = await mount()
    await h.pause(true)
    await h.send(log(1, row('ghost', 1, true)))
    h.api.first = page([row('replacement')])
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, null])
    await h.send(log(1, row('current', 5), 'ul-b'))
    await h.pause(false)
    await tick(1000)
    expect(h.pages()).toEqual([['current', 'replacement']])
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, null, 'ul-b:1'])
  })

  it('§7 P1-5: 12000 single-key updates leave one terminal row and the final reconnect id', async () => {
    const h = await mount()
    await h.pause(true)
    await flood(h.api, 1)
    expect(h.pages()).toEqual([['base']])
    await h.pause(false)
    await tick(1200)
    expect(h.pages()).toEqual([['hot', 'base']])
    expect(h.rows()[0]).toMatchObject({ inFlight: false, outputTokens: 12_000 })
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, 'ul-a:12000'])
  })

  it('§9 #4671 P1-5: log_remove deletes only its in-flight request', async () => {
    const h = await mount()
    await h.send(log(1, row('keep', 1, true)) + log(2, row('muted', 2, true)))
    expect(h.pages()).toEqual([['muted', 'keep', 'base']])
    await h.send(remove(3, 'muted'))
    expect(h.pages()).toEqual([['keep', 'base']])
  })

  it('§7/9: a standalone log_remove advances the resume cursor', async () => {
    const h = await mount()
    await h.send(log(1, row('muted', 1, true)))
    await h.send(remove(2, 'muted'))
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, 'ul-a:2'])
  })

  it('§9: coalesced log, log_remove and another log retain wire order', async () => {
    const h = await mount()
    await h.send(
      log(1, row('hidden', 1, true)) +
        remove(2, 'hidden') +
        log(3, row('visible', 3))
    )
    expect(h.pages()).toEqual([['visible', 'base']])
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, 'ul-a:3'])
  })

  it('§9: a log_remove during handshake also removes its row from the delayed snapshot', async () => {
    const h = await mount({ manualConnect: true })
    const finish = h.api.hold()
    const hidden = row('hidden', 2, true)
    await h.send(': connected\n\n' + log(1, hidden))
    await h.send(remove(2, 'hidden'))
    await tick(500, () => finish(page([hidden, row('fresh')])))
    expect(h.pages()).toEqual([['fresh']])
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, 'ul-a:2'])
  })

  it('§2/4: fetchNextPage freezes the first page and drops events on successful append', async () => {
    const h = await mount()
    const finish = h.api.hold('next')
    await h.next()
    expect(h.api.nextCalls).toHaveLength(1)
    await h.send(log(1, row('ignored')))
    expect(h.pages()).toEqual([['base']])
    await tick(10, () => finish(page([history])))
    await tick(1500)
    expect(h.pages()).toEqual([['base'], ['history']])
  })

  it('§1/4 P1-5d: neither new logs nor updates to page two modify idle multi-page data', async () => {
    const h = await mount()
    await h.next()
    expect(h.pages()).toEqual([['base'], ['history']])
    await h.send(log(1, row('history', -10, false, 9)) + log(2, row('new')))
    expect(h.pages()).toEqual([['base'], ['history']])
    expect(h.rows()[1].outputTokens).toBe(1)
  })

  it('§2/4 P1-5a: log_remove leaves both pages frozen until recovery', async () => {
    const h = await mount({ first: page([row('hidden', 2, true), base], true) })
    h.api.next = page([row('hidden', 2, true), history])
    await h.next()
    await h.send(remove(1, 'hidden'))
    expect(h.pages()).toEqual([
      ['hidden', 'base'],
      ['hidden', 'history'],
    ])
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, null])
    expect(h.pages()).toEqual([
      ['hidden', 'base'],
      ['hidden', 'history'],
    ])
  })

  it('§2/3 P1-2c: clicking two counted logs replaces every page and forgets the old cursor', async () => {
    const h = await mount()
    await h.send(log(1, row('seed')))
    h.api.next = page([row('ghost', -1, true), history])
    await h.next()
    expect(h.pages()).toEqual([
      ['seed', 'base'],
      ['ghost', 'history'],
    ])
    await h.send(log(2, row('old-a')))
    await h.send(log(3, row('old-b')))
    h.api.first = page([row('authoritative')])
    const count = h.api.firstCalls.length
    await h.clickCount(2)
    await tick(2000)
    expect(h.api.firstCalls.length).toBeGreaterThan(count)
    expect(h.api.nextCalls).toHaveLength(1)
    expect(h.api.cursors).toEqual([null, null])
    expect(h.pages()).toEqual([['authoritative']])
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, null, null])
  })

  it('§2/3: counts span fetching and idle pages, and only the new generation may resume', async () => {
    const h = await mount()
    const finish = h.api.hold('next')
    await h.next()
    await h.send(log(1, row('during')))
    await tick(10, () => finish(page([history])))
    await h.send(log(2, row('after', 2)))
    h.api.first = page([row('from-get')])
    await h.clickCount(2)
    await tick(1500)
    expect(h.api.cursors).toEqual([null, null])
    expect(h.pages()).toEqual([['from-get']])
    await h.send(log(1, row('current', 3), 'ul-b'))
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, null, 'ul-b:1'])
    expect(h.pages()).toEqual([['current', 'from-get']])
  })

  it('§2/4/5: 301 events on two pages must not start overflow recovery or change either page', async () => {
    const h = await mount()
    await h.next()
    expect(h.pages()).toEqual([['base'], ['history']])
    const before = h.api.calls
    await h.send(wave(1), 5)
    await tick(3000)
    expect(h.api.calls).toBe(before)
    expect(h.pages()).toEqual([['base'], ['history']])
  })

  it('§3/7: a failed next page returns to one idle page and triggers cursorless recovery', async () => {
    const h = await mount()
    await h.send(log(1, row('acknowledged')))
    h.api.first = page([row('recovered')], true)
    h.api.nextReplies.push(async () =>
      Response.json({ ok: false }, { status: 500 })
    )
    await h.next()
    await tick(2000)
    expect(h.api.nextCalls).toHaveLength(1)
    expect(h.api.cursors).toEqual([null, null])
    expect(h.pages()).toEqual([['recovered']])
  })

  it('§3/4: returning to one page triggers a new handshake even without a button click', async () => {
    const h = await mount()
    await h.next()
    expect(h.pages()).toEqual([['base'], ['history']])
    await h.send(log(1, row('old')))
    h.api.first = page([row('fresh')])
    const before = h.api.firstCalls.length
    await h.single()
    await tick(2000)
    expect(h.api.cursors).toEqual([null, null])
    expect(h.api.firstCalls.length).toBeGreaterThan(before)
    expect(h.pages()).toEqual([['fresh']])
    await h.send(log(1, row('new', 2), 'ul-b'))
    expect(h.pages()).toEqual([['new', 'fresh']])
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, null, 'ul-b:1'])
  })

  it('§1/2/3: a non-pagination refetch also freezes SSE and cannot drain old rows at idle', async () => {
    const h = await mount()
    const finish = h.api.hold()
    await h.refresh()
    await h.send(log(1, row('ignored', 10)))
    expect(h.pages()).toEqual([['base']])
    h.api.first = page([row('latest')])
    await tick(10, () => finish(page([row('older')])))
    await tick(2000)
    expect(h.pages()).toEqual([['latest']])
    expect(h.api.cursors).toEqual([null, null])
  })

  it('§2/7 P1-6: offline paused fetch never acknowledges an unapplied event', async () => {
    const h = await mount()
    await h.send(log(1, row('seed')))
    const finish = h.api.hold('next')
    onlineManager.setOnline(false)
    await h.next()
    await h.send(log(2, row('paused')))
    expect(h.api.nextCalls).toHaveLength(0)
    expect(h.pages()).toEqual([['seed', 'base']])
    await h.disconnect()
    await tick(1500, () => onlineManager.setOnline(true))
    expect(h.api.nextCalls).toHaveLength(1)
    expect(h.api.streams).toHaveLength(2)
    expect([null, 'ul-a:1']).toContain(h.api.cursors[1])
    await tick(5, () => finish(page([history])))
  })

  it('§2/4 P1-6: paused → fetching → idle with two pages never merges queued logs', async () => {
    const h = await mount()
    const finish = h.api.hold('next')
    onlineManager.setOnline(false)
    await h.next()
    await h.send(log(1, row('offline')))
    expect(h.api.nextCalls).toHaveLength(0)
    expect(h.pages()).toEqual([['base']])
    await tick(5, () => onlineManager.setOnline(true))
    expect(h.api.nextCalls).toHaveLength(1)
    await h.send(log(2, row('fetching', 2)))
    expect(h.pages()).toEqual([['base']])
    await tick(5, () => finish(page([history])))
    await tick(1200)
    expect(h.pages()).toEqual([['base'], ['history']])
  })

  it('§2/3 P1-7: a burst interrupted by pagination cannot leak through its cooldown', async () => {
    const h = await mount({ burstThreshold: 2 })
    await h.send(wave(1, 3), 50)
    expect.soft(h.pages()).toEqual([['base']])
    const finish = h.api.hold('next')
    await h.next()
    await tick(1500)
    await tick(10, () => finish(page([history])))
    await tick(1500)
    expect(h.pages()).toEqual([['base'], ['history']])
    h.api.first = page([row('fresh')])
    await h.single()
    await tick(1500)
    await h.send(log(1, row('after', 5), 'ul-b'))
    expect(h.pages()).toEqual([['after', 'fresh']])
  })

  it('§3/6 P1-7: a superseded snapshot completing mid-pagination cannot poison recovery', async () => {
    const h = await mount({ manualConnect: true })
    const old = h.api.hold('first', true)
    await h.send(': connected\n\n')
    const finish = h.api.hold('next')
    await h.next()
    await h.send(wave(1, 46))
    await tick(100, () => old(page([row('obsolete', 9, true)])))
    await tick(5, () => finish(page([history])))
    await tick(1500)
    expect(h.pages()).toEqual([['base'], ['history']])
    h.api.first = page([row('fresh')])
    await h.single()
    await tick(1500)
    expect(h.pages()).toEqual([['fresh']])
  })

  it('§3/9 P1-2d: empty scan-limited first page clears obsolete in-flight rows', async () => {
    const h = await mount({ first: page([row('stale', 1, true), base], true) })
    await h.next()
    h.api.first = page([], true)
    await h.single()
    await tick(2000)
    expect(h.pages()).toEqual([[]])
    expect(h.api.cursors).toEqual([null, null])
  })

  it('P2-2a/b: retry after a failed first-page refresh fetches page one even with a next cursor', async () => {
    const h = await mount({ enabled: false })
    h.api.firstReplies.push(async () =>
      Response.json({ ok: false }, { status: 500 })
    )
    await h.refresh()
    expect(h.pages()).toEqual([['base']])
    h.api.first = page([row('retried')])
    await h.retry()
    expect(h.api.nextCalls).toHaveLength(0)
    expect(h.api.firstCalls).toHaveLength(3)
    expect(h.pages()).toEqual([['retried']])
  })

  it('P2-2: failed fetchNextPage can retry the same cursor after live traffic', async () => {
    const h = await mount()
    h.api.next = page([history], true)
    h.api.nextReplies.push(async () =>
      Response.json({ ok: false }, { status: 500 })
    )
    await h.next()
    expect(h.api.nextCalls).toHaveLength(1)
    await tick(1500)
    await h.send(log(1, row('current')))
    await h.retryPagination()
    expect(
      h.api.nextCalls.map((call) => call.url.searchParams.get('cursor_id'))
    ).toEqual([base.id, base.id])
    expect(h.pages()).toEqual([['current', 'base'], ['history']])
    h.api.next = page([row('third', -20)])
    await h.retryPagination()
    expect(h.api.nextCalls).toHaveLength(2)
  })

  it('§9/7: HTTP 409 clears in-flight state before refetch, then subscribes cursorless', async () => {
    const h = await mount()
    await h.send(log(1, row('ghost', 1, true)))
    expect(h.rows()[0].inFlight).toBe(true)
    const finish = h.api.hold()
    const before = h.api.firstCalls.length
    h.api.status = 409
    await h.disconnect(0)
    await waitForRequest(() => h.api.streams.length >= 2)
    h.api.status = 200
    expect(h.api.cursors[1]).toBe('ul-a:1')
    expect(h.rows().filter((r) => r.inFlight)).toEqual([])
    h.api.first = page([row('recovered')])
    await tick(50, () => finish(h.api.first))
    await tick(2500)
    expect(h.api.firstCalls.length).toBeGreaterThan(before)
    expect(h.api.cursors).toEqual([null, 'ul-a:1', null])
    expect(h.pages()).toEqual([['recovered']])
  })

  it('§9/7: stream gap + EOF clears in-flight state and discards the same-chunk prefix', async () => {
    const h = await mount()
    await h.send(log(1, row('ghost', 1, true)))
    expect(h.rows()[0].inFlight).toBe(true)
    const finish = h.api.hold()
    const before = h.api.firstCalls.length
    await tick(10, () => {
      h.api.client.push(log(2, row('lost-prefix')) + gap)
      h.api.client.close()
    })
    expect(
      h.rows().filter((r) => r.inFlight || r.requestId === 'lost-prefix')
    ).toEqual([])
    h.api.first = page([row('recovered')])
    await tick(10, () => finish(h.api.first))
    await tick(2500)
    expect(h.api.firstCalls.length).toBeGreaterThan(before)
    expect(h.api.cursors).toEqual([null, null])
    expect(h.pages()).toEqual([['recovered']])
  })

  it('§6/9 P1-2a: a pending pre-gap snapshot cannot resurrect a removed in-flight row', async () => {
    const h = await mount({ manualConnect: true })
    const old = h.api.hold('first', true)
    await h.send(': connected\n\n')
    h.api.first = page([row('good')])
    await tick(10, () => {
      h.api.client.push(gap)
      h.api.client.close()
    })
    await tick(100, () => old(page([row('ghost', 1, true)])))
    expect(h.rows().map((r) => r.requestId)).not.toContain('ghost')
    expect(h.api.firstCalls[1].signal?.aborted).toBe(true)
    await tick(2000)
    expect(h.pages()).toEqual([['good']])
  })

  it('§3/6 P1-2b: obsolete snapshot resolving before the new snapshot cannot write even transiently', async () => {
    const h = await mount({ manualConnect: true })
    const old = h.api.hold('first', true)
    await h.send(': connected\n\n')
    const current = h.api.hold()
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, null])
    expect(h.api.firstCalls).toHaveLength(3)
    await tick(100, () => old(page([row('ghost', 1, true)])))
    expect(h.rows().map((r) => r.requestId)).not.toContain('ghost')
    await tick(100, () => current(page([row('current')])))
    expect(h.pages()).toEqual([['current']])
  })

  it('§6 P1-4a: snapshotTimeoutMs aborts stalled GET despite pings and retries successfully', async () => {
    const h = await mount({ manualConnect: true, snapshotTimeoutMs: 800 })
    h.api.hold()
    await h.send(': connected\n\n', 100)
    const stalled = h.api.firstCalls[1]
    h.api.first = page([row('retried')])
    for (let i = 0; i < 4; i++) await h.send(': ping\n\n', 200)
    expect(stalled.signal?.aborted).toBe(true)
    await waitForRequest(() => h.api.firstCalls.length > 2)
    await tick(500)
    expect(h.pages()).toEqual([['retried']])
    expect(h.api.firstCalls.length).toBeLessThanOrEqual(4)
  })

  it('§6 P1-4b: opening a new cursorless generation aborts the previous snapshot', async () => {
    const h = await mount({ manualConnect: true })
    h.api.hold()
    await h.send(': connected\n\n')
    const old = h.api.firstCalls[1]
    h.api.first = page([row('new')])
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, null])
    expect(old.signal?.aborted).toBe(true)
    expect(h.pages()).toEqual([['new']])
  })

  it('§6/8 P1-4c: eight disconnects allow one outstanding snapshot and unmount releases the last', async () => {
    const h = await mount({ manualConnect: true })
    for (let i = 0; i < 9; i++) h.api.hold()
    await h.send(': connected\n\n', 5)
    for (let i = 0; i < 8; i++) {
      await h.disconnect(0)
      await waitForRequest(() => h.api.firstCalls.length >= i + 3)
    }
    h.unmount()
    expect(h.api.peak).toBe(1)
    expect(
      h.api.firstCalls.slice(1).every((call) => call.signal?.aborted)
    ).toBe(true)
    expect(h.api.active.size).toBe(0)
  })

  it('§5 P1-3: exactly maxBufferedRows fit, the next distinct row forces one fresh handshake', async () => {
    const h = await mount({
      maxBufferedRows: 3,
      burstThreshold: 3,
      manualConnect: true,
    })
    const old = h.api.hold('first', true)
    await h.send(': connected\n\n' + wave(1, 3))
    expect(h.api.cursors).toEqual([null])
    expect(h.api.firstCalls).toHaveLength(2)
    h.api.first = page([row('authoritative')])
    await h.send(log(4, row('fourth')), 5)
    await tick(2500)
    await tick(100, () => old(page([row('obsolete')])))
    expect(h.api.cursors).toEqual([null, null])
    expect(h.api.firstCalls).toHaveLength(3)
    expect(h.api.firstCalls[1].signal?.aborted).toBe(true)
    expect(h.pages()).toEqual([['authoritative']])
  })

  it('§5/7 P1-3: active 301-row replay forces one cursorless resubscription and fresh GET', async () => {
    const h = await mount({ maxBufferedRows: 300 })
    await h.send(log(1, row('seed')))
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, 'ul-a:1'])
    h.api.first = page([row('fresh')])
    const before = h.api.firstCalls.length
    await h.send(wave(2), 5)
    await tick(3000)
    expect(h.api.cursors).toEqual([null, 'ul-a:1', null])
    expect(h.api.firstCalls).toHaveLength(before + 1)
    expect(h.pages()).toEqual([['fresh']])
    await h.disconnect()
    expect(h.api.cursors[3]).toBeNull()
  })

  it('§5/6 P1-4: sustained handshake overflow backs off, stays single-flight and converges', async () => {
    const h = await mount({ manualConnect: true })
    const late = Array.from({ length: 4 }, () => h.api.hold('first', true))
    await h.send(': connected\n\n', 5)
    h.api.first = page([row('latest')])
    const delays: number[] = []
    for (let i = 0; i < 4; i++) {
      const sent = Date.now()
      await h.send(wave(i * 301 + 1), 5)
      await waitForRequest(() => h.api.firstCalls.length >= i + 3)
      expect(h.api.peak).toBe(1)
      delays.push(h.api.firstCalls[i + 2].at - sent)
    }
    await tick(500, () =>
      late.forEach((finish) => finish(page([row('obsolete')])))
    )
    expect(h.api.peak).toBe(1)
    expect(h.api.firstCalls).toHaveLength(6)
    expect(h.api.cursors).toEqual([null, null, null, null, null])
    expect(Math.min(...delays.slice(1))).toBeGreaterThan(0)
    expect(h.pages()).toEqual([['latest']])
  })

  it('§8 P2-1: unmount before scheduled frame prevents cache writes and further fetches', async () => {
    const h = await mount()
    await h.send(log(1, row('queued')), 0)
    expect(h.pages()).toEqual([['base']])
    const before = h.api.calls
    h.unmount()
    await tick(90_000)
    expect(h.pages()).toEqual([['base']])
    expect(h.api.calls).toBe(before)
    expect(h.api.streams[0].signal?.aborted).toBe(true)
  })

  it('§8 P2-1: unmount cancels a pending button flush and reconnect timer', async () => {
    const h = await mount()
    await h.pause(true)
    await h.send(log(1, row('queued')))
    await h.disconnect(0)
    const before = h.api.calls
    await h.flush(0)
    h.unmount()
    await tick(90_000)
    expect(h.pages()).toEqual([['base']])
    expect(h.api.calls).toBe(before)
  })

  it('§6/8: unmount aborts a held snapshot, ignores a late response and stops retries', async () => {
    const h = await mount({ manualConnect: true, snapshotTimeoutMs: 1000 })
    const late = h.api.hold('first', true)
    await h.send(': connected\n\n')
    const before = h.api.calls
    h.unmount()
    await tick(90_000, () => late(page([row('ghost')])))
    expect(h.pages()).toEqual([['base']])
    expect(h.api.calls).toBe(before)
    expect(h.api.firstCalls[1].signal?.aborted).toBe(true)
  })

  it('§10: healthy SSE suppresses five-second list polling for a full minute', async () => {
    const h = await mount({ poll: true })
    await h.send(log(1, row('healthy')))
    expect(h.pages()).toEqual([['healthy', 'base']])
    const count = h.api.firstCalls.length
    for (let i = 0; i < 4; i++) await h.send(': ping\n\n', 15_000)
    expect(h.api.lists).toHaveLength(count)
    expect(h.api.streams).toHaveLength(1)
  })

  it('§9/10: 404 restores periodic GET and backed-off probes, then successful SSE stops polling', async () => {
    const h = await mount({ poll: true, streamStatus: 404 })
    h.api.first = page([row('polled')])
    await tick(16_000)
    expect(h.api.firstCalls.length).toBeGreaterThanOrEqual(3)
    expect(h.pages()).toEqual([['polled']])
    const probes = h.api.streams.map((call) => call.at)
    expect(probes.length).toBeGreaterThanOrEqual(3)
    expect(probes.length).toBeLessThanOrEqual(7)
    expect(probes[2] - probes[1]).toBeGreaterThan(probes[1] - probes[0])
    h.api.status = 200
    h.api.first = page([row('healthy')])
    await waitForRequest(() => h.api.streams.length > probes.length)
    await tick(500)
    expect(h.pages()).toEqual([['healthy']])
    const count = h.api.firstCalls.length
    await h.send(': ping\n\n', 15_000)
    expect(h.api.lists).toHaveLength(count)
  })

  it('§1–9 stress: 301 replay, sustained overflow, offline pagination, 12000 updates and log_remove converge', async () => {
    const h = await mount({ maxBufferedRows: 300, burstThreshold: 40 })
    const api = h.api
    const seed = row('seed', 2)
    await h.send(log(1, seed))
    await h.disconnect()
    expect(api.cursors).toEqual([null, 'ul-a:1'])

    // Ephemeral flights in each overflow wave disappear from the server before
    // the next snapshot. A surviving committed row anchors each replacement.
    const survivor = row('survivor', 3)
    api.first = page([survivor, seed, base], true)
    const delayed = Array.from({ length: 3 }, () => api.hold('first', true))
    await h.send(wave(2), 5)
    await waitForRequest(() => api.firstCalls.length >= 3)
    for (let i = 0; i < delayed.length; i++) {
      const requests = api.firstCalls.length
      await h.send(wave(303 + i * 301), 5)
      await tick(50, () =>
        delayed[i](page([row(`expired-${i}`, 1, true), base], true))
      )
      await waitForRequest(() => api.firstCalls.length > requests)
    }
    await tick(1500)
    expect(api.firstCalls.length).toBeLessThanOrEqual(8)
    expect.soft(api.peak).toBe(1)
    expect.soft(h.pages()).toEqual([['survivor', 'seed', 'base']])

    const offline = row('offline', 4)
    const invisible = row('hidden', 5, true)
    onlineManager.setOnline(false)
    await h.next()
    await h.send(
      log(1206, offline) + log(1207, invisible) + remove(1208, 'hidden')
    )
    expect(api.nextCalls).toHaveLength(0)
    await tick(20, () => onlineManager.setOnline(true))
    await tick(1000)
    expect(api.nextCalls).toHaveLength(1)
    expect.soft(h.pages()).toEqual([['survivor', 'seed', 'base'], ['history']])

    // No cache injection of backend truth. Returning to one page retains only
    // the existing head; recovery must obtain the offline row from the server.
    api.first = page([offline, survivor, seed, base], true)
    const before = api.firstCalls.length
    await h.single()
    await tick(3000)
    expect.soft(api.firstCalls.length).toBeGreaterThan(before)
    expect
      .soft(api.cursors.slice(2).every((cursor) => cursor === null))
      .toBe(true)
    await h.send(log(1209, row('muted', 12, true)))
    await flood(api, 1210)
    await tick(1500)
    const last = row('last', 21)
    api.first = page(
      [last, row('hot', 20, false, 12_000), ...api.first.logs],
      true
    )
    await h.send(remove(13210, 'muted') + log(13211, last))
    const truth = api.first.logs
    const result = h.rows()
    expect
      .soft(new Set(result.map((r) => r.requestId)).size)
      .toBe(result.length)
    const project = (r: UsageLogRow) => [
      r.requestId,
      r.id,
      r.inFlight,
      r.outputTokens,
    ]
    expect.soft(result.map(project)).toEqual(truth.map(project))
    await h.disconnect()
    expect.soft(api.cursors[api.cursors.length - 1]).toBe('ul-a:13211')
    expect(api.calls).toBeLessThanOrEqual(22)
  }, 15_000)
})
