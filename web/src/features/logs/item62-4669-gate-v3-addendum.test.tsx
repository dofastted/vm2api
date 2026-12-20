/**
 * #4669 gate v3 addendum — 17 cases, independent of the immutable v2 file.
 * Place at web/src/features/logs/item62-4669-gate-v3-addendum.test.tsx
 * From web/ run ./node_modules/.bin/vitest run src/features/logs/item62-4669-gate-v3-addendum.test.tsx
 *
 * Public hook contract in addition to v2:
 * - Option allowTrim?: boolean (default true) applies to single-page live writes.
 * - The table and this host can share the result action
 *   retryLogs({ refetch, fetchNextPage }): void. Without it the host reproduces
 *   the Round-4 table's hasNextPage fallback, including its wrong-page retry.
 * - Badge resume uses the existing setPaused(false). Count buttons use flush().
 * - No headerTimeoutMs option needed. The existing 40s no-byte watchdog must
 *   cover pending response headers too. All timings use virtual milliseconds.
 *
 * Real React parent/child, QueryClient, useInfiniteQuery and global fetch mock.
 * Like v2 this models user actions at the hook boundary. It does not mount the
 * production table. Only cache rows and HTTP requests/abort signals are asserted.
 */
import { act, useEffect, useLayoutEffect, useRef, useState } from 'react'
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
import { USAGE_LOGS_BATCH_QUERY_KEY } from './queries'
import { useLiveUsageLogs } from './use-live-usage-logs'

const path = '/api/panel/usage-logs'
const filters = {}
const key = [...USAGE_LOGS_BATCH_QUERY_KEY, filters] as const
const gap = 'event: snapshot_required\ndata: {"code":"snapshot_required"}\n\n'
const base = row('base', 0)
const history = row('history', -10)
type Cursor = { id: string; createdAt: string }
type Page = { logs: UsageLogRow[]; hasMore: boolean; nextCursor: Cursor | null }
type RetryActions = { refetch: () => void; fetchNextPage: () => void }
type Live = ReturnType<typeof useLiveUsageLogs> & {
  retryLogs?: (actions: RetryActions) => void
}
type Options = {
  allowTrim?: boolean
  burstThreshold?: number
  snapshotTimeoutMs?: number
  pollMs?: number
  enabled?: boolean
  manualConnect?: boolean
}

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

function log(seq: number, value: UsageLogRow, epoch = 'ul-a') {
  return `id: ${epoch}:${seq}\nevent: log\ndata: ${JSON.stringify(value)}\n\n`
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
    ping() {
      if (!closed) controller.enqueue(new TextEncoder().encode(': ping\n\n'))
    },
    push(text: string) {
      controller.enqueue(new TextEncoder().encode(text))
    },
  }
}

type Call = { url: URL; signal?: AbortSignal; at: number }
type Reply = (signal?: AbortSignal) => Promise<Response>
const json = (data: Page) => Response.json({ ok: true, data })
const failed = () => Response.json({ ok: false }, { status: 500 })

// Late delivery is deliberate. Resolving or rejecting this Promise after abort
// models work already queued in the transport when the generation changed.
function deferredResponse() {
  let resolve!: (value: Response) => void
  let reject!: (error: Error) => void
  const promise = new Promise<Response>((ok, fail) => {
    resolve = ok
    reject = fail
  })
  return { reply: () => promise, resolve, reject }
}

function waitForAbort(signal?: AbortSignal): Promise<Response> {
  return new Promise((_, reject) => {
    const abort = () => reject(new DOMException('Aborted', 'AbortError'))
    if (signal?.aborted) abort()
    else signal?.addEventListener('abort', abort, { once: true })
  })
}

class Backend {
  first = page([base], true)
  next = page([history])
  status = 200
  slowFirstMs = 0
  stallNextHeaders = false
  streams: Call[] = []
  lists: Call[] = []
  clients: ReturnType<typeof streamBody>[] = []
  firstReplies: Reply[] = []
  nextReplies: Reply[] = []
  constructor(private options: Options) {}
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
  fetch = async (input: RequestInfo | URL, init?: RequestInit) => {
    const request = input instanceof Request ? input : undefined
    const url = new URL(request?.url ?? String(input), 'http://localhost')
    const signal = init?.signal ?? request?.signal
    const call = { url, signal, at: Date.now() }
    if ((init?.method ?? request?.method ?? 'GET') !== 'GET')
      throw Error(`Expected GET ${url}`)
    if (url.pathname === `${path}/stream`) {
      this.streams.push(call)
      if (this.stallNextHeaders) {
        this.stallNextHeaders = false
        return waitForAbort(signal)
      }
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
    if (reply) return reply(signal)
    if (!next && this.slowFirstMs) {
      await new Promise<void>((resolve, reject) => {
        const timer = setTimeout(resolve, this.slowFirstMs)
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
    return json(next ? this.next : this.first)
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

async function mount(options: Options = {}) {
  const api = new Backend(options)
  vi.stubGlobal('fetch', api.fetch)
  const qc = new QueryClient({
    defaultOptions: {
      queries: {
        retry: false,
        staleTime: 30_000,
        gcTime: Infinity,
        refetchOnWindowFocus: false,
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
  let live!: Live
  let next!: () => void
  let refresh!: () => void
  let retry!: () => void

  // As in index.tsx the parent owns SSE. The child owns the query and receives
  // the current render's polling guard, even when no query data has changed.
  function Table({
    active,
    ready,
    fetching,
  }: {
    active: boolean
    ready: (value: boolean) => void
    fetching: (value: boolean) => void
  }) {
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
      getNextPageParam: (last) => last.nextCursor ?? undefined,
      refetchInterval: (q) => {
        if (active || q.state.fetchStatus !== 'idle') return false
        if ((q.state.data?.pages.length ?? 0) > 1) return false
        return options.pollMs ?? false
      },
      refetchIntervalInBackground: false,
    })
    const available = Boolean(query.data && !query.isPlaceholderData)
    const busy = query.fetchStatus !== 'idle'
    useEffect(() => ready(available), [ready, available])
    useEffect(() => fetching(busy), [fetching, busy])
    useLayoutEffect(() => {
      next = () => {
        void query.fetchNextPage()
      }
      refresh = () => {
        void query.refetch()
      }
      retry = () => {
        if (!query.error && !live.paginationError) return
        if (live.retryLogs) {
          live.retryLogs({ refetch: refresh, fetchNextPage: next })
          return
        }
        // Mirror the existing populated table's Retry button. Choosing by
        // live.paginationError here would silently fix the defect in the test.
        if (query.hasNextPage) next()
        else refresh()
      }
    })
    return null
  }

  function Host() {
    const scrollRef = useRef<HTMLDivElement>(null)
    const [snapshotReady, setReady] = useState(false)
    const [isFetching, setFetching] = useState(false)
    const settings = {
      filters,
      queryKey: key,
      enabled: options.enabled ?? true,
      scrollRef,
      snapshotReady,
      isFetching,
      detailOpen: false,
      maxBufferedRows: 300,
      burstThreshold: options.burstThreshold ?? 40,
      snapshotTimeoutMs: options.snapshotTimeoutMs ?? 30_000,
      allowTrim: options.allowTrim,
    }
    const result = useLiveUsageLogs(settings)
    useLayoutEffect(() => {
      live = result
    })
    return (
      <Table
        active={result.liveActive}
        ready={setReady}
        fetching={setFetching}
      />
    )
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
  return {
    api,
    pages: () => data()?.pages.map((p) => p.logs.map((r) => r.requestId)) ?? [],
    send: (text: string, ms = 400) => tick(ms, () => api.client.push(text)),
    disconnect: () => tick(1500, () => api.client.close()),
    next: () => tick(10, next),
    refresh: () => tick(10, refresh),
    retry: () => tick(10, retry),
    clickCount: (count: number) =>
      tick(50, () => {
        if (live.pendingCount === count) live.flush()
      }),
    clickResume: () =>
      tick(50, () => {
        if (live.status === 'paused') live.setPaused(false)
      }),
    // A subsequent user action is gated on the count disappearing. Its GET
    // gives us an observable check without asserting the hook's internal state.
    refreshAfterDismissal: () =>
      tick(10, () => {
        if (live.pendingCount === 0) refresh()
      }),
  }
}

type Harness = Awaited<ReturnType<typeof mount>>

async function expectRecovered(h: Harness, previousGets: number) {
  await tick(2000)
  expect(
    h.api.firstCalls.length,
    'explicit recovery needs a fresh GET'
  ).toBeGreaterThan(previousGets)
  expect(h.pages()).toEqual([['from-get', 'base']])
  const afterRecovery = h.api.firstCalls.length
  await h.refreshAfterDismissal()
  expect(
    h.api.firstCalls.length,
    'the old count must disappear after recovery'
  ).toBeGreaterThan(afterRecovery)
}

describe('#4669 v3 addendum', () => {
  it.each(['idle', 'fetching', 'paused'] as const)(
    'P1-1: click one counted log during %s pagination, replace all pages and clear the count',
    async (phase) => {
      const h = await mount()
      await h.send(log(1, row('committed')))
      const pending = deferredResponse()
      if (phase !== 'idle') h.api.nextReplies.push(pending.reply)
      if (phase === 'paused') onlineManager.setOnline(false)
      await h.next()
      await h.send(log(2, row('counted', 2)))
      const frozen = [['committed', 'base']]
      if (phase === 'idle') frozen.push(['history'])
      expect(h.pages()).toEqual(frozen)
      expect(h.api.nextCalls).toHaveLength(phase === 'paused' ? 0 : 1)
      const before = h.api.firstCalls.length
      h.api.first = page([row('from-get', 3), base], true)
      await h.clickCount(1)
      if (phase === 'paused') {
        expect.soft(h.api.cursors, 'still offline').toEqual([null])
        expect.soft(h.api.firstCalls).toHaveLength(before)
        await tick(50, () => onlineManager.setOnline(true))
      }
      if (phase !== 'idle') {
        // Cancelling the old forward request also returns TanStack to idle.
        // An outstanding, uncancelled forward request must finish first.
        const forward = h.api.nextCalls[0]
        if (forward && !forward.signal?.aborted) {
          expect
            .soft(h.api.cursors, 'still fetching the next page')
            .toEqual([null])
          expect.soft(h.api.firstCalls).toHaveLength(before)
        }
        await tick(50, () => pending.resolve(json(page([history]))))
      }
      await tick(500)
      expect
        .soft(h.api.cursors, 'one fresh generation without after')
        .toEqual([null, null])
      await expectRecovered(h, before)
    }
  )

  it('P1-1: a click in fallback polling reloads page one even while SSE probes return 404', async () => {
    const h = await mount({ pollMs: 5000 })
    await h.next()
    await h.send(log(1, row('counted')))
    h.api.status = 404
    await h.disconnect()
    expect(h.api.streams).toHaveLength(2)
    expect(h.pages()).toEqual([['base'], ['history']])
    h.api.first = page([row('from-get', 2), base], true)
    const before = h.api.firstCalls.length
    await h.clickCount(1)
    await expectRecovered(h, before)
  })

  it.each([5000, 3000])(
    'P1-2: a 6.5s handshake suppresses %ims polling for 90s',
    async (pollMs) => {
      const h = await mount({ pollMs, manualConnect: true })
      h.api.first = page([row('snapshot'), base])
      h.api.slowFirstMs = 6500
      await h.send(': connected\n\n' + log(1, row('buffered', 3)), 5)
      const start = Date.now()
      // Keep all first-page requests slow, including any accidental poll. A
      // healthy stream pings every 15s and 6.5s is below the 30s snapshot timeout.
      // Bound: one initial subscription and zero resubscriptions in 90s.
      for (let second = 1; second <= 90; second++) {
        const until = start + second * 1000
        await tick(until - Date.now() - 1, () => {
          if (second % 15 === 0) h.api.client.ping()
        })
        if (second === 6)
          expect
            .soft(h.api.firstCalls, 'no poll while snapshot pending')
            .toHaveLength(2)
      }
      expect.soft(h.api.streams.map((c) => c.at - start)).toHaveLength(1)
      expect.soft(h.api.firstCalls.map((c) => c.at - start)).toHaveLength(2)
      expect.soft(h.api.firstCalls[1].signal?.aborted).toBe(false)
      expect(h.pages()).toEqual([['buffered', 'snapshot', 'base']])
    }
  )

  it.each(['resolve', 'reject'] as const)(
    'P1-3: a late %s from the previous generation cannot cancel the new deadline',
    async (outcome) => {
      const h = await mount({ manualConnect: true, snapshotTimeoutMs: 2500 })
      const old = deferredResponse()
      h.api.firstReplies.push(old.reply, waitForAbort)
      await h.send(': connected\n\n', 5)
      await h.disconnect()
      expect(h.api.cursors).toEqual([null, null])
      expect(h.api.firstCalls).toHaveLength(3)
      expect(h.api.firstCalls[1].signal?.aborted).toBe(true)
      const stalled = h.api.firstCalls[2]
      expect(stalled.signal?.aborted).toBe(false)
      await tick(5, () => {
        if (outcome === 'resolve') old.resolve(json(page([row('obsolete')])))
        else old.reject(new TypeError('late network failure'))
      })
      expect(h.pages()).toEqual([['base']])
      h.api.first = page([row('retried')])
      await tick(2600)
      expect
        .soft(stalled.signal?.aborted, 'the second snapshot still times out')
        .toBe(true)
      await tick(5000)
      expect.soft(h.api.firstCalls.length).toBeGreaterThan(3)
      expect(h.pages()).toEqual([['retried']])
    }
  )

  it.each(['headers', 'body'] as const)(
    'P1-3: retry a snapshot stalled at %s despite a healthy SSE stream',
    async (stage) => {
      const h = await mount({ manualConnect: true, snapshotTimeoutMs: 800 })
      const slowBody: Reply = async (signal) => {
        const body = new ReadableStream<Uint8Array>({
          start(controller) {
            controller.enqueue(new TextEncoder().encode('{"ok":true,"data":'))
            signal?.addEventListener(
              'abort',
              () => {
                controller.error(new DOMException('Aborted', 'AbortError'))
              },
              { once: true }
            )
          },
        })
        return new Response(body, {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        })
      }
      h.api.firstReplies.push(stage === 'body' ? slowBody : waitForAbort)
      await h.send(': connected\n\n', 100)
      const stalled = h.api.firstCalls[1]
      expect(stalled.signal?.aborted).toBe(false)
      h.api.first = page([row('retried')])
      await tick(800)
      expect(stalled.signal?.aborted).toBe(true)
      await tick(5000)
      expect.soft(h.api.firstCalls.length).toBeGreaterThan(2)
      expect(h.pages()).toEqual([['retried']])
    }
  )

  it.each(['first', 'next'] as const)(
    'P2-1: Retry targets the failed %s page with a next cursor available',
    async (target) => {
      const h = await mount({ enabled: false })
      if (target === 'first') {
        h.api.firstReplies.push(async () => failed())
        await h.refresh()
      } else {
        h.api.nextReplies.push(async () => failed())
        await h.next()
      }
      expect(h.pages()).toEqual([['base']])
      expect(h.api.lists).toHaveLength(2)
      h.api.first = page([row('fresh')])
      await h.retry()
      const cursor = target === 'first' ? null : base.id
      expect
        .soft(h.api.lists.map((c) => c.url.searchParams.get('cursor_id')))
        .toEqual([null, cursor, cursor])
      expect(h.pages()).toEqual(
        target === 'first' ? [['fresh']] : [['base'], ['history']]
      )
    }
  )

  it('P2-2: snapshot_required on two pages preserves the counted action until clicked', async () => {
    const h = await mount()
    await h.next()
    await h.send(log(1, row('counted')))
    const before = h.api.firstCalls.length
    await tick(10, () => {
      h.api.client.push(gap)
      h.api.client.close()
    })
    await tick(2000)
    expect(h.pages()).toEqual([['base'], ['history']])
    expect(h.api.firstCalls).toHaveLength(before)
    h.api.first = page([row('from-get'), base])
    await h.clickCount(1)
    await expectRecovered(h, before)
  })

  it('P2-3: the paused badge resumes a multi-page list even with zero counted logs', async () => {
    const h = await mount()
    await h.next()
    expect(h.pages()).toEqual([['base'], ['history']])
    const before = h.api.firstCalls.length
    h.api.first = page([row('from-get'), base])
    await h.clickResume()
    await tick(2000)
    expect.soft(h.api.cursors).toEqual([null, null])
    expect.soft(h.api.firstCalls.length).toBeGreaterThan(before)
    expect(h.pages()).toEqual([['from-get', 'base']])
  })

  it('P2-4: the no-byte watchdog covers hanging SSE headers and retries the last applied cursor', async () => {
    const h = await mount()
    await h.send(log(1, row('committed')))
    h.api.stallNextHeaders = true
    await h.disconnect()
    expect(h.api.cursors).toEqual([null, 'ul-a:1'])
    const hung = h.api.streams[1]
    // 40s from fetch start, then up to 2.4s jittered backoff + scheduling slack.
    // No response headers or bytes are delivered until the following attempt.
    await tick(45_000)
    expect.soft(hung.signal?.aborted).toBe(true)
    expect(h.api.cursors).toEqual([null, 'ul-a:1', 'ul-a:1'])
    expect(h.api.streams[2].at - hung.at).toBeLessThanOrEqual(45_000)
    await h.send(log(2, row('resumed', 2)))
    expect(h.pages()).toEqual([['resumed', 'committed', 'base']])
  })

  it.each([true, false])(
    'P2-5: single-page allowTrim=%s with 501 distinct settled rows',
    async (allowTrim) => {
      const h = await mount({ allowTrim, burstThreshold: 300 })
      // Two batches below the 300-key buffer limit isolate the 500-row cache cap.
      const incoming = Array.from({ length: 500 }, (_, i) =>
        row(`new-${i + 1}`, i + 1)
      )
      for (const offset of [0, 250]) {
        const chunk = incoming
          .slice(offset, offset + 250)
          .map((r, i) => log(offset + i + 1, r))
          .join('')
        await h.send(chunk, 500)
      }
      const expected = incoming.reverse().map((r) => r.requestId)
      if (!allowTrim) expected.push(base.requestId)
      expect(h.api.cursors).toEqual([null])
      expect(h.api.firstCalls).toHaveLength(2)
      expect(h.pages()[0]).toHaveLength(expected.length)
      expect(h.pages()).toEqual([expected])
    }
  )
})
