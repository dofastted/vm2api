import type { InfiniteData, QueryClient } from '@tanstack/react-query'
import type {
  UsageLogCursor,
  UsageLogFilters,
  UsageLogRow,
  UsageLogsBatchResult,
} from '@/types/panel-usage-logs'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { BURST_THRESHOLD, MAX_PAUSED_BUFFER } from './live-merge'
import {
  startUsageLogsStream,
  type LiveLogsStatus,
  type StartUsageLogsStreamOptions,
} from './live-stream'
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
  const eventsLog: string[] = []
  const node = {
    eventsLog,
    get scrollTop() {
      return _scrollTop
    },
    set scrollTop(v: number) {
      _scrollTop = v
      eventsLog.push(`scrollTop=${v}`)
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
      return target === insideNode || target === node
    },
  }
  const insideNode = { __inside: true }
  return { el: node as unknown as HTMLDivElement & typeof node, insideNode }
}

function createFakeDoc() {
  const listeners = new Map<string, Set<FakeListener>>()
  const doc = {
    visibilityState: 'visible' as DocumentVisibilityState,
    activeElement: null as unknown,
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
  return doc
}

function makeRow(
  id: string,
  createdAt = '2026-12-19T10:00:10.000Z'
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

let fakeDoc: ReturnType<typeof createFakeDoc>
let rafQueue: Array<FrameRequestCallback> = []
let currentSelection: {
  isCollapsed: boolean
  rangeCount: number
  anchorNode: unknown
  focusNode: unknown
} | null = null

function flushRaf() {
  const callbacks = rafQueue.splice(0)
  for (const cb of callbacks) cb(performance.now())
}

beforeEach(() => {
  vi.useFakeTimers()
  harnessState.states = []
  harnessState.refs = []
  harnessState.memos = []
  harnessState.effects = []
  harnessState.pendingEffects = []
  harnessState.onRerender = null
  rafQueue = []
  currentSelection = null
  fakeDoc = createFakeDoc()

  vi.stubGlobal('document', fakeDoc)
  vi.stubGlobal('window', {
    getSelection: () => currentSelection,
    setTimeout: globalThis.setTimeout.bind(globalThis),
    clearTimeout: globalThis.clearTimeout.bind(globalThis),
  })
  vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) => {
    rafQueue.push(cb)
    return rafQueue.length
  })
  vi.stubGlobal('cancelAnimationFrame', () => {})
})

afterEach(() => {
  for (const eff of harnessState.effects) {
    eff?.cleanup?.()
  }
  harnessState.onRerender = null
  vi.unstubAllGlobals()
  vi.useRealTimers()
})

function makeFakeQueryClient(
  initialRows: UsageLogRow[] = [
    makeRow('log_base', '2026-12-19T10:00:00.000Z'),
  ],
  orderLog?: string[]
) {
  let cache:
    InfiniteData<UsageLogsBatchResult, UsageLogCursor | null> | undefined = {
    pages: [{ logs: initialRows, nextCursor: null, hasMore: false }],
    pageParams: [null],
  }
  const resetQueries = vi.fn(async () => {
    orderLog?.push('resetQueries')
  })
  const invalidateQueries = vi.fn(async () => {})
  const setQueryData = vi.fn(
    (
      _key: readonly unknown[],
      updater: (
        prev:
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null> | undefined
      ) => InfiniteData<UsageLogsBatchResult, UsageLogCursor | null> | undefined
    ) => {
      orderLog?.push('setQueryData')
      cache = updater(cache)
      return cache
    }
  )
  harnessState.queryClient = {
    setQueryData,
    resetQueries,
    invalidateQueries,
  } as unknown as QueryClient

  return {
    getCache: () => cache,
    setQueryData,
    resetQueries,
  }
}

describe('useLiveUsageLogs', () => {
  it('does not connect when snapshotReady is false', () => {
    makeFakeQueryClient()
    const { el } = createFakeScrollEl()
    const startStream = vi.fn(() => () => {})

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: false,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
    })

    expect(startStream).not.toHaveBeenCalled()
    expect(hook.current.liveActive).toBe(false)
    hook.unmount()
  })

  it('disconnects and reconnects with updated filters when filters change', () => {
    makeFakeQueryClient()
    const { el } = createFakeScrollEl()
    const started: Array<{
      filters: UsageLogFilters
      signal: AbortSignal
      stopped: boolean
    }> = []
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      const entry = {
        filters: opts.filters,
        signal: opts.signal,
        stopped: false,
      }
      started.push(entry)
      opts.onStatus('live')
      return () => {
        entry.stopped = true
      }
    })

    const hook = mountHook({
      filters: { model: 'claude-sonnet-4-6' },
      enabled: true,
      snapshotReady: true,
      queryKey: [
        'panel',
        'usage-logs',
        'batch',
        { model: 'claude-sonnet-4-6' },
      ],
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
    })

    expect(started).toHaveLength(1)
    expect(started[0].filters).toEqual({ model: 'claude-sonnet-4-6' })
    expect(started[0].signal.aborted).toBe(false)

    hook.rerender({
      filters: { model: 'gpt-5' },
      queryKey: ['panel', 'usage-logs', 'batch', { model: 'gpt-5' }],
    })

    expect(started[0].signal.aborted).toBe(true)
    expect(started[0].stopped).toBe(true)
    expect(started).toHaveLength(2)
    expect(started[1].filters).toEqual({ model: 'gpt-5' })
    hook.unmount()
  })

  it('pauses and buffers rows without updating cache when scrolled past half a row', () => {
    const qc = makeFakeQueryClient()
    const { el } = createFakeScrollEl()
    let streamOpts!: StartUsageLogsStreamOptions
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      streamOpts = opts
      opts.onStatus('live')
      return () => {}
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      rowHeight: 36,
      detailOpen: false,
      startStream,
    })

    el.scrollTop = 20 // > 36 / 2 = 18
    el.dispatch('scroll')

    expect(hook.current.status).toBe('paused')

    streamOpts.onRows([makeRow('log_new_1', '2026-12-19T10:00:20.000Z')], '1:1')
    flushRaf()
    vi.advanceTimersByTime(300)
    flushRaf()

    expect(hook.current.pendingCount).toBe(1)
    expect(qc.setQueryData).not.toHaveBeenCalled()
    hook.unmount()
  })

  it('pauses on focus-within, non-collapsed text selection inside table, or open detail dialog', () => {
    makeFakeQueryClient()
    const { el, insideNode } = createFakeScrollEl()
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      opts.onStatus('live')
      return () => {}
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
    })

    expect(hook.current.status).toBe('live')

    // focus-within
    el.dispatch('focusin', { target: insideNode })
    expect(hook.current.status).toBe('paused')
    el.dispatch('focusout', { relatedTarget: null })
    expect(hook.current.status).toBe('live')

    // text selection inside table
    currentSelection = {
      isCollapsed: false,
      rangeCount: 1,
      anchorNode: insideNode,
      focusNode: insideNode,
    }
    fakeDoc.dispatch('selectionchange')
    expect(hook.current.status).toBe('paused')
    currentSelection = {
      isCollapsed: true,
      rangeCount: 0,
      anchorNode: null,
      focusNode: null,
    }
    fakeDoc.dispatch('selectionchange')
    expect(hook.current.status).toBe('live')

    // detail dialog open
    hook.rerender({ detailOpen: true })
    expect(hook.current.status).toBe('paused')
    hook.rerender({ detailOpen: false })
    expect(hook.current.status).toBe('live')

    hook.unmount()
  })

  it('does not pause on pointerenter/pointerleave over the scroll container', () => {
    makeFakeQueryClient()
    const { el } = createFakeScrollEl()
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      opts.onStatus('live')
      return () => {}
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
    })

    expect(hook.current.status).toBe('live')
    expect(hook.current.pauseReason).toBeNull()

    el.dispatch('pointerenter')
    expect(hook.current.status).toBe('live')
    expect(hook.current.pauseReason).toBeNull()

    el.dispatch('pointerleave')
    expect(hook.current.status).toBe('live')
    expect(hook.current.pauseReason).toBeNull()
    hook.unmount()
  })

  it('pauses only on keyboard focus-visible inside table and clears on pointerdown, outside focus, or DOM removal', () => {
    makeFakeQueryClient()
    const { el, insideNode } = createFakeScrollEl()
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      opts.onStatus('live')
      return () => {}
    })

    const mutationState: { cb: MutationCallback | null } = { cb: null }
    const disconnect = vi.fn()
    const observe = vi.fn()
    class FakeNode {}
    Object.setPrototypeOf(el, FakeNode.prototype)
    vi.stubGlobal('Node', FakeNode)
    vi.stubGlobal(
      'MutationObserver',
      class FakeMutationObserver {
        constructor(cb: MutationCallback) {
          mutationState.cb = cb
        }
        observe = observe
        disconnect = disconnect
      }
    )

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
    })

    // Mouse focus (:focus-visible is false) must NOT pause
    const mouseTarget = {
      matches: (selector: string) => selector !== ':focus-visible',
    }
    el.dispatch('focusin', { target: mouseTarget })
    expect(hook.current.status).toBe('live')
    expect(hook.current.pauseReason).toBeNull()

    // Keyboard focus (:focus-visible is true) MUST pause with reason 'focus'
    const keyboardTarget = {
      matches: (selector: string) => selector === ':focus-visible',
    }
    el.dispatch('focusin', { target: keyboardTarget })
    expect(hook.current.status).toBe('paused')
    expect(hook.current.pauseReason).toBe('focus')
    expect(observe).toHaveBeenCalledWith(el, { childList: true, subtree: true })

    // Document pointerdown clears keyboard focus pause
    fakeDoc.dispatch('pointerdown')
    expect(hook.current.status).toBe('live')
    expect(hook.current.pauseReason).toBeNull()

    // Document focusin outside el clears focus pause
    el.dispatch('focusin', { target: keyboardTarget })
    expect(hook.current.status).toBe('paused')
    fakeDoc.dispatch('focusin', { target: { __outside: true } })
    expect(hook.current.status).toBe('live')
    expect(hook.current.pauseReason).toBeNull()

    // Focused child unmounted without firing focusout clears focus pause via MutationObserver
    el.dispatch('focusin', { target: insideNode })
    expect(hook.current.status).toBe('paused')
    fakeDoc.activeElement = null
    mutationState.cb?.([], {} as MutationObserver)
    expect(hook.current.status).toBe('live')
    expect(hook.current.pauseReason).toBeNull()
    expect(disconnect).toHaveBeenCalled()

    hook.unmount()
  })

  it('setPaused(false) clears single-page scroll, focus, and selection blockers and flushes buffered rows', () => {
    const qc = makeFakeQueryClient()
    const { el, insideNode } = createFakeScrollEl()
    let streamOpts!: StartUsageLogsStreamOptions
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      streamOpts = opts
      opts.onStatus('live')
      return () => {}
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      rowHeight: 36,
      detailOpen: false,
      startStream,
    })

    // Single-page scroll + focus + selection pause
    el.scrollTop = 48
    el.dispatch('scroll')
    const blur = vi.fn()
    fakeDoc.activeElement = Object.assign(insideNode, { blur })
    el.dispatch('focusin', {
      target: { matches: (sel: string) => sel === ':focus-visible' },
    })
    const removeAllRanges = vi.fn()
    currentSelection = {
      isCollapsed: false,
      rangeCount: 1,
      anchorNode: insideNode,
      focusNode: insideNode,
    }
    vi.stubGlobal('window', {
      getSelection: () => ({ ...currentSelection, removeAllRanges }),
      setTimeout: globalThis.setTimeout.bind(globalThis),
      clearTimeout: globalThis.clearTimeout.bind(globalThis),
    })
    fakeDoc.dispatch('selectionchange')

    expect(hook.current.status).toBe('paused')
    expect(hook.current.pauseReason).toBe('scrolled')

    streamOpts.onRows(
      [makeRow('log_resume_1', '2026-12-19T10:00:25.000Z')],
      '1:1'
    )
    expect(hook.current.pendingCount).toBe(1)

    // Resuming via badge clears all single-page auto-pause blockers and flushes
    hook.current.setPaused(false)
    flushRaf()

    expect(el.scrollTop).toBe(0)
    expect(blur).toHaveBeenCalledTimes(1)
    expect(removeAllRanges).toHaveBeenCalledTimes(1)
    expect(hook.current.status).toBe('live')
    expect(hook.current.pauseReason).toBeNull()
    expect(hook.current.pendingCount).toBe(0)
    expect(qc.setQueryData).toHaveBeenCalledTimes(1)
    hook.unmount()
  })

  it('reports accurate pauseReason for manual, multi-page, detail, scrolled, selection, and focus', () => {
    const { el, insideNode } = createFakeScrollEl()
    let cache: InfiniteData<UsageLogsBatchResult, UsageLogCursor | null> = {
      pages: [
        {
          logs: [makeRow('log_base', '2026-12-19T10:00:00.000Z')],
          nextCursor: null,
          hasMore: false,
        },
      ],
      pageParams: [null],
    }
    harnessState.queryClient = {
      getQueryData: () => cache,
      getQueryState: () => ({ fetchStatus: 'idle' }),
      setQueryData: vi.fn(),
      resetQueries: vi.fn(async () => {}),
      invalidateQueries: vi.fn(async () => {}),
    } as unknown as QueryClient
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      opts.onStatus('live')
      return () => {}
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      rowHeight: 36,
      detailOpen: false,
      startStream,
    })

    expect(hook.current.pauseReason).toBeNull()

    el.dispatch('focusin', { target: insideNode })
    expect(hook.current.pauseReason).toBe('focus')

    currentSelection = {
      isCollapsed: false,
      rangeCount: 1,
      anchorNode: insideNode,
      focusNode: insideNode,
    }
    fakeDoc.dispatch('selectionchange')
    expect(hook.current.pauseReason).toBe('selection')

    el.scrollTop = 30
    el.dispatch('scroll')
    expect(hook.current.pauseReason).toBe('scrolled')

    hook.rerender({ detailOpen: true })
    expect(hook.current.pauseReason).toBe('detail')

    hook.current.setPaused(true)
    expect(hook.current.pauseReason).toBe('manual')

    hook.current.setPaused(false)
    hook.rerender({ detailOpen: false })
    expect(hook.current.pauseReason).toBeNull()

    // Multi-page triggers exitedLive -> pauseReason 'multi-page'
    cache = {
      pages: [
        ...cache.pages,
        {
          logs: [makeRow('log_p2', '2026-12-19T09:59:00.000Z')],
          nextCursor: null,
          hasMore: false,
        },
      ],
      pageParams: [null, null],
    }
    hook.rerender({ isFetching: true })
    hook.rerender({ isFetching: false })
    expect(hook.current.status).toBe('paused')
    expect(hook.current.pauseReason).toBe('multi-page')

    hook.unmount()
  })

  it('marks buffer stale after >300 paused rows and reloads snapshot on flush instead of merging', () => {
    const qc = makeFakeQueryClient()
    const { el } = createFakeScrollEl()
    let streamOpts!: StartUsageLogsStreamOptions
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      streamOpts = opts
      opts.onStatus('live')
      return () => {}
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
    })

    hook.current.setPaused(true)
    const rows = Array.from({ length: MAX_PAUSED_BUFFER + 5 }, (_, i) =>
      makeRow(
        `log_${i}`,
        new Date(Date.UTC(2026, 11, 19, 10, 1, i)).toISOString()
      )
    )
    streamOpts.onRows(rows, '1:305')

    expect(hook.current.stale).toBe(true)
    expect(hook.current.pendingCount).toBeGreaterThan(MAX_PAUSED_BUFFER)

    hook.current.flush()
    flushRaf()

    expect(qc.resetQueries).toHaveBeenCalledTimes(1)
    expect(qc.setQueryData).not.toHaveBeenCalled()
    expect(hook.current.stale).toBe(false)
    expect(hook.current.pendingCount).toBe(0)
    hook.unmount()
  })

  it('enters bursting mode without inserting when a single batch window exceeds 40 rows', () => {
    const qc = makeFakeQueryClient()
    const { el } = createFakeScrollEl()
    let streamOpts!: StartUsageLogsStreamOptions
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      streamOpts = opts
      opts.onStatus('live')
      return () => {}
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
    })

    const burstRows = Array.from({ length: BURST_THRESHOLD + 5 }, (_, i) =>
      makeRow(
        `burst_${i}`,
        new Date(Date.UTC(2026, 11, 19, 10, 2, i)).toISOString()
      )
    )
    streamOpts.onRows(burstRows, '1:45')
    flushRaf()

    expect(hook.current.bursting).toBe(true)
    expect(hook.current.pendingCount).toBe(BURST_THRESHOLD + 5)
    expect(qc.setQueryData).not.toHaveBeenCalled()
    hook.unmount()
  })

  it('sets scrollTop = 0 before writing buffered rows to the query cache on flush()', () => {
    const { el } = createFakeScrollEl()
    const qc = makeFakeQueryClient(undefined, el.eventsLog)
    let streamOpts!: StartUsageLogsStreamOptions
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      streamOpts = opts
      opts.onStatus('live')
      return () => {}
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      rowHeight: 36,
      detailOpen: false,
      startStream,
    })

    el.scrollTop = 200
    el.dispatch('scroll')
    el.eventsLog.length = 0

    streamOpts.onRows(
      [makeRow('log_flush_1', '2026-12-19T10:05:00.000Z')],
      '1:9'
    )
    expect(hook.current.pendingCount).toBe(1)

    hook.current.flush()
    // scrollTop is reset synchronously before rAF commits cache
    expect(el.scrollTop).toBe(0)
    expect(qc.setQueryData).not.toHaveBeenCalled()

    flushRaf()
    expect(qc.setQueryData).toHaveBeenCalledTimes(1)
    expect(el.eventsLog).toEqual(['scrollTop=0', 'setQueryData'])
    expect(hook.current.pendingCount).toBe(0)
    hook.unmount()
  })

  it('reports liveActive === true when stream status is live and false when polling', () => {
    makeFakeQueryClient()
    const { el } = createFakeScrollEl()
    let onStatus!: (status: LiveLogsStatus) => void
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      onStatus = opts.onStatus
      opts.onStatus('live')
      return () => {}
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
    })

    expect(hook.current.status).toBe('live')
    expect(hook.current.liveActive).toBe(true)

    onStatus('polling')
    expect(hook.current.status).toBe('polling')
    expect(hook.current.liveActive).toBe(false)
    hook.unmount()
  })

  it('buffers events after : connected handshake, fetches page 1 snapshot, and merges idempotently by requestId', async () => {
    const qc = makeFakeQueryClient([])
    const { el } = createFakeScrollEl()
    let streamOpts!: StartUsageLogsStreamOptions
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      streamOpts = opts
      opts.onStatus('live')
      return () => {}
    })

    let resolveSnapshot!: (page: UsageLogsBatchResult) => void
    const fetchSnapshot = vi.fn(
      () =>
        new Promise<UsageLogsBatchResult>((resolve) => {
          resolveSnapshot = resolve
        })
    )

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
      fetchSnapshot,
    })

    // Server sends : connected on initial (non-resumed) connect
    streamOpts.onConnected?.({ resumed: false })
    expect(fetchSnapshot).toHaveBeenCalledTimes(1)

    // Two events arrive while snapshot fetch is still in flight:
    // req_dup is also in snapshot, req_after is strictly newer
    const dupRow = makeRow('log_dup', '2026-12-19T10:00:05.000Z')
    const afterRow = makeRow('log_after', '2026-12-19T10:00:08.000Z')
    streamOpts.onRows([dupRow, afterRow], '1:2')

    // Still buffering during handshake -> cache not written yet
    expect(qc.setQueryData).not.toHaveBeenCalled()

    resolveSnapshot({
      logs: [dupRow, makeRow('log_old', '2026-12-19T10:00:01.000Z')],
      nextCursor: null,
      hasMore: false,
    })
    for (let i = 0; i < 6; i++) await Promise.resolve()
    flushRaf()

    const ids = qc.getCache()?.pages[0].logs.map((r) => r.requestId)
    expect(ids).toEqual(['req_log_after', 'req_log_dup', 'req_log_old'])
    hook.unmount()
  })

  it('does not advance cursor during unfinished handshake and cleans up handshake when toggled off and on', async () => {
    const qc = makeFakeQueryClient([])
    const { el } = createFakeScrollEl()
    const started: StartUsageLogsStreamOptions[] = []
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      started.push(opts)
      opts.onStatus('live')
      return () => {}
    })

    let resolveFirst!: (page: UsageLogsBatchResult) => void
    let resolveSecond!: (page: UsageLogsBatchResult) => void
    let fetchCount = 0
    const fetchSnapshot = vi.fn(() => {
      fetchCount++
      return new Promise<UsageLogsBatchResult>((resolve) => {
        if (fetchCount === 1) resolveFirst = resolve
        else resolveSecond = resolve
      })
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
      fetchSnapshot,
    })

    // Start handshake and receive an uncommitted row with cursor 1:5
    started[0].onConnected?.({ resumed: false })
    const ack1 = vi.fn()
    ;(
      started[0].onRows as (
        rows: UsageLogRow[],
        cursor?: string,
        ack?: () => void
      ) => void
    )([makeRow('log_uncommitted', '2026-12-19T10:00:05.000Z')], '1:5', ack1)
    expect(ack1).not.toHaveBeenCalled()

    // Toggle off during handshake, then toggle back on
    hook.rerender({ enabled: false })
    hook.rerender({ enabled: true })

    // Second stream must start with NO uncommitted cursor (initialCursor === undefined)
    expect(started).toHaveLength(2)
    expect(started[1].initialCursor).toBeUndefined()

    // Late resolution of first snapshot must be ignored
    resolveFirst({
      logs: [makeRow('log_stale', '2026-12-19T10:00:01.000Z')],
      nextCursor: null,
      hasMore: false,
    })
    for (let i = 0; i < 6; i++) await Promise.resolve()

    // Second stream completes handshake cleanly and ACKs only after cache write
    started[1].onConnected?.({ resumed: false })
    const ack2 = vi.fn()
    ;(
      started[1].onRows as (
        rows: UsageLogRow[],
        cursor?: string,
        ack?: () => void
      ) => void
    )([makeRow('log_fresh', '2026-12-19T10:00:10.000Z')], '2:1', ack2)
    expect(ack2).not.toHaveBeenCalled()

    resolveSecond({
      logs: [makeRow('log_snap', '2026-12-19T10:00:02.000Z')],
      nextCursor: null,
      hasMore: false,
    })
    for (let i = 0; i < 6; i++) await Promise.resolve()
    flushRaf()

    expect(ack2).toHaveBeenCalledTimes(1)
    expect(qc.getCache()?.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_log_fresh',
      'req_log_snap',
    ])
    hook.unmount()
  })

  it('retries handshake snapshot on failure without entering live until snapshot succeeds', async () => {
    const qc = makeFakeQueryClient([])
    const { el } = createFakeScrollEl()
    let streamOpts!: StartUsageLogsStreamOptions
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      streamOpts = opts
      opts.onStatus('live')
      return () => {}
    })

    let attempts = 0
    const fetchSnapshot = vi.fn(async () => {
      attempts++
      if (attempts === 1) {
        throw new Error('network error')
      }
      return {
        logs: [makeRow('log_snap', '2026-12-19T10:00:01.000Z')],
        nextCursor: null,
        hasMore: false,
      }
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
      fetchSnapshot,
    })

    streamOpts.onConnected?.({ resumed: false })
    streamOpts.onRows(
      [makeRow('log_buffered', '2026-12-19T10:00:05.000Z')],
      '1:1'
    )
    for (let i = 0; i < 6; i++) await Promise.resolve()

    // First snapshot failed: must NOT enter live yet and must NOT flush buffer
    expect(hook.current.status).toBe('reconnecting')
    expect(hook.current.liveActive).toBe(false)
    expect(qc.setQueryData).not.toHaveBeenCalled()

    // Advance timer for handshake retry
    await vi.advanceTimersByTimeAsync(2000)
    for (let i = 0; i < 6; i++) await Promise.resolve()
    flushRaf()

    expect(attempts).toBe(2)
    expect(hook.current.status).toBe('live')
    expect(hook.current.liveActive).toBe(true)
    expect(qc.getCache()?.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_log_buffered',
      'req_log_snap',
    ])
    hook.unmount()
  })

  it('recovers from HTTP 409 on the same stream instance (hook + real startUsageLogsStream)', async () => {
    vi.stubGlobal('fetch', vi.fn())
    const qc = makeFakeQueryClient([
      makeRow('log_init', '2026-12-19T10:00:00.000Z'),
    ])
    const { el } = createFakeScrollEl()
    const encoder = new TextEncoder()
    const makeStream = (chunks: string[], close = false) =>
      new ReadableStream<Uint8Array>({
        start(controller) {
          for (const chunk of chunks) controller.enqueue(encoder.encode(chunk))
          if (close) controller.close()
        },
      })

    let fetchAttempt = 0
    const paths: string[] = []
    const fetcher = vi.fn(async (path: string) => {
      paths.push(path)
      fetchAttempt++
      if (fetchAttempt === 1) {
        return new Response(
          makeStream(
            [
              ': connected\n\n',
              'id: 1:1\nevent: log\ndata: {"id":"log_1","requestId":"req_log_1","createdAt":"2026-12-19T10:00:05.000Z"}\n\n',
            ],
            true
          ),
          { status: 200 }
        )
      }
      if (fetchAttempt === 2) {
        return new Response('gap', { status: 409 })
      }
      return new Response(
        makeStream(
          [
            ': connected\n\n',
            'id: 2:1\nevent: log\ndata: {"id":"log_after_409","requestId":"req_after_409","createdAt":"2026-12-19T10:00:10.000Z"}\n\n',
          ],
          false
        ),
        { status: 200 }
      )
    })

    let snapCall = 0
    const fetchSnapshot = vi.fn(async () => {
      snapCall++
      return {
        logs: [makeRow(`log_snap_${snapCall}`, '2026-12-19T10:00:02.000Z')],
        nextCursor: null,
        hasMore: false,
      }
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      detailOpen: false,
      fetchSnapshot,
      startStream: (opts) =>
        startUsageLogsStream({ ...opts, fetcher, random: () => 0.5 }),
    })

    // Initial connect + handshake + commit (ACKs 1:1)
    for (let i = 0; i < 10; i++) await Promise.resolve()
    flushRaf()
    expect(qc.getCache()?.pages[0].logs.map((r) => r.requestId)).toContain(
      'req_log_1'
    )

    // Reconnect sends after=1:1 -> gets 409 -> clears cursor -> retries without after=
    await vi.advanceTimersByTimeAsync(1000)
    for (let i = 0; i < 10; i++) await Promise.resolve()
    expect(paths[1]).toContain('after=1%3A1')

    await vi.advanceTimersByTimeAsync(1000)
    for (let i = 0; i < 12; i++) await Promise.resolve()
    flushRaf()

    // Same stream instance must release new handshake buffer and commit post-409 row
    expect(paths[2]).not.toContain('after=')
    expect(hook.current.status).toBe('live')
    expect(qc.getCache()?.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_after_409',
      'req_log_snap_2',
    ])
    hook.unmount()
  })

  it('recovers from mid-stream event: snapshot_required on the same stream instance (hook + real startUsageLogsStream)', async () => {
    const qc = makeFakeQueryClient([
      makeRow('log_init', '2026-12-19T10:00:00.000Z'),
    ])
    const { el } = createFakeScrollEl()
    const encoder = new TextEncoder()
    const makeStream = (chunks: string[], close = false) =>
      new ReadableStream<Uint8Array>({
        start(controller) {
          for (const chunk of chunks) controller.enqueue(encoder.encode(chunk))
          if (close) controller.close()
        },
      })

    let fetchAttempt = 0
    const paths: string[] = []
    const fetcher = vi.fn(async (path: string) => {
      paths.push(path)
      fetchAttempt++
      if (fetchAttempt === 1) {
        return new Response(
          makeStream(
            [
              ': connected\n\n' +
                'id: 5:1\nevent: log\ndata: {"id":"log_pre_gap","requestId":"req_pre_gap","createdAt":"2026-12-19T10:00:05.000Z"}\n\n' +
                'event: snapshot_required\ndata: {"code":"snapshot_required"}\n\n',
            ],
            true
          ),
          { status: 200 }
        )
      }
      return new Response(
        makeStream(
          [
            ': connected\n\n',
            'id: 6:1\nevent: log\ndata: {"id":"log_post_gap","requestId":"req_post_gap","createdAt":"2026-12-19T10:00:12.000Z"}\n\n',
          ],
          false
        ),
        { status: 200 }
      )
    })

    let snapCall = 0
    const fetchSnapshot = vi.fn(async () => {
      snapCall++
      return {
        logs: [makeRow(`log_snap_${snapCall}`, '2026-12-19T10:00:03.000Z')],
        nextCursor: null,
        hasMore: false,
      }
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      detailOpen: false,
      fetchSnapshot,
      startStream: (opts) =>
        startUsageLogsStream({ ...opts, fetcher, random: () => 0.5 }),
    })

    for (let i = 0; i < 10; i++) await Promise.resolve()
    await vi.advanceTimersByTimeAsync(1000)
    for (let i = 0; i < 12; i++) await Promise.resolve()
    flushRaf()

    expect(paths).toHaveLength(2)
    expect(paths[1]).not.toContain('after=')
    expect(hook.current.status).toBe('live')
    const ids = qc.getCache()?.pages[0].logs.map((r) => r.requestId) ?? []
    expect(ids).not.toContain('req_pre_gap')
    expect(ids).toContain('req_post_gap')
    hook.unmount()
  })

  it('preserves arrival order across pause boundary and prevents in-flight frame from overwriting terminal frame', () => {
    const qc = makeFakeQueryClient([
      makeRow('log_base', '2026-12-19T10:00:00.000Z'),
    ])
    const { el } = createFakeScrollEl()
    let streamOpts!: StartUsageLogsStreamOptions
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      streamOpts = opts
      opts.onStatus('live')
      return () => {}
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
    })

    // 1. Start frame arrives while NOT paused (queued in pending before rAF)
    const startFrame: UsageLogRow = {
      ...makeRow('live_x', '2026-12-19T10:00:10.000Z'),
      requestId: 'req_x',
      statusCode: null,
      inFlight: true,
      _live: { phase: 'streaming' },
    }
    streamOpts.onRows([startFrame], '1:1')

    // 2. User pauses before rAF fires
    hook.current.setPaused(true)

    // 3. Terminal frame arrives while paused
    const terminalFrame: UsageLogRow = {
      ...makeRow('log_x', '2026-12-19T10:00:12.000Z'),
      requestId: 'req_x',
      statusCode: 200,
      inFlight: false,
      _live: null,
    }
    streamOpts.onRows([terminalFrame], '1:2')

    // 4. Scheduled rAF fires while paused (must NOT overwrite terminalFrame with startFrame)
    flushRaf()

    // 5. Out-of-order late start frame arrives while paused (must NOT regress terminalFrame)
    streamOpts.onRows([startFrame], '1:3')

    // 6. Flush back to live -> cache must have terminalFrame (inFlight: false, statusCode: 200)
    hook.current.flush()
    flushRaf()

    const rowX = qc
      .getCache()
      ?.pages[0].logs.find((r) => r.requestId === 'req_x')
    expect(rowX?.inFlight).toBe(false)
    expect(rowX?.statusCode).toBe(200)
    hook.unmount()
  })

  it('caps background hidden buffer at MAX_PAUSED_BUFFER and reloads page 1 on visibility restore', () => {
    const qc = makeFakeQueryClient([
      makeRow('log_base', '2026-12-19T10:00:00.000Z'),
    ])
    const { el } = createFakeScrollEl()
    let streamOpts!: StartUsageLogsStreamOptions
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      streamOpts = opts
      opts.onStatus('live')
      return () => {}
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
    })

    fakeDoc.visibilityState = 'hidden'
    fakeDoc.dispatch('visibilitychange')

    const bgOverflowRows = Array.from(
      { length: MAX_PAUSED_BUFFER + 5 },
      (_, i) =>
        makeRow(
          `bg_${i}`,
          new Date(Date.UTC(2026, 11, 19, 10, 20, i)).toISOString()
        )
    )
    streamOpts.onRows(bgOverflowRows, '2:305')
    expect(qc.resetQueries).not.toHaveBeenCalled()

    fakeDoc.visibilityState = 'visible'
    fakeDoc.dispatch('visibilitychange')
    flushRaf()
    expect(qc.resetQueries).toHaveBeenCalledTimes(1)
    hook.unmount()
  })

  it('restarts burst cooldown timer when unpausing while bursting', () => {
    const qc = makeFakeQueryClient([
      makeRow('log_base', '2026-12-19T10:00:00.000Z'),
    ])
    const { el } = createFakeScrollEl()
    let streamOpts!: StartUsageLogsStreamOptions
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      streamOpts = opts
      opts.onStatus('live')
      return () => {}
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el },
      detailOpen: false,
      startStream,
    })

    // Trigger bursting (>40 rows)
    const burstRows = Array.from({ length: BURST_THRESHOLD + 5 }, (_, i) =>
      makeRow(
        `b_${i}`,
        new Date(Date.UTC(2026, 11, 19, 10, 2, i)).toISOString()
      )
    )
    streamOpts.onRows(burstRows, '1:45')
    flushRaf()
    expect(hook.current.bursting).toBe(true)

    // Pause while bursting, let existing burst timer fire & exit early
    hook.current.setPaused(true)
    vi.advanceTimersByTime(300)
    flushRaf()

    // Unpause -> cooldown timer MUST restart and exit bursting after 2 calm windows
    hook.current.setPaused(false)
    vi.advanceTimersByTime(300)
    flushRaf()
    vi.advanceTimersByTime(300)
    flushRaf()
    vi.advanceTimersByTime(300)
    flushRaf()

    expect(hook.current.bursting).toBe(false)
    expect(hook.current.pendingCount).toBe(0)
    expect(qc.setQueryData).toHaveBeenCalled()
    hook.unmount()
  })

  it('resamples focus and scroll state when scroll container rebinds so pause does not get stuck', () => {
    makeFakeQueryClient()
    const { el: el1, insideNode } = createFakeScrollEl()
    const { el: el2 } = createFakeScrollEl()
    const startStream = vi.fn((opts: StartUsageLogsStreamOptions) => {
      opts.onStatus('live')
      return () => {}
    })

    const hook = mountHook({
      filters: {},
      enabled: true,
      snapshotReady: true,
      queryKey: ['panel', 'usage-logs', 'batch', {}],
      scrollRef: { current: el1 },
      scrollElement: el1,
      rowHeight: 36,
      detailOpen: false,
      startStream,
    })

    // Pause el1 via focusin and scroll, then switch container
    el1.dispatch('focusin', { target: insideNode })
    el1.scrollTop = 40
    el1.dispatch('scroll')
    expect(hook.current.status).toBe('paused')

    hook.rerender({ scrollRef: { current: el2 }, scrollElement: el2 })

    // Rebinding must resample focus/scroll=false instead of staying stuck in paused
    expect(hook.current.status).toBe('live')
    expect(hook.current.pauseReason).toBeNull()
    hook.unmount()
  })
})
