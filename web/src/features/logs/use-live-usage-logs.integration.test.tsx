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
import { BURST_THRESHOLD, MAX_PAUSED_BUFFER } from './live-merge'
import { startUsageLogsStream } from './live-stream'
import { isInFlightLog, logRowKey } from './log-display'
import { USAGE_LOGS_BATCH_QUERY_KEY, mergeFirstUsageLogsPage } from './queries'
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

  it('P1-4: backs off on continuous overflow during handshake and writes a snapshot on every completed handshake', async () => {
    const qc = createRealQueryClient()
    const baseRow = makeRow('log_base', '2026-12-19T10:00:00.000Z')
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      QUERY_KEY,
      {
        pages: [{ logs: [baseRow], nextCursor: null, hasMore: false }],
        pageParams: [null],
      }
    )

    let streamCtrl!: ReturnType<typeof createControllableSseStream>
    const fetcher = vi.fn(async () => {
      streamCtrl = createControllableSseStream()
      return new Response(streamCtrl.stream, { status: 200 })
    })

    const pendingSnapshots: Array<{
      seq: number
      resolve: (page: UsageLogsBatchResult) => void
    }> = []
    const fetchSnapshot = vi.fn(() => {
      const seq = pendingSnapshots.length + 1
      return new Promise<UsageLogsBatchResult>((resolve) => {
        pendingSnapshots.push({ seq, resolve })
      })
    })

    const setQueryDataSpy = vi.spyOn(qc, 'setQueryData')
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

    await flushMicrotasks()
    streamCtrl.push(': connected\n\n')
    await flushMicrotasks()
    expect(fetchSnapshot).toHaveBeenCalledTimes(1)

    const pushOverflowWave = (wave: number) => {
      const chunk = Array.from({ length: MAX_PAUSED_BUFFER + 1 }, (_, i) =>
        makeSseFrame(
          `1:${wave * 400 + i}`,
          makeRow(
            `w${wave}_${i}`,
            new Date(Date.UTC(2026, 11, 19, 10, wave, i)).toISOString()
          )
        )
      ).join('')
      streamCtrl.push(chunk)
    }

    // Continuous 8 waves of 301-row overflows while handshakes are in flight
    let completedCount = 0
    const writesBefore = setQueryDataSpy.mock.calls.length
    for (let wave = 1; wave <= 8; wave++) {
      pushOverflowWave(wave)
      await flushMicrotasks()
      if (pendingSnapshots.length > completedCount) {
        const snap = pendingSnapshots[completedCount++]
        snap.resolve({
          logs: [
            makeRow(
              `snap_${snap.seq}`,
              new Date(Date.UTC(2026, 11, 19, 11, snap.seq, 0)).toISOString()
            ),
          ],
          nextCursor: null,
          hasMore: false,
        })
        await flushMicrotasks()
      }
    }

    // Must NOT livelock: bounded starts (< 8) AND every completed handshake wrote a snapshot (> 0)
    expect(fetchSnapshot.mock.calls.length).toBeLessThan(8)
    const writesDuringOverflow =
      setQueryDataSpy.mock.calls.length - writesBefore
    expect(writesDuringOverflow).toBeGreaterThanOrEqual(completedCount)
    expect(writesDuringOverflow).toBeGreaterThan(0)

    // Let backoff timer trigger final catch-up handshake once overflow subsides
    await vi.advanceTimersByTimeAsync(16_000)
    await flushMicrotasks()
    while (completedCount < pendingSnapshots.length) {
      const snap = pendingSnapshots[completedCount++]
      snap.resolve({
        logs: [
          makeRow(
            `snap_final_${snap.seq}`,
            new Date(Date.UTC(2026, 11, 19, 12, snap.seq, 0)).toISOString()
          ),
        ],
        nextCursor: null,
        hasMore: false,
      })
      await flushMicrotasks()
    }
    flushRaf()

    expect(hook.current.status).toBe('live')
    const finalIds =
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(QUERY_KEY)
        ?.pages[0].logs.map((r) => r.requestId) ?? []
    expect(finalIds.some((id) => id?.startsWith('req_snap_final_'))).toBe(true)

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

  it('P1-6: defers SSE merge and ACK while TanStack pagination fetchStatus is paused (offline), then merges once idle', async () => {
    const qc = createRealQueryClient()
    const page1Row = makeRow('log_p1', '2026-12-19T10:00:10.000Z')
    const page2Row = makeRow('log_p2', '2026-12-19T10:00:05.000Z')

    let resolvePage2!: (page: UsageLogsBatchResult) => void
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
        return new Promise<UsageLogsBatchResult>((resolve) => {
          resolvePage2 = resolve
        })
      },
    })

    const unsubObserver = observer.subscribe(() => {})
    await flushMicrotasks()
    expect(observer.getCurrentResult().data?.pages).toHaveLength(1)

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

    // Go offline and start fetchNextPage -> TanStack sets fetchStatus === 'paused'
    onlineManager.setOnline(false)
    const nextPagePromise = observer.fetchNextPage()
    await flushMicrotasks()
    expect(qc.getQueryState(QUERY_KEY)?.fetchStatus).toBe('paused')

    // SSE row arrives while fetchStatus === 'paused'
    const ack = vi.fn()
    const sseRow = makeRow('log_sse_offline', '2026-12-19T10:00:20.000Z')
    capturedOnRows([sseRow], '5:1', ack)
    flushRaf()
    await vi.advanceTimersByTimeAsync(500)
    flushRaf()

    // Must NOT commit or ACK while fetchStatus === 'paused'
    expect(ack).not.toHaveBeenCalled()
    expect(
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(QUERY_KEY)
        ?.pages.flatMap((p) => p.logs)
        .map((r) => r.requestId)
    ).toEqual(['req_log_p1'])

    // Back online -> page 2 resolves -> fetchStatus becomes 'idle' -> SSE merges & ACKs
    onlineManager.setOnline(true)
    await flushMicrotasks()
    resolvePage2({
      logs: [page2Row],
      nextCursor: null,
      hasMore: false,
    })
    await nextPagePromise
    await flushMicrotasks()
    flushRaf()

    expect(ack).toHaveBeenCalledTimes(1)
    const finalData =
      qc.getQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(QUERY_KEY)
    expect(finalData?.pages).toHaveLength(2)
    expect(finalData?.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_log_sse_offline',
      'req_log_p1',
    ])
    expect(finalData?.pages[1].logs.map((r) => r.requestId)).toEqual([
      'req_log_p2',
    ])

    unsubObserver()
    hook.unmount()
  })

  it('P1-7: restarts burst cooldown timer after pagination finishes so buffered rows do not stay stuck', async () => {
    const qc = createRealQueryClient()
    const page1Row = makeRow('log_p1', '2026-12-19T10:00:00.000Z')
    const page2Row = makeRow('log_p2', '2026-12-19T09:59:00.000Z')

    let resolvePage2!: (page: UsageLogsBatchResult) => void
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
        return new Promise<UsageLogsBatchResult>((resolve) => {
          resolvePage2 = resolve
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

    // Trigger burst with 46 rows (> BURST_THRESHOLD = 40)
    const burstRows = Array.from({ length: BURST_THRESHOLD + 6 }, (_, i) =>
      makeRow(
        `burst_${i}`,
        new Date(Date.UTC(2026, 11, 19, 10, 1, i)).toISOString()
      )
    )
    capturedOnRows(burstRows, '1:46', vi.fn())
    flushRaf()
    expect(hook.current.bursting).toBe(true)
    expect(hook.current.pendingCount).toBe(46)

    // Pagination starts while burst cooldown timer is active; timer fires during fetch
    const nextPagePromise = observer.fetchNextPage()
    await flushMicrotasks()
    await vi.advanceTimersByTimeAsync(500)
    flushRaf()

    // Pagination completes
    resolvePage2({
      logs: [page2Row],
      nextCursor: null,
      hasMore: false,
    })
    await nextPagePromise
    await flushMicrotasks()

    // Advance timers (well within 6s) and flush rAF -> must exit bursting and commit all 46 rows
    for (let i = 0; i < 6; i++) {
      await vi.advanceTimersByTimeAsync(300)
      flushRaf()
    }

    expect(hook.current.bursting).toBe(false)
    expect(hook.current.pendingCount).toBe(0)
    const flat =
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(QUERY_KEY)
        ?.pages.flatMap((p) => p.logs) ?? []
    expect(flat).toHaveLength(46 + 2)

    unsubObserver()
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

  it('Stress: 301-row replay + continuous handshake overflow + single-key flood + offline pagination recovery converges cleanly', async () => {
    const qc = createRealQueryClient()
    const baseSettled = makeRow('log_base', '2026-12-19T10:00:00.000Z', {
      inFlight: false,
    })
    const page2Row = makeRow('log_page2', '2026-12-19T09:59:00.000Z', {
      inFlight: false,
    })

    let resolvePage2!: (page: UsageLogsBatchResult) => void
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
            logs: [baseSettled],
            nextCursor: {
              createdAt: baseSettled.createdAt,
              id: baseSettled.id,
            },
            hasMore: true,
          })
        }
        return new Promise<UsageLogsBatchResult>((resolve) => {
          resolvePage2 = resolve
        })
      },
    })
    const unsubObserver = observer.subscribe(() => {})
    await flushMicrotasks()

    const paths: string[] = []
    const streams: ReturnType<typeof createControllableSseStream>[] = []
    let ackInvocations = 0

    const fetcher = vi.fn(async (path: string) => {
      paths.push(path)
      const s = createControllableSseStream()
      streams.push(s)
      return new Response(s.stream, { status: 200 })
    })

    let snapSeq = 0
    const pendingSnaps: Array<(page: UsageLogsBatchResult) => void> = []
    const fetchSnapshot = vi.fn(() => {
      snapSeq++
      const seq = snapSeq
      if (seq === 1) {
        return Promise.resolve({
          logs: [baseSettled],
          nextCursor: { createdAt: baseSettled.createdAt, id: baseSettled.id },
          hasMore: true,
        })
      }
      return new Promise<UsageLogsBatchResult>((resolve) => {
        pendingSnaps.push(resolve)
      })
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
        startUsageLogsStream({
          ...opts,
          fetcher,
          random: () => 0.5,
          onRows: (rows, nextCursor, ack) => {
            const wrappedAck = ack
              ? () => {
                  ackInvocations++
                  ack()
                }
              : undefined
            opts.onRows(rows, nextCursor, wrappedAck)
          },
        }),
    })

    // Phase 1: initial connect & commit 1:1
    await flushMicrotasks()
    streams[0].push(': connected\n\n')
    await flushMicrotasks()
    flushRaf()

    streams[0].push(
      makeSseFrame('1:1', makeRow('log_1', '2026-12-19T10:00:05.000Z'))
    )
    await flushMicrotasks()
    flushRaf()

    // Phase 2: disconnect -> reconnect after=1:1 -> 301-row replay overflow
    streams[0].close()
    await flushMicrotasks()
    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()
    expect(paths[1]).toContain('after=1%3A1')

    streams[1].push(': connected\n\n')
    const replay301 = Array.from({ length: MAX_PAUSED_BUFFER + 1 }, (_, i) =>
      makeSseFrame(
        `1:${i + 2}`,
        makeRow(
          `rep_${i}`,
          new Date(Date.UTC(2026, 11, 19, 10, 1, i)).toISOString()
        )
      )
    ).join('')
    streams[1].push(replay301)
    await flushMicrotasks()
    await vi.advanceTimersByTimeAsync(1500)
    await flushMicrotasks()

    // Cursorless re-handshake started
    expect(paths[2]).not.toContain('after=')
    streams[2].push(': connected\n\n')
    await flushMicrotasks()

    // Phase 3: continuous overflow waves during handshake (resolve at most one in-flight snapshot per wave)
    for (let w = 1; w <= 4; w++) {
      const wave = Array.from({ length: MAX_PAUSED_BUFFER + 1 }, (_, i) =>
        makeSseFrame(
          `2:${w * 400 + i}`,
          makeRow(
            `hs_w${w}_${i}`,
            new Date(Date.UTC(2026, 11, 19, 10, 10 + w, i)).toISOString()
          )
        )
      ).join('')
      streams[2].push(wave)
      await flushMicrotasks()
      if (pendingSnaps.length > 0) {
        const resolve = pendingSnaps.shift()!
        resolve({
          logs: [
            makeRow(
              `snap_mid_${w}`,
              new Date(Date.UTC(2026, 11, 19, 10, 20 + w, 0)).toISOString()
            ),
            baseSettled,
          ],
          nextCursor: { createdAt: baseSettled.createdAt, id: baseSettled.id },
          hasMore: true,
        })
        await flushMicrotasks()
      }
    }

    // Overflow subsides; backoff fires final handshake with time-first interleaved snapshot
    await vi.advanceTimersByTimeAsync(16_000)
    await flushMicrotasks()
    const snapInFlight = makeRow('live_snap', '2026-12-19T10:29:00.000Z', {
      statusCode: null,
      inFlight: true,
      _live: { phase: 'streaming' },
    })
    const snapSettled = makeRow('log_snap_final', '2026-12-19T10:30:00.000Z', {
      inFlight: false,
    })
    while (pendingSnaps.length > 0) {
      const resolve = pendingSnaps.shift()!
      resolve({
        logs: [snapSettled, snapInFlight, baseSettled],
        nextCursor: { createdAt: baseSettled.createdAt, id: baseSettled.id },
        hasMore: true,
      })
      await flushMicrotasks()
    }
    flushRaf()
    expect(hook.current.status).toBe('live')

    // Phase 4: offline pagination + single-key flood (500 updates to same key) + distinct live rows
    onlineManager.setOnline(false)
    const nextPagePromise = observer.fetchNextPage()
    await flushMicrotasks()
    expect(qc.getQueryState(QUERY_KEY)?.fetchStatus).toBe('paused')

    for (let i = 1; i <= 500; i++) {
      streams[2].push(
        makeSseFrame(
          `2:${5000 + i}`,
          makeRow('live_snap', '2026-12-19T10:29:00.000Z', {
            statusCode: null,
            inFlight: true,
            outputTokens: i,
            _live: { phase: 'streaming' },
          })
        )
      )
    }
    const postOfflineRow = makeRow(
      'log_after_offline',
      '2026-12-19T10:35:00.000Z'
    )
    streams[2].push(makeSseFrame('2:6000', postOfflineRow))
    await flushMicrotasks()
    flushRaf()

    // Back online -> page 2 resolves
    onlineManager.setOnline(true)
    await flushMicrotasks()
    resolvePage2({
      logs: [page2Row],
      nextCursor: null,
      hasMore: false,
    })
    await nextPagePromise
    await flushMicrotasks()
    await vi.advanceTimersByTimeAsync(400)
    flushRaf()

    // Assertions: convergence, no lost rows, no duplicates, partitioned page 0, bounded ACKs
    expect(hook.current.status).toBe('live')
    expect(hook.current.bursting).toBe(false)
    expect(hook.current.stale).toBe(false)

    const finalData =
      qc.getQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(QUERY_KEY)!
    expect(finalData.pages).toHaveLength(2)

    const page0 = finalData.pages[0].logs
    const allRows = finalData.pages.flatMap((p) => p.logs)
    const keys = allRows.map((r) => logRowKey(r))
    expect(new Set(keys).size).toBe(keys.length) // zero duplicates

    expect(keys).toContain('req:req_live_snap')
    expect(keys).toContain('req:req_log_after_offline')
    expect(keys).toContain('req:req_log_snap_final')
    expect(keys).toContain('req:req_log_base')
    expect(keys).toContain('req:req_log_page2')

    // Page 0 strictly partitioned: in-flight first, then settled DESC
    const firstSettledIdx = page0.findIndex((r) => !isInFlightLog(r))
    expect(firstSettledIdx).toBeGreaterThan(0)
    for (let i = firstSettledIdx; i < page0.length; i++) {
      expect(isInFlightLog(page0[i])).toBe(false)
    }
    expect(
      page0.find((r) => r.requestId === 'req_live_snap')?.outputTokens
    ).toBe(500)

    // Bounded ACKs: 500+ raw updates to live_snap + overflows produced only a handful of ACKs
    expect(ackInvocations).toBeLessThan(15)

    unsubObserver()
    hook.unmount()
  })

  it('#4671 P1-5: immediately clears all in-flight rows on snapshot_required and deletes rows on event: remove', async () => {
    const qc = createRealQueryClient()
    const settledBase = makeRow('log_base', '2026-12-19T10:00:00.000Z', {
      inFlight: false,
    })
    const inFlightA = makeRow('live_a', '2026-12-19T10:00:05.000Z', {
      statusCode: null,
      inFlight: true,
      _live: { phase: 'streaming' },
    })
    const inFlightB = makeRow('live_b', '2026-12-19T10:00:06.000Z', {
      statusCode: null,
      inFlight: true,
      _live: { phase: 'routing' },
    })
    qc.setQueryData<InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>>(
      QUERY_KEY,
      {
        pages: [
          {
            logs: [inFlightB, inFlightA, settledBase],
            nextCursor: null,
            hasMore: false,
          },
        ],
        pageParams: [null],
      }
    )

    const streams: ReturnType<typeof createControllableSseStream>[] = []
    const fetcher = vi.fn(async () => {
      const s = createControllableSseStream()
      streams.push(s)
      return new Response(s.stream, { status: 200 })
    })

    let snapCall = 0
    const fetchSnapshot = vi.fn(async () => {
      snapCall++
      if (snapCall === 1) {
        return {
          logs: [inFlightB, inFlightA, settledBase],
          nextCursor: null,
          hasMore: false,
        }
      }
      return {
        logs: [settledBase],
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

    // Connect and finish handshake 1
    await flushMicrotasks()
    streams[0].push(': connected\n\n')
    await flushMicrotasks()
    flushRaf()

    // Case 1: event: remove deletes req_live_a while preserving req_live_b and req_log_base
    streams[0].push(
      'id: 1:10\nevent: remove\ndata: {"request_id":"req_live_a"}\n\n'
    )
    await flushMicrotasks()
    flushRaf()

    const afterRemoveIds =
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(QUERY_KEY)
        ?.pages[0].logs.map((r) => r.requestId) ?? []
    expect(afterRemoveIds).toEqual(['req_live_b', 'req_log_base'])

    // Case 2: event: snapshot_required immediately clears ALL remaining in-flight rows (req_live_b)
    // and reloads fresh page 1 snapshot on reconnect
    streams[0].push(
      'event: snapshot_required\ndata: {"code":"snapshot_required"}\n\n'
    )
    await flushMicrotasks()

    const immediateIds =
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(QUERY_KEY)
        ?.pages.flatMap((p) => p.logs)
        .map((r) => r.requestId) ?? []
    expect(immediateIds).not.toContain('req_live_b')

    // Reconnect after 1s -> cursorless handshake fetches fresh page 1 snapshot without req_live_b
    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()
    expect(streams).toHaveLength(2)
    streams[1].push(': connected\n\n')
    await flushMicrotasks()
    flushRaf()

    const afterSnapshotReloadIds =
      qc
        .getQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(QUERY_KEY)
        ?.pages[0].logs.map((r) => r.requestId) ?? []
    expect(afterSnapshotReloadIds).toEqual(['req_log_base'])

    hook.unmount()
  })
})
