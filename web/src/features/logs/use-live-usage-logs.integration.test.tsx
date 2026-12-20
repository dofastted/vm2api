import {
  InfiniteQueryObserver,
  QueryClient,
  onlineManager,
  type InfiniteData,
} from '@tanstack/react-query'
import type {
  UsageLogCursor,
  UsageLogRow,
  UsageLogsBatchResult,
} from '@/types/panel-usage-logs'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { MAX_PAUSED_BUFFER, HIDDEN_DISCONNECT_MS } from './live-merge'
import { startUsageLogsStream, type LiveLogsStatus } from './live-stream'
import {
  USAGE_LOGS_BATCH_QUERY_KEY,
  fetchUsageLogsPage,
  mergeFirstUsageLogsPage,
  usageLogsBatchQueryOptions,
} from './queries'
import {
  useLiveUsageLogs,
  type UseLiveUsageLogsOptions,
  type UseLiveUsageLogsResult,
} from './use-live-usage-logs'

const harnessState = vi.hoisted(() => ({
  states: [] as unknown[],
  refs: [] as Array<{ current: unknown }>,
  memos: [] as Array<{ deps?: readonly unknown[]; value: unknown }>,
  effects: [] as Array<{
    deps?: readonly unknown[]
    cleanup?: () => void
    fn: () => void | (() => void)
  }>,
  pendingEffects: [] as Array<() => void>,
  stateCursor: 0,
  refCursor: 0,
  memoCursor: 0,
  effectCursor: 0,
  queryClient: null as unknown as QueryClient,
  onRerender: null as null | (() => void),
}))

function depsChanged(prev?: readonly unknown[], next?: readonly unknown[]) {
  if (!prev || !next) return true
  if (prev.length !== next.length) return true
  for (let i = 0; i < prev.length; i++) {
    if (!Object.is(prev[i], next[i])) return true
  }
  return false
}

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      const idx = harnessState.stateCursor++
      if (idx >= harnessState.states.length) {
        harnessState.states[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      const setState = (next: unknown) => {
        const prev = harnessState.states[idx]
        const resolved =
          typeof next === 'function'
            ? (next as (p: unknown) => unknown)(prev)
            : next
        if (!Object.is(prev, resolved)) {
          harnessState.states[idx] = resolved
          harnessState.onRerender?.()
        }
      }
      return [harnessState.states[idx], setState]
    },
    useRef: (initial: unknown) => {
      const idx = harnessState.refCursor++
      if (idx >= harnessState.refs.length) {
        harnessState.refs[idx] = { current: initial }
      }
      return harnessState.refs[idx]
    },
    useCallback: (fn: unknown, deps?: readonly unknown[]) => {
      const idx = harnessState.memoCursor++
      const prev = harnessState.memos[idx]
      if (!prev || depsChanged(prev.deps, deps)) {
        harnessState.memos[idx] = { deps, value: fn }
      }
      return harnessState.memos[idx].value
    },
    useMemo: (factory: () => unknown, deps?: readonly unknown[]) => {
      const idx = harnessState.memoCursor++
      const prev = harnessState.memos[idx]
      if (!prev || depsChanged(prev.deps, deps)) {
        harnessState.memos[idx] = { deps, value: factory() }
      }
      return harnessState.memos[idx].value
    },
    useEffect: (fn: () => void | (() => void), deps?: readonly unknown[]) => {
      const idx = harnessState.effectCursor++
      const prev = harnessState.effects[idx]
      if (!prev || depsChanged(prev.deps, deps)) {
        harnessState.pendingEffects.push(() => {
          prev?.cleanup?.()
          const cleanup = fn()
          harnessState.effects[idx] = {
            deps,
            fn,
            cleanup: typeof cleanup === 'function' ? cleanup : undefined,
          }
        })
      }
    },
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQueryClient: () => harnessState.queryClient,
  }
})

vi.mock('@/lib/session', () => ({
  hasSession: () => true,
  apiBase: () => '',
  sessionToken: () => 'tok',
  expirePanelSession: () => {},
}))

type FakeListener = (event?: unknown) => void

function createFakeScrollEl() {
  const listeners = new Map<string, Set<FakeListener>>()
  let _scrollTop = 0
  const node = {
    get scrollTop() {
      return _scrollTop
    },
    set scrollTop(v: number) {
      _scrollTop = v
    },
    addEventListener(type: string, cb: FakeListener) {
      let set = listeners.get(type)
      if (!set) {
        set = new Set()
        listeners.set(type, set)
      }
      set.add(cb)
    },
    removeEventListener(type: string, cb: FakeListener) {
      listeners.get(type)?.delete(cb)
    },
    dispatch(type: string, event: unknown = {}) {
      for (const cb of listeners.get(type) ?? []) cb(event)
    },
    contains(target: unknown) {
      return target === node
    },
  }
  return node as unknown as HTMLDivElement & typeof node
}

function createFakeDoc() {
  const listeners = new Map<string, Set<FakeListener>>()
  return {
    visibilityState: 'visible' as DocumentVisibilityState,
    addEventListener(type: string, cb: FakeListener) {
      let set = listeners.get(type)
      if (!set) {
        set = new Set()
        listeners.set(type, set)
      }
      set.add(cb)
    },
    removeEventListener(type: string, cb: FakeListener) {
      listeners.get(type)?.delete(cb)
    },
    dispatch(type: string, event: unknown = {}) {
      for (const cb of listeners.get(type) ?? []) cb(event)
    },
  }
}

function makeRow(
  id: string,
  createdAt = '2026-12-19T10:00:10.000Z',
  overrides: Partial<UsageLogRow> = {}
): UsageLogRow {
  return {
    id,
    requestId: `req_${id}`,
    createdAt,
    userId: 'u-1',
    userName: 'alice',
    keyId: 'k-1',
    keyName: 'key-1',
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
    inputTokens: 100,
    outputTokens: 50,
    cacheCreationInputTokens: 0,
    cacheReadInputTokens: 0,
    cacheCreation5mInputTokens: 0,
    cacheCreation1hInputTokens: 0,
    cacheTtlApplied: null,
    totalTokens: 150,
    costUsd: 0.01,
    actualCostUsd: 0.01,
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
    clientIp: '127.0.0.1',
    apiKeyPresented: null,
    specialSettings: [],
    providerChain: [],
    ...overrides,
  }
}

function makeSseFrame(id: string, row: UsageLogRow): string {
  return `id: ${id}\nevent: log\ndata: ${JSON.stringify(row)}\n\n`
}

function createControllableSseStream() {
  const encoder = new TextEncoder()
  let controller: ReadableStreamDefaultController<Uint8Array> | null = null
  let closed = false
  const stream = new ReadableStream<Uint8Array>({
    start(ctrl) {
      controller = ctrl
    },
    cancel() {
      closed = true
    },
  })
  return {
    stream,
    push(text: string) {
      if (closed) return
      controller?.enqueue(encoder.encode(text))
    },
    close() {
      if (closed) return
      closed = true
      try {
        controller?.close()
      } catch {
        // already closed
      }
    },
  }
}

function mountHook(initialOpts: UseLiveUsageLogsOptions) {
  let opts = initialOpts
  let result!: UseLiveUsageLogsResult
  let rendering = false
  let needsRerender = false

  const render = () => {
    if (rendering) {
      needsRerender = true
      return
    }
    rendering = true
    try {
      do {
        needsRerender = false
        harnessState.stateCursor = 0
        harnessState.refCursor = 0
        harnessState.memoCursor = 0
        harnessState.effectCursor = 0
        // eslint-disable-next-line react-hooks/rules-of-hooks
        result = useLiveUsageLogs(opts)
        const toRun = harnessState.pendingEffects.splice(0)
        for (const run of toRun) run()
      } while (needsRerender)
    } finally {
      rendering = false
    }
  }

  harnessState.onRerender = render
  render()

  return {
    get current() {
      return result
    },
    rerender(next: Partial<UseLiveUsageLogsOptions>) {
      opts = { ...opts, ...next }
      render()
    },
    unmount() {
      for (const eff of harnessState.effects) {
        eff?.cleanup?.()
      }
      harnessState.onRerender = null
    },
  }
}

async function flushMicrotasks(turns = 12) {
  for (let i = 0; i < turns; i++) {
    await Promise.resolve()
  }
}

let fakeDoc: ReturnType<typeof createFakeDoc>
let nextRafId = 1
const rafMap = new Map<number, FrameRequestCallback>()
let cancelledRafIds: number[] = []
let activeQueryClients: QueryClient[] = []

function flushRaf() {
  const entries = [...rafMap.entries()]
  rafMap.clear()
  for (const [, cb] of entries) {
    cb(performance.now())
  }
}

function createRealQueryClient() {
  const qc = new QueryClient({
    defaultOptions: {
      queries: {
        retry: false,
        gcTime: Infinity,
      },
    },
  })
  qc.mount()
  activeQueryClients.push(qc)
  harnessState.queryClient = qc
  return qc
}

const QUERY_KEY = [...USAGE_LOGS_BATCH_QUERY_KEY, {}] as const

beforeEach(() => {
  vi.useFakeTimers()
  onlineManager.setOnline(true)
  harnessState.states = []
  harnessState.refs = []
  harnessState.memos = []
  harnessState.effects = []
  harnessState.pendingEffects = []
  harnessState.onRerender = null
  nextRafId = 1
  rafMap.clear()
  cancelledRafIds = []
  activeQueryClients = []
  fakeDoc = createFakeDoc()

  vi.stubGlobal('document', fakeDoc)
  vi.stubGlobal('window', {
    getSelection: () => null,
    setTimeout: globalThis.setTimeout.bind(globalThis),
    clearTimeout: globalThis.clearTimeout.bind(globalThis),
  })
  vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) => {
    const id = nextRafId++
    rafMap.set(id, cb)
    return id
  })
  vi.stubGlobal('cancelAnimationFrame', (id: number) => {
    cancelledRafIds.push(id)
    rafMap.delete(id)
  })
})

afterEach(() => {
  for (const eff of harnessState.effects) {
    eff?.cleanup?.()
  }
  harnessState.onRerender = null
  for (const qc of activeQueryClients) {
    qc.unmount()
    qc.clear()
  }
  onlineManager.setOnline(true)
  vi.unstubAllGlobals()
  vi.useRealTimers()
})

describe('useLiveUsageLogs real QueryClient + simulated stream (Round-2)', () => {
  it('P1-1: partitions time-first snapshot on page 0 when merging first page and SSE events', async () => {
    const settledT10 = makeRow('log_10', '2026-12-19T10:00:10.000Z', {
      inFlight: false,
    })
    const inFlightT08 = makeRow('live_08', '2026-12-19T10:00:08.000Z', {
      statusCode: null,
      inFlight: true,
      _live: { phase: 'streaming' },
    })
    const settledT05 = makeRow('log_05', '2026-12-19T10:00:05.000Z', {
      inFlight: false,
    })
    const merged = mergeFirstUsageLogsPage(undefined, {
      logs: [settledT10, inFlightT08, settledT05],
      nextCursor: { createdAt: settledT05.createdAt, id: settledT05.id },
      hasMore: true,
    })
    expect(merged.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_live_08',
      'req_log_10',
      'req_log_05',
    ])
  })

  it('P1-2: cursorless re-handshake bumps generation, drops prior in-flight rows and prevents stale ACK cursor', async () => {
    const qc = createRealQueryClient()
    const baseRow = makeRow('log_base', '2026-12-19T10:00:00.000Z')
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      QUERY_KEY,
      {
        pages: [{ logs: [baseRow], nextCursor: null, hasMore: false }],
        pageParams: [null],
      }
    )

    const paths: string[] = []
    const streams: ReturnType<typeof createControllableSseStream>[] = []
    const fetcher = vi.fn(async (path: string) => {
      paths.push(path)
      const s = createControllableSseStream()
      streams.push(s)
      return new Response(s.stream, { status: 200 })
    })

    let snapSeq = 0
    const fetchSnapshot = vi.fn(async () => {
      snapSeq++
      if (snapSeq === 1) {
        return {
          logs: [baseRow],
          nextCursor: null,
          hasMore: false,
        }
      }
      // Snapshot 2: ghost in-flight has already vanished on server
      return {
        logs: [makeRow('log_snap2', '2026-12-19T10:00:05.000Z'), baseRow],
        nextCursor: null,
        hasMore: false,
      }
    })

    const el = createFakeScrollEl()
    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: QUERY_KEY,
      scrollRef: { current: el },
      detailOpen: false,
      fetchSnapshot,
      startStream: (opts) =>
        startUsageLogsStream({ ...opts, fetcher, random: () => 0.5 }),
    })

    // Connection 1 connects and finishes handshake 1
    await flushMicrotasks()
    streams[0].push(': connected\n\n')
    await flushMicrotasks()
    flushRaf()
    expect(hook.current.status).toBe('live')

    // User pauses; connection 1 delivers an in-flight row with cursor 1:1 (buffered, NOT ACKed)
    hook.current.setPaused(true)
    const ghostInFlight = makeRow('live_ghost', '2026-12-19T10:00:04.000Z', {
      statusCode: null,
      inFlight: true,
      _live: { phase: 'streaming' },
    })
    streams[0].push(makeSseFrame('1:1', ghostInFlight))
    await flushMicrotasks()

    // Connection 1 drops before 1:1 is ACKed -> reconnects WITHOUT after=
    streams[0].close()
    await flushMicrotasks()
    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()

    expect(paths).toHaveLength(2)
    expect(paths[1]).not.toContain('after=')

    // Connection 2 connects cursorless -> triggers new-generation handshake
    streams[1].push(': connected\n\n')
    const conn2Row = makeRow('log_conn2', '2026-12-19T10:00:10.000Z')
    streams[1].push(makeSseFrame('2:1', conn2Row))
    await flushMicrotasks()

    // Unpause and flush -> ghostInFlight must NOT resurrect; cache must only have gen-2 rows
    hook.current.setPaused(false)
    await vi.advanceTimersByTimeAsync(300)
    flushRaf()

    const cachedIds =
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(QUERY_KEY)
        ?.pages[0].logs.map((r) => r.requestId) ?? []
    expect(cachedIds).not.toContain('req_live_ghost')
    expect(cachedIds).toEqual([
      'req_log_conn2',
      'req_log_snap2',
      'req_log_base',
    ])

    // Next reconnect must resume from 2:1 (NEVER stale 1:1)
    streams[1].close()
    await flushMicrotasks()
    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()
    expect(paths[2]).toContain('after=2%3A1')

    hook.unmount()
  })

  it('P1-3: clears cursor and schedules single-flight throttled cursorless re-handshake on 301-row replay overflow', async () => {
    const qc = createRealQueryClient()
    const baseRow = makeRow('log_base', '2026-12-19T10:00:00.000Z')
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      QUERY_KEY,
      {
        pages: [{ logs: [baseRow], nextCursor: null, hasMore: false }],
        pageParams: [null],
      }
    )

    const paths: string[] = []
    const streams: ReturnType<typeof createControllableSseStream>[] = []
    const fetcher = vi.fn(async (path: string) => {
      paths.push(path)
      const s = createControllableSseStream()
      streams.push(s)
      return new Response(s.stream, { status: 200 })
    })

    let snapCall = 0
    const fetchSnapshot = vi.fn(async () => {
      snapCall++
      return {
        logs: [
          makeRow(
            `log_snap_${snapCall}`,
            new Date(Date.UTC(2026, 11, 19, 10, snapCall, 0)).toISOString()
          ),
          baseRow,
        ],
        nextCursor: null,
        hasMore: false,
      }
    })

    const el = createFakeScrollEl()
    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: QUERY_KEY,
      scrollRef: { current: el },
      detailOpen: false,
      fetchSnapshot,
      startStream: (opts) =>
        startUsageLogsStream({ ...opts, fetcher, random: () => 0.5 }),
    })

    // 1. Initial connect -> commit cursor 1:1
    await flushMicrotasks()
    streams[0].push(': connected\n\n')
    await flushMicrotasks()
    flushRaf()

    const row1 = makeRow('log_1', '2026-12-19T10:00:10.000Z')
    streams[0].push(makeSseFrame('1:1', row1))
    await flushMicrotasks()
    flushRaf()
    expect(
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(QUERY_KEY)
        ?.pages[0].logs.map((r) => r.requestId)
    ).toContain('req_log_1')

    // 2. Drop -> reconnects with after=1:1 -> server replays 301 rows!
    streams[0].close()
    await flushMicrotasks()
    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()
    expect(paths[1]).toContain('after=1%3A1')

    streams[1].push(': connected\n\n')
    const replayChunk = Array.from({ length: MAX_PAUSED_BUFFER + 1 }, (_, i) =>
      makeSseFrame(
        `1:${i + 2}`,
        makeRow(
          `replay_${i}`,
          new Date(Date.UTC(2026, 11, 19, 10, 5, i)).toISOString()
        )
      )
    ).join('')
    streams[1].push(replayChunk)
    await flushMicrotasks()

    // 3. Overflow must actively clear cursor and trigger a single-flight cursorless re-handshake
    await vi.advanceTimersByTimeAsync(1500)
    await flushMicrotasks()

    expect(paths.length).toBeGreaterThanOrEqual(3)
    expect(paths[2]).not.toContain('after=')
    // Single-flight: should NOT spam extra connections while re-handshaking
    expect(paths.length).toBe(3)

    // 4. Cursorless connection completes handshake and receives fresh live row
    streams[2].push(': connected\n\n')
    const postRow = makeRow('log_post_overflow', '2026-12-19T10:30:00.000Z')
    streams[2].push(makeSseFrame('1:500', postRow))
    await flushMicrotasks()
    await vi.advanceTimersByTimeAsync(300)
    flushRaf()

    expect(hook.current.status).toBe('live')
    expect(hook.current.stale).toBe(false)
    const ids =
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(QUERY_KEY)
        ?.pages[0].logs.map((r) => r.requestId) ?? []
    expect(ids).toContain('req_log_post_overflow')
    expect(ids).toContain('req_log_snap_2')

    hook.unmount()
  })

  it('P1-5: compacts per-key ACKs so 12,000 updates to one key retain only the latest cursor', async () => {
    const qc = createRealQueryClient()
    const baseRow = makeRow('log_base', '2026-12-19T10:00:00.000Z')
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      QUERY_KEY,
      {
        pages: [{ logs: [baseRow], nextCursor: null, hasMore: false }],
        pageParams: [null],
      }
    )

    let capturedOnRows!: (
      rows: UsageLogRow[],
      nextCursor?: string,
      ack?: () => void
    ) => void
    const startStream = vi.fn((opts) => {
      capturedOnRows = opts.onRows
      opts.onStatus('live')
      return () => {}
    })

    const el = createFakeScrollEl()
    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: QUERY_KEY,
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
    })

    hook.current.setPaused(true)

    let totalAckCalls = 0
    let lastAckedCursor = ''
    for (let i = 1; i <= 12_000; i++) {
      const cursor = `1:${i}`
      capturedOnRows(
        [
          makeRow('hot_1', '2026-12-19T10:00:10.000Z', {
            requestId: 'req_hot',
            statusCode: null,
            inFlight: true,
            outputTokens: i,
            _live: { phase: 'streaming' },
          }),
        ],
        cursor,
        () => {
          totalAckCalls++
          lastAckedCursor = cursor
        }
      )
    }

    hook.current.flush()
    flushRaf()

    // Compacted: only 1 ACK invoked (the latest cursor 1:12000), NOT 12,000
    expect(totalAckCalls).toBe(1)
    expect(lastAckedCursor).toBe('1:12000')
    const hotRow = qc
      .getQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
        QUERY_KEY
      )
      ?.pages[0].logs.find((r) => r.requestId === 'req_hot')
    expect(hotRow?.outputTokens).toBe(12_000)

    hook.unmount()
  })

  it('P2-1: cancels scheduled flush rAF on unmount and does not write to query cache after unmount', () => {
    const qc = createRealQueryClient()
    const baseRow = makeRow('log_base', '2026-12-19T10:00:00.000Z')
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      QUERY_KEY,
      {
        pages: [{ logs: [baseRow], nextCursor: null, hasMore: false }],
        pageParams: [null],
      }
    )

    let capturedOnRows!: (
      rows: UsageLogRow[],
      nextCursor?: string,
      ack?: () => void
    ) => void
    const startStream = vi.fn((opts) => {
      capturedOnRows = opts.onRows
      opts.onStatus('live')
      return () => {}
    })

    const el = createFakeScrollEl()
    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: QUERY_KEY,
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
    })

    hook.current.setPaused(true)
    capturedOnRows(
      [makeRow('log_after_unmount', '2026-12-19T10:00:10.000Z')],
      '1:1',
      vi.fn()
    )

    const setQueryDataSpy = vi.spyOn(qc, 'setQueryData')
    hook.current.flush()
    expect(rafMap.size).toBeGreaterThan(0)

    // Unmount before rAF executes -> must cancel scheduled rAF and never write cache
    hook.unmount()
    expect(cancelledRafIds.length).toBeGreaterThan(0)
    expect(rafMap.size).toBe(0)

    flushRaf()
    expect(setQueryDataSpy).not.toHaveBeenCalled()
    expect(
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(QUERY_KEY)
        ?.pages[0].logs.map((r) => r.requestId)
    ).toEqual(['req_log_base'])
  })

  it('P2-2: preserves pagination error separately when SSE writes rows after fetchNextPage fails, then clears on successful retry', async () => {
    const qc = createRealQueryClient()
    const page1Row = makeRow('log_p1', '2026-12-19T10:00:10.000Z')
    const page2Row = makeRow('log_p2', '2026-12-19T10:00:05.000Z')

    let page2Attempt = 0
    const observer = new InfiniteQueryObserver<
      UsageLogsBatchResult,
      Error,
      InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>,
      readonly unknown[],
      UsageLogCursor | null
    >(qc, {
      queryKey: QUERY_KEY,
      initialPageParam: null,
      getNextPageParam: (last) =>
        last.hasMore && last.nextCursor ? last.nextCursor : undefined,
      queryFn: ({ pageParam }) => {
        if (!pageParam) {
          return Promise.resolve({
            logs: [page1Row],
            nextCursor: { createdAt: page1Row.createdAt, id: page1Row.id },
            hasMore: true,
          })
        }
        page2Attempt++
        if (page2Attempt === 1) {
          return Promise.reject(new Error('page 2 backend 500'))
        }
        return Promise.resolve({
          logs: [page2Row],
          nextCursor: null,
          hasMore: false,
        })
      },
    })
    const unsubObserver = observer.subscribe(() => {})
    await flushMicrotasks()

    let capturedOnRows!: (
      rows: UsageLogRow[],
      nextCursor?: string,
      ack?: () => void
    ) => void
    const startStream = vi.fn((opts) => {
      capturedOnRows = opts.onRows
      opts.onStatus('live')
      return () => {}
    })

    const el = createFakeScrollEl()
    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: QUERY_KEY,
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
    })

    // Trigger page 2 fetch that fails
    await observer.fetchNextPage()
    await flushMicrotasks()
    expect(qc.getQueryState(QUERY_KEY)?.error?.message).toBe(
      'page 2 backend 500'
    )

    // SSE row arrives and commits via setQueryData (TanStack clears query.state.error)
    const sseRow = makeRow('log_sse_keep', '2026-12-19T10:00:20.000Z')
    capturedOnRows([sseRow], '7:1', vi.fn())
    flushRaf()

    // SSE row is kept in cache AND paginationError is separately preserved!
    expect(
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(QUERY_KEY)
        ?.pages[0].logs.map((r) => r.requestId)
    ).toEqual(['req_log_sse_keep', 'req_log_p1'])
    expect(hook.current.paginationError?.message).toBe('page 2 backend 500')

    // Retry fetchNextPage succeeds -> paginationError clears and both SSE row & page 2 exist
    await observer.fetchNextPage()
    await flushMicrotasks()
    expect(hook.current.paginationError).toBeNull()
    const finalData =
      qc.getQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(QUERY_KEY)
    expect(finalData?.pages).toHaveLength(2)
    expect(finalData?.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_log_sse_keep',
      'req_log_p1',
    ])
    expect(finalData?.pages[1].logs.map((r) => r.requestId)).toEqual([
      'req_log_p2',
    ])

    unsubObserver()
    hook.unmount()
  })

  it('Round-7 P2-1: long tab hide (>30s) preserves applied cursor and discards old uncommitted buffer on return', async () => {
    const qc = createRealQueryClient()
    const baseRow = makeRow('log_base', '2026-12-19T10:00:00.000Z')
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      QUERY_KEY,
      {
        pages: [{ logs: [baseRow], nextCursor: null, hasMore: false }],
        pageParams: [null],
      }
    )

    const paths: string[] = []
    const streams: ReturnType<typeof createControllableSseStream>[] = []
    const fetcher = vi.fn(async (path: string) => {
      paths.push(path)
      const s = createControllableSseStream()
      streams.push(s)
      return new Response(s.stream, { status: 200 })
    })
    const fetchSnapshot = vi.fn(async () => ({
      logs: [baseRow],
      nextCursor: null,
      hasMore: false,
    }))

    const el = createFakeScrollEl()
    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: QUERY_KEY,
      scrollRef: { current: el },
      detailOpen: false,
      fetchSnapshot,
      startStream: (opts) =>
        startUsageLogsStream({ ...opts, fetcher, random: () => 0.5 }),
    })

    // 1. Initial connect & commit cursor 1:1
    await flushMicrotasks()
    streams[0].push(': connected\n\n')
    await flushMicrotasks()
    streams[0].push(
      makeSseFrame('1:1', makeRow('log_applied', '2026-12-19T10:00:05.000Z'))
    )
    await flushMicrotasks()
    flushRaf()
    expect(
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(QUERY_KEY)
        ?.pages[0].logs.map((r) => r.requestId)
    ).toEqual(['req_log_applied', 'req_log_base'])

    // 2. Hide tab; receive an uncommitted frame 1:2 before 30s disconnect
    fakeDoc.visibilityState = 'hidden'
    fakeDoc.dispatch('visibilitychange')
    streams[0].push(
      makeSseFrame(
        '1:2',
        makeRow('log_uncommitted_old', '2026-12-19T10:00:10.000Z')
      )
    )
    await flushMicrotasks()
    flushRaf()
    expect(
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(QUERY_KEY)
        ?.pages[0].logs.map((r) => r.requestId)
    ).toEqual(['req_log_applied', 'req_log_base'])

    // 3. Advance 31s (> HIDDEN_DISCONNECT_MS) so SSE disconnects
    await vi.advanceTimersByTimeAsync(HIDDEN_DISCONNECT_MS + 1000)
    await flushMicrotasks()

    // 4. Return to visible: old uncommitted buffer must NOT flush early, and
    // reconnect MUST preserve applied cursor 1:1 (not cleared, not 1:2)
    fakeDoc.visibilityState = 'visible'
    fakeDoc.dispatch('visibilitychange')
    await flushMicrotasks()
    flushRaf()

    expect(
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(QUERY_KEY)
        ?.pages[0].logs.map((r) => r.requestId)
    ).toEqual(['req_log_applied', 'req_log_base'])
    expect(paths).toHaveLength(2)
    expect(paths[1]).toContain('after=1%3A1')

    // 5. Server replays from 1:1 cleanly
    streams[1].push(': connected\n\n')
    streams[1].push(
      makeSseFrame('1:2', makeRow('log_replayed', '2026-12-19T10:00:12.000Z'))
    )
    await flushMicrotasks()
    await vi.advanceTimersByTimeAsync(300)
    flushRaf()
    expect(
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(QUERY_KEY)
        ?.pages[0].logs.map((r) => r.requestId)
    ).toEqual(['req_log_replayed', 'req_log_applied', 'req_log_base'])

    hook.unmount()
  })

  it('Round-7 P2-2: suppresses stale refetchOnMount and refetchOnReconnect when stream is active', () => {
    const qc = createRealQueryClient()
    const baseRow = makeRow('log_base', '2026-12-19T10:00:00.000Z')
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      QUERY_KEY,
      {
        pages: [{ logs: [baseRow], nextCursor: null, hasMore: false }],
        pageParams: [null],
      }
    )
    const populatedQuery = qc.getQueryCache().find({ queryKey: QUERY_KEY })!
    const emptyQuery = {
      state: { data: undefined },
    } as unknown as typeof populatedQuery
    const evalRefetch = (
      opt: unknown,
      query: typeof populatedQuery
    ): boolean | 'always' =>
      typeof opt === 'function'
        ? (opt as (q: typeof populatedQuery) => boolean | 'always')(query)
        : (opt as boolean | 'always')

    const activeOpts = usageLogsBatchQueryOptions({
      filters: {},
      pollMs: 5000,
      shouldPoll: () => false,
      liveActive: true,
      pollingFallback: false,
    })
    expect(typeof activeOpts.refetchOnMount).toBe('function')
    expect(typeof activeOpts.refetchOnReconnect).toBe('function')
    expect(evalRefetch(activeOpts.refetchOnMount, populatedQuery)).toBe(false)
    expect(evalRefetch(activeOpts.refetchOnReconnect, populatedQuery)).toBe(
      false
    )
    // When no cached pages exist yet, initial mount/reconnect fetch is still allowed
    expect(evalRefetch(activeOpts.refetchOnMount, emptyQuery)).toBe(true)
    expect(evalRefetch(activeOpts.refetchOnReconnect, emptyQuery)).toBe(true)

    const fallbackOpts = usageLogsBatchQueryOptions({
      filters: {},
      pollMs: 5000,
      shouldPoll: () => true,
      liveActive: false,
      pollingFallback: true,
    })
    expect(evalRefetch(fallbackOpts.refetchOnMount, populatedQuery)).toBe(true)
    expect(evalRefetch(fallbackOpts.refetchOnReconnect, populatedQuery)).toBe(
      true
    )
  })

  it('Round-7 P2-3: ignores QueryCache added event and waits for new filter key readiness without double subscription', () => {
    const qc = createRealQueryClient()
    const key1 = [...USAGE_LOGS_BATCH_QUERY_KEY, { model: 'm1' }] as const
    const key2 = [...USAGE_LOGS_BATCH_QUERY_KEY, { model: 'm2' }] as const
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      key1,
      {
        pages: [
          {
            logs: [makeRow('log_m1', '2026-12-19T10:00:00.000Z')],
            nextCursor: null,
            hasMore: false,
          },
        ],
        pageParams: [null],
      }
    )

    const subscribedFilters: Array<Record<string, unknown>> = []
    const startStream = vi.fn((opts) => {
      subscribedFilters.push({ ...opts.filters })
      opts.onStatus('live')
      return () => {}
    })

    const el = createFakeScrollEl()
    const hook = mountHook({
      filters: { model: 'm1' },
      enabled: true,
      snapshotReady: true,
      queryKey: key1,
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
    })
    expect(subscribedFilters).toEqual([{ model: 'm1' }])

    // Switch filters to m2 while parent snapshotReady still lags at true:
    // key2 has no cached data yet, so SSE must NOT subscribe prematurely.
    hook.rerender({
      filters: { model: 'm2' },
      queryKey: key2,
      snapshotReady: true,
    })
    expect(subscribedFilters).toEqual([{ model: 'm1' }])

    // Building key2 in QueryCache (emits 'added') must NOT trigger state updates
    // or subscribe SSE before key2 has data.
    const setExitedSpy = vi.fn()
    const prevRerender = harnessState.onRerender
    harnessState.onRerender = () => {
      setExitedSpy()
      prevRerender?.()
    }
    qc.getQueryCache().build(qc, { queryKey: key2 })
    expect(setExitedSpy).not.toHaveBeenCalled()
    expect(subscribedFilters).toEqual([{ model: 'm1' }])
    harnessState.onRerender = prevRerender

    // Once key2 receives its first page, SSE subscribes exactly once for m2.
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      key2,
      {
        pages: [
          {
            logs: [makeRow('log_m2', '2026-12-19T10:00:05.000Z')],
            nextCursor: null,
            hasMore: false,
          },
        ],
        pageParams: [null],
      }
    )
    expect(subscribedFilters).toEqual([{ model: 'm1' }, { model: 'm2' }])

    hook.unmount()
  })

  it('Round-7: transient network failures under 45s stay reconnecting without early polling fallback', async () => {
    vi.useFakeTimers()
    try {
      const qc = createRealQueryClient()
      const key = [...USAGE_LOGS_BATCH_QUERY_KEY, {}] as const
      qc.setQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(key, {
        pages: [
          {
            logs: [makeRow('log_seed', '2026-12-19T10:00:00.000Z')],
            nextCursor: null,
            hasMore: false,
          },
        ],
        pageParams: [null],
      })

      let onStatus!: (status: LiveLogsStatus, reason?: string) => void
      const startStream = vi.fn((opts) => {
        onStatus = opts.onStatus
        opts.onStatus('live')
        return () => {}
      })

      const el = createFakeScrollEl()
      const hook = mountHook({
        filters: {},
        enabled: true,
        snapshotReady: true,
        queryKey: key,
        scrollRef: { current: el },
        detailOpen: false,
        startStream,
      })

      await vi.advanceTimersByTimeAsync(2000)
      expect(hook.current.status).toBe('live')
      expect(hook.current.pollingFallback).toBe(false)

      // 10s transient network outage: even after consecutive failures emit
      // transient polling status from live-stream, hook must stay reconnecting
      // and keep pollingFallback=false until the 45s cumulative threshold.
      onStatus('reconnecting')
      await vi.advanceTimersByTimeAsync(2000)
      onStatus('polling', 'transient:network')
      await vi.advanceTimersByTimeAsync(8000)
      expect(hook.current.status).toBe('reconnecting')
      expect(hook.current.pollingFallback).toBe(false)

      // Recovery at 10s returns to live without ever entering polling fallback.
      onStatus('live')
      await vi.advanceTimersByTimeAsync(2000)
      expect(hook.current.status).toBe('live')
      expect(hook.current.pollingFallback).toBe(false)

      // Sustained transient outage past 45s DOES activate pollingFallback.
      onStatus('polling', 'transient:network')
      await vi.advanceTimersByTimeAsync(45_000)
      expect(hook.current.status).toBe('polling')
      expect(hook.current.pollingFallback).toBe(true)

      hook.unmount()
    } finally {
      vi.useRealTimers()
    }
  })

  it('Round-8: fallback single-page poll preserves SSE subscription, cursor, and backoff', async () => {
    vi.useFakeTimers()
    try {
      const qc = createRealQueryClient()
      const key = [...USAGE_LOGS_BATCH_QUERY_KEY, {}] as const
      const page1: UsageLogsBatchResult = {
        logs: [makeRow('log_1', '2026-12-19T10:00:00.000Z')],
        nextCursor: null,
        hasMore: false,
      }
      qc.setQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(key, { pages: [page1], pageParams: [null] })

      let resolvePoll!: (page: UsageLogsBatchResult) => void
      const observer = new InfiniteQueryObserver(qc, {
        queryKey: key,
        staleTime: 30_000,
        queryFn: () =>
          new Promise<UsageLogsBatchResult>((resolve) => {
            resolvePoll = resolve
          }),
        initialPageParam: null as UsageLogCursor | null,
        getNextPageParam: () => undefined,
      })
      const unsub = observer.subscribe(() => {})

      let streamOpts!: Parameters<typeof startUsageLogsStream>[0]
      const startStream = vi.fn(
        (opts: Parameters<typeof startUsageLogsStream>[0]) => {
          streamOpts = opts
          opts.onConnected?.({ resumed: false })
          opts.onStatus('live')
          return () => {}
        }
      )

      const el = createFakeScrollEl()
      const hook = mountHook({
        filters: {},
        enabled: true,
        snapshotReady: true,
        queryKey: key,
        scrollRef: { current: el },
        detailOpen: false,
        startStream,
        fetchSnapshot: async () => page1,
      })

      await vi.advanceTimersByTimeAsync(50)
      streamOpts.onOps?.([
        {
          kind: 'log',
          row: makeRow('log_2', '2026-12-19T10:00:05.000Z'),
          id: 'ul-a:2',
        },
      ])
      flushRaf()
      await vi.advanceTimersByTimeAsync(400)
      flushRaf()
      expect(streamOpts.getCursor?.()).toBe('ul-a:2')

      // Enter fallback polling (e.g. 404 or >45s non-live) and run a single-page poll refetch
      streamOpts.onStatus('polling', '日志流端点尚未启用 (404)')
      expect(hook.current.pollingFallback).toBe(true)

      const refetchPromise = observer.refetch()
      await vi.advanceTimersByTimeAsync(10)
      expect(startStream).toHaveBeenCalledTimes(1)
      expect(streamOpts.getCursor?.()).toBe('ul-a:2')

      resolvePoll(page1)
      await refetchPromise
      await vi.advanceTimersByTimeAsync(50)

      // Single-page fallback poll must NOT have restarted SSE or cleared cursor
      expect(startStream).toHaveBeenCalledTimes(1)
      expect(streamOpts.getCursor?.()).toBe('ul-a:2')

      unsub()
      hook.unmount()
    } finally {
      vi.useRealTimers()
    }
  })

  it('Round-8: explicit resetQueries starts a fresh 45s non-live countdown', async () => {
    vi.useFakeTimers()
    try {
      const qc = createRealQueryClient()
      const key = [...USAGE_LOGS_BATCH_QUERY_KEY, {}] as const
      const page1: UsageLogsBatchResult = {
        logs: [makeRow('log_1', '2026-12-19T10:00:00.000Z')],
        nextCursor: null,
        hasMore: false,
      }
      qc.setQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(key, { pages: [page1], pageParams: [null] })

      let onStatus!: (status: LiveLogsStatus, reason?: string) => void
      const startStream = vi.fn((opts) => {
        onStatus = opts.onStatus
        opts.onConnected?.({ resumed: false })
        opts.onStatus('reconnecting')
        return () => {}
      })

      const el = createFakeScrollEl()
      const hook = mountHook({
        filters: {},
        enabled: true,
        snapshotReady: true,
        queryKey: key,
        scrollRef: { current: el },
        detailOpen: false,
        startStream,
      })

      // Accumulate 40s of non-live time
      await vi.advanceTimersByTimeAsync(40_000)
      expect(hook.current.pollingFallback).toBe(false)

      // Explicit resetQueries clears data -> must restart the 45s clock from 0
      void qc.resetQueries({ queryKey: key, exact: true })
      hook.rerender({ snapshotReady: false })
      await vi.advanceTimersByTimeAsync(10_000)
      expect(hook.current.pollingFallback).toBe(false)

      // Only after a full new 45s from the reset (35s more) does fallback engage
      await vi.advanceTimersByTimeAsync(35_000)
      expect(hook.current.pollingFallback).toBe(true)

      onStatus('live', 'heartbeat')
      hook.unmount()
    } finally {
      vi.useRealTimers()
    }
  })

  it('Round-9: fetchUsageLogsPage lets slow first GETs (45s headers / 90s body) complete without client timeout and honors external AbortSignal', async () => {
    vi.useFakeTimers()
    const origFetch = globalThis.fetch
    const origLocalStorage = globalThis.localStorage
    try {
      vi.stubGlobal('localStorage', {
        getItem: (name: string) =>
          name === 'kin_console_token' ? 'fixture' : null,
      })
      const signals: Array<AbortSignal | null | undefined> = []
      vi.stubGlobal(
        'fetch',
        vi.fn((_url: string, init?: RequestInit) => {
          const sig = init?.signal
          signals.push(sig)
          const idx = signals.length
          if (idx === 1) {
            return new Promise<Response>((resolve, reject) => {
              const t = setTimeout(
                () =>
                  resolve(
                    Response.json({
                      ok: true,
                      data: {
                        logs: [makeRow('slow_hdr', '2026-12-19T10:00:00.000Z')],
                        nextCursor: null,
                        hasMore: false,
                      },
                    })
                  ),
                45_000
              )
              sig?.addEventListener(
                'abort',
                () => {
                  clearTimeout(t)
                  reject(new DOMException('Aborted', 'AbortError'))
                },
                { once: true }
              )
            })
          }
          if (idx === 2) {
            const encoder = new TextEncoder()
            const payload = JSON.stringify({
              logs: [makeRow('slow_body', '2026-12-19T10:00:01.000Z')],
              nextCursor: null,
              hasMore: false,
            })
            return Promise.resolve(
              new Response(
                new ReadableStream<Uint8Array>({
                  start(controller) {
                    controller.enqueue(encoder.encode('{"ok":true,"data":'))
                    const t = setTimeout(() => {
                      controller.enqueue(encoder.encode(payload + '}'))
                      controller.close()
                    }, 90_000)
                    sig?.addEventListener(
                      'abort',
                      () => {
                        clearTimeout(t)
                        controller.error(
                          new DOMException('Aborted', 'AbortError')
                        )
                      },
                      { once: true }
                    )
                  },
                }),
                { headers: { 'Content-Type': 'application/json' } }
              )
            )
          }
          return new Promise<Response>((_resolve, reject) => {
            sig?.addEventListener(
              'abort',
              () => reject(new DOMException('Aborted', 'AbortError')),
              { once: true }
            )
          })
        })
      )

      const p1 = fetchUsageLogsPage({}, null)
      await vi.advanceTimersByTimeAsync(45_000)
      const r1 = await p1
      expect(signals[0]?.aborted ?? false).toBe(false)
      expect(r1.logs[0]?.id).toBe('slow_hdr')

      const p2 = fetchUsageLogsPage({}, null)
      await vi.advanceTimersByTimeAsync(90_000)
      const r2 = await p2
      expect(signals[1]?.aborted ?? false).toBe(false)
      expect(r2.logs[0]?.id).toBe('slow_body')

      // External AbortSignal still cancels cleanly (e.g. explicit reset / filter switch)
      const ac = new AbortController()
      const p3 = fetchUsageLogsPage({}, null, ac.signal).catch(
        (e: unknown) => e
      )
      ac.abort()
      const err3 = await p3
      expect(signals[2]?.aborted).toBe(true)
      expect((err3 as Error).name).toBe('AbortError')
    } finally {
      vi.stubGlobal('fetch', origFetch)
      vi.stubGlobal('localStorage', origLocalStorage)
      vi.useRealTimers()
    }
  })

  it('Round-9: single-writer handoff cancels superseded fallback poll so late stale page cannot overwrite snapshot', async () => {
    vi.useFakeTimers()
    try {
      const qc = createRealQueryClient()
      const key = [...USAGE_LOGS_BATCH_QUERY_KEY, {}] as const
      const basePage: UsageLogsBatchResult = {
        logs: [makeRow('log_base', '2026-12-19T10:00:00.000Z')],
        nextCursor: null,
        hasMore: false,
      }
      const freshSnapPage: UsageLogsBatchResult = {
        logs: [
          makeRow('log_fresh', '2026-12-19T10:01:00.000Z'),
          makeRow('log_base', '2026-12-19T10:00:00.000Z'),
        ],
        nextCursor: null,
        hasMore: false,
      }
      qc.setQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(key, { pages: [basePage], pageParams: [null] })

      let deliverLatePoll!: (page: UsageLogsBatchResult) => void
      const observer = new InfiniteQueryObserver(qc, {
        queryKey: key,
        staleTime: 30_000,
        queryFn: () =>
          new Promise<UsageLogsBatchResult>((resolve) => {
            deliverLatePoll = resolve
          }),
        initialPageParam: null as UsageLogCursor | null,
        getNextPageParam: () => undefined,
      })
      const unsub = observer.subscribe(() => {})

      let streamOpts!: Parameters<typeof startUsageLogsStream>[0]
      const startStream = vi.fn(
        (opts: Parameters<typeof startUsageLogsStream>[0]) => {
          streamOpts = opts
          opts.onStatus('polling', '日志流暂不可用 (503)')
          return () => {}
        }
      )

      const el = createFakeScrollEl()
      const hook = mountHook({
        filters: {},
        enabled: true,
        snapshotReady: true,
        queryKey: key,
        scrollRef: { current: el },
        detailOpen: false,
        startStream,
        fetchSnapshot: async () => freshSnapPage,
      })

      // Start an in-flight fallback poll while in 503 polling fallback
      const pollPromise = observer.refetch()
      await vi.advanceTimersByTimeAsync(10)

      // SSE reconnects and takes ownership -> cancels superseded fallback poll
      streamOpts.onConnected?.({ resumed: false })
      streamOpts.onStatus('live')
      await vi.advanceTimersByTimeAsync(50)

      expect(
        qc
          .getQueryData<
            InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
          >(key)
          ?.pages[0]?.logs.map((r) => r.id)
      ).toEqual(['log_fresh', 'log_base'])

      // Late superseded poll finally resolves with stale rows -> must NOT overwrite fresh snapshot
      deliverLatePoll({
        logs: [makeRow('log_stale', '2026-12-19T09:59:00.000Z')],
        nextCursor: null,
        hasMore: false,
      })
      await pollPromise.catch(() => {})
      await vi.advanceTimersByTimeAsync(50)

      expect(
        qc
          .getQueryData<
            InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
          >(key)
          ?.pages[0]?.logs.map((r) => r.id)
      ).toEqual(['log_fresh', 'log_base'])
      // TanStack Query v5 must return fetchStatus to idle after cancelling superseded poll
      expect(qc.getQueryState(key)?.fetchStatus).toBe('idle')

      // Subsequent live SSE row must auto-insert immediately (not stay paused/fetching)
      streamOpts.onRows(
        [makeRow('log_live_after_handoff', '2026-12-19T10:02:00.000Z')],
        'e1:10'
      )
      await vi.advanceTimersByTimeAsync(1_000)
      flushRaf()

      expect(hook.current.status).toBe('live')
      expect(
        qc
          .getQueryData<
            InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
          >(key)
          ?.pages[0]?.logs.map((r) => r.id)
      ).toEqual(['log_live_after_handoff', 'log_fresh', 'log_base'])

      unsub()
      hook.unmount()
    } finally {
      vi.useRealTimers()
    }
  })

  it('Round-9: same-commit explicit reset re-arms a fresh 45s non-live countdown without losing timer', async () => {
    vi.useFakeTimers()
    try {
      const qc = createRealQueryClient()
      const key = [...USAGE_LOGS_BATCH_QUERY_KEY, {}] as const
      const page1: UsageLogsBatchResult = {
        logs: [makeRow('log_1', '2026-12-19T10:00:00.000Z')],
        nextCursor: null,
        hasMore: false,
      }
      qc.setQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(key, { pages: [page1], pageParams: [null] })

      const startStream = vi.fn((opts) => {
        opts.onConnected?.({ resumed: false })
        opts.onStatus('reconnecting')
        return () => {}
      })

      const el = createFakeScrollEl()
      const hook = mountHook({
        filters: {},
        enabled: true,
        snapshotReady: true,
        queryKey: key,
        scrollRef: { current: el },
        detailOpen: false,
        startStream,
      })

      // Wait 36s in reconnecting
      await vi.advanceTimersByTimeAsync(36_000)
      expect(hook.current.pollingFallback).toBe(false)

      // Explicit reset + immediate refill within the same commit (snapshotReady stays true)
      qc.removeQueries({ queryKey: key, exact: true })
      qc.setQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(key, { pages: [page1], pageParams: [null] })
      hook.rerender({ snapshotReady: true })

      // Must NOT fire at old 45s deadline (9s later)
      await vi.advanceTimersByTimeAsync(44_999)
      expect(hook.current.pollingFallback).toBe(false)

      // Must fire at fresh 45s deadline (1ms later) — timer was NOT lost
      await vi.advanceTimersByTimeAsync(1)
      expect(hook.current.pollingFallback).toBe(true)

      hook.unmount()
    } finally {
      vi.useRealTimers()
    }
  })
})
