import { useCallback, useEffect, useRef, useState } from 'react'
import { type InfiniteData, useQueryClient } from '@tanstack/react-query'
import type {
  UsageLogCursor,
  UsageLogFilters,
  UsageLogRow,
  UsageLogsBatchResult,
} from '@/types/panel-usage-logs'
import {
  BATCH_WINDOW_MS,
  BURST_THRESHOLD,
  HIDDEN_DISCONNECT_MS,
  MAX_PAUSED_BUFFER,
  MOBILE_BATCH_WINDOW_MS,
  applyLiveLogBatchWithMeta,
  partitionFirstPageLogs,
  removeInFlightLogRows,
  shouldPreserveExistingLogRow,
  type LiveMergeMeta,
} from './live-merge'
import {
  computeReconnectBackoffMs,
  startUsageLogsStream,
  type LiveLogsStatus,
  type LivePauseReason,
  type LiveStreamOp,
} from './live-stream'
import { logRowKey } from './log-display'
import { fetchUsageLogsPage, refreshUsageLogsQueries } from './queries'

export type { LiveLogsStatus, LivePauseReason } from './live-stream'

const DEFAULT_ROW_HEIGHT = 36
const MOBILE_SCROLL_IDLE_MS = 300
const DEFAULT_SNAPSHOT_TIMEOUT_MS = 30_000
const NON_LIVE_POLLING_THRESHOLD_MS = 45_000

export type UseLiveUsageLogsOptions = {
  filters: UsageLogFilters
  enabled: boolean
  snapshotReady: boolean
  isFetching?: boolean
  queryKey: readonly unknown[]
  scrollRef: React.RefObject<HTMLDivElement | null>
  scrollElement?: HTMLDivElement | null
  rowHeight?: number
  isMobile?: boolean
  detailOpen: boolean
  maxBufferedRows?: number
  burstThreshold?: number
  snapshotTimeoutMs?: number
  allowTrim?: boolean
  onRowsApplied?: (meta: LiveMergeMeta) => void
  startStream?: typeof startUsageLogsStream
  fetchSnapshot?: (
    filters: UsageLogFilters,
    signal?: AbortSignal
  ) => Promise<UsageLogsBatchResult>
}

export type UseLiveUsageLogsResult = {
  status: LiveLogsStatus
  bursting: boolean
  pendingCount: number
  stale: boolean
  paused: boolean
  pauseReason: LivePauseReason | null
  scrolledPastHalfRow: boolean
  flush: () => void
  setPaused: (paused: boolean) => void
  liveActive: boolean
  pollingFallback: boolean
  paginationError: Error | null
  retryLogs: (actions: {
    refetch: () => void
    fetchNextPage: () => void
  }) => void
}

function isSelectionInside(container: Node | null): boolean {
  if (!container || typeof window === 'undefined') return false
  const sel = window.getSelection?.()
  if (!sel || sel.isCollapsed || sel.rangeCount === 0) return false
  return Boolean(
    (sel.anchorNode && container.contains(sel.anchorNode)) ||
    (sel.focusNode && container.contains(sel.focusNode))
  )
}

function isKeyboardFocusTarget(target: EventTarget | null): boolean {
  if (!target || typeof target !== 'object') return false
  const node = target as { matches?: (selector: string) => boolean }
  if (typeof node.matches !== 'function') return true
  try {
    return node.matches(':focus-visible')
  } catch {
    return false
  }
}

function isElementFocusedWithin(el: HTMLDivElement): boolean {
  if (typeof document === 'undefined' || !document.activeElement) return false
  return (
    el.contains(document.activeElement) &&
    isKeyboardFocusTarget(document.activeElement)
  )
}

function resetScrollTop(el: HTMLDivElement | null): void {
  if (el) el.scrollTop = 0
}

function upsertRowPreservingTerminal(
  map: Map<string, UsageLogRow>,
  row: UsageLogRow
): string | null {
  const key = logRowKey(row)
  if (!key) return null
  const existing = map.get(key)
  if (existing && shouldPreserveExistingLogRow(existing, row)) {
    return key
  }
  if (existing) map.delete(key)
  map.set(key, row)
  return key
}

function isForwardPaginationState(state: unknown): boolean {
  const fetchMeta = (
    state as
      { fetchMeta?: { fetchMore?: { direction?: string } } | null } | undefined
  )?.fetchMeta
  return fetchMeta?.fetchMore?.direction === 'forward'
}

export function useLiveUsageLogs(
  options: UseLiveUsageLogsOptions
): UseLiveUsageLogsResult {
  const {
    filters,
    enabled,
    snapshotReady,
    isFetching = false,
    queryKey,
    scrollRef,
    scrollElement,
    rowHeight = DEFAULT_ROW_HEIGHT,
    isMobile = false,
    detailOpen,
    maxBufferedRows = MAX_PAUSED_BUFFER,
    burstThreshold = BURST_THRESHOLD,
    snapshotTimeoutMs = DEFAULT_SNAPSHOT_TIMEOUT_MS,
    allowTrim = true,
    onRowsApplied,
    startStream = startUsageLogsStream,
    fetchSnapshot,
  } = options

  const qc = useQueryClient()

  const [streamStatus, setStreamStatus] = useState<LiveLogsStatus>(() =>
    enabled ? 'reconnecting' : 'polling'
  )
  const [handshakePending, setHandshakePending] = useState(false)
  const [handshakeFailed, setHandshakeFailed] = useState(false)
  const [exitedLive, setExitedLive] = useState(false)
  const [bursting, setBursting] = useState(false)
  const [pendingCount, setPendingCount] = useState(0)
  const [stale, setStale] = useState(false)
  const [manualPaused, setManualPaused] = useState(false)
  const [scrolledPastHalfRow, setScrolledPastHalfRow] = useState(false)
  const [mobileScrolling, setMobileScrolling] = useState(false)
  const [focusWithin, setFocusWithin] = useState(false)
  const [hasSelection, setHasSelection] = useState(false)
  const [hiddenDisconnected, setHiddenDisconnected] = useState(false)
  const [nonLiveFallback, setNonLiveFallback] = useState(false)
  const [streamConfirmed, setStreamConfirmed] = useState(false)
  const [resetGeneration, setResetGeneration] = useState(0)
  const [, setKeyDataRevision] = useState(0)
  const [streamResetSeq, setStreamResetSeq] = useState(0)
  const [paginationError, setPaginationError] = useState<Error | null>(null)

  const queryKeyRef = useRef(queryKey)
  queryKeyRef.current = queryKey
  const queryKeyHash = JSON.stringify(queryKey)
  const queryKeyHashRef = useRef(queryKeyHash)
  queryKeyHashRef.current = queryKeyHash
  const filtersRef = useRef(filters)
  filtersRef.current = filters
  const filtersKey = JSON.stringify(filters)

  const onRowsAppliedRef = useRef(onRowsApplied)
  onRowsAppliedRef.current = onRowsApplied
  const isMobileRef = useRef(isMobile)
  isMobileRef.current = isMobile
  const isFetchingRef = useRef(isFetching)
  isFetchingRef.current = isFetching
  const maxBufferedRowsRef = useRef(maxBufferedRows)
  maxBufferedRowsRef.current = maxBufferedRows
  const burstThresholdRef = useRef(burstThreshold)
  burstThresholdRef.current = burstThreshold
  const snapshotTimeoutMsRef = useRef(snapshotTimeoutMs)
  snapshotTimeoutMsRef.current = snapshotTimeoutMs
  const allowTrimRef = useRef(allowTrim)
  allowTrimRef.current = allowTrim
  const fetchSnapshotRef = useRef(fetchSnapshot)
  fetchSnapshotRef.current = fetchSnapshot
  const startStreamRef = useRef(startStream)
  startStreamRef.current = startStream
  const streamStatusRef = useRef(streamStatus)
  streamStatusRef.current = streamStatus
  const enabledRef = useRef(enabled)
  enabledRef.current = enabled
  const hasCurrentKeyData =
    typeof qc.getQueryData !== 'function' ||
    qc.getQueryData(queryKey) !== undefined
  const effectiveSnapshotReady = snapshotReady && hasCurrentKeyData
  const snapshotReadyRef = useRef(effectiveSnapshotReady)
  snapshotReadyRef.current = effectiveSnapshotReady
  const hiddenDisconnectedRef = useRef(hiddenDisconnected)
  hiddenDisconnectedRef.current = hiddenDisconnected
  const nonLiveFallbackRef = useRef(nonLiveFallback)
  nonLiveFallbackRef.current = nonLiveFallback
  const streamConfirmedRef = useRef(streamConfirmed)
  streamConfirmedRef.current = streamConfirmed
  const awaitingStreamConfirmRef = useRef(false)
  const fallbackPollInFlightRef = useRef(false)
  const resetGenerationRef = useRef(0)
  const hadKeyDataRef = useRef(hasCurrentKeyData)
  if (hasCurrentKeyData) {
    hadKeyDataRef.current = true
  }
  const unconfirmedSinceRef = useRef<number | null>(null)
  const nonLiveTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)

  const unmountedRef = useRef(false)
  const isOwnCacheWriteRef = useRef(false)

  const generationRef = useRef(0)
  const cursorRef = useRef('')

  const exitedLiveRef = useRef(false)
  const recoveringToSinglePageRef = useRef(false)
  const pendingRecoveryRef = useRef(false)
  const exitedKeysRef = useRef<Set<string>>(new Set())
  const exitedExtraCountRef = useRef(0)
  const paginationErrorRef = useRef<Error | null>(null)

  const handshakeActiveRef = useRef(false)
  const snapshotAbortRef = useRef<AbortController | null>(null)
  const snapshotTimeoutRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const snapshotRetryTimerRef = useRef<ReturnType<typeof setTimeout> | null>(
    null
  )

  const overflowTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const overflowStreakRef = useRef(0)

  const bufferRowsRef = useRef<Map<string, UsageLogRow>>(new Map())
  const bufferRemovalsRef = useRef<Set<string>>(new Set())
  const bufferLastIdRef = useRef('')
  const bufferLastAckRef = useRef<(() => void) | null>(null)
  const windowArrivalsRef = useRef<Set<string>>(new Set())

  const staleRef = useRef(false)
  const overflowCountRef = useRef(0)
  const burstingRef = useRef(false)
  const calmWindowsRef = useRef(0)
  const lastFlushAtRef = useRef(-Infinity)

  const rafIdRef = useRef<number | null>(null)
  const flushRafIdRef = useRef<number | null>(null)
  const batchTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const burstCheckTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const mobileScrollTimerRef = useRef<ReturnType<typeof setTimeout> | null>(
    null
  )
  const hiddenTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)

  const autoPaused =
    scrolledPastHalfRow ||
    mobileScrolling ||
    focusWithin ||
    hasSelection ||
    detailOpen
  const isPaused = manualPaused || autoPaused
  const pausedRef = useRef(isPaused)
  pausedRef.current = isPaused

  const getCacheEligibility = useCallback(() => {
    const state = qc.getQueryState?.(queryKeyRef.current)
    const fetchStatus = state?.fetchStatus
    const isIdle =
      fetchStatus != null ? fetchStatus === 'idle' : !isFetchingRef.current
    if (isIdle) {
      fallbackPollInFlightRef.current = false
    }
    if (typeof qc.getQueryData !== 'function') {
      return { pageCount: 1, isIdle, eligible: isIdle, isFallbackPoll: false }
    }
    const data = qc.getQueryData<
      InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
    >(queryKeyRef.current)
    const pageCount = data?.pages.length ?? 0
    const isFallbackPoll =
      !isIdle &&
      fetchStatus === 'fetching' &&
      pageCount <= 1 &&
      !isForwardPaginationState(state) &&
      (streamStatusRef.current === 'polling' ||
        nonLiveFallbackRef.current ||
        fallbackPollInFlightRef.current)
    if (isFallbackPoll) {
      fallbackPollInFlightRef.current = true
    }
    return {
      pageCount,
      isIdle,
      isFallbackPoll,
      eligible: pageCount === 1 && isIdle,
    }
  }, [qc])

  const clearScheduledFlush = useCallback(() => {
    if (rafIdRef.current !== null) {
      cancelAnimationFrame(rafIdRef.current)
      rafIdRef.current = null
    }
    if (flushRafIdRef.current !== null) {
      cancelAnimationFrame(flushRafIdRef.current)
      flushRafIdRef.current = null
    }
    if (batchTimerRef.current !== null) {
      clearTimeout(batchTimerRef.current)
      batchTimerRef.current = null
    }
    if (burstCheckTimerRef.current !== null) {
      clearTimeout(burstCheckTimerRef.current)
      burstCheckTimerRef.current = null
    }
  }, [])

  const abortActiveSnapshot = useCallback(() => {
    if (snapshotTimeoutRef.current !== null) {
      clearTimeout(snapshotTimeoutRef.current)
      snapshotTimeoutRef.current = null
    }
    if (snapshotRetryTimerRef.current !== null) {
      clearTimeout(snapshotRetryTimerRef.current)
      snapshotRetryTimerRef.current = null
    }
    if (snapshotAbortRef.current) {
      snapshotAbortRef.current.abort()
      snapshotAbortRef.current = null
    }
  }, [])

  const clearOverflowTimer = useCallback(() => {
    if (overflowTimerRef.current !== null) {
      clearTimeout(overflowTimerRef.current)
      overflowTimerRef.current = null
    }
  }, [])

  const clearBuffers = useCallback(
    (resetCount = true) => {
      clearScheduledFlush()
      bufferRowsRef.current.clear()
      bufferRemovalsRef.current.clear()
      bufferLastIdRef.current = ''
      bufferLastAckRef.current = null
      windowArrivalsRef.current.clear()
      staleRef.current = false
      overflowCountRef.current = 0
      burstingRef.current = false
      calmWindowsRef.current = 0
      setStale(false)
      setBursting(false)
      if (resetCount) {
        setPendingCount(0)
      }
    },
    [clearScheduledFlush]
  )

  const clearExitedCounts = useCallback(() => {
    exitedKeysRef.current.clear()
    exitedExtraCountRef.current = 0
  }, [])

  const updatePaginationError = useCallback((next: Error | null) => {
    paginationErrorRef.current = next
    setPaginationError(next)
  }, [])

  const invalidateGeneration = useCallback(
    (preserveCursor = false) => {
      generationRef.current += 1
      if (!preserveCursor) {
        cursorRef.current = ''
      }
      abortActiveSnapshot()
      handshakeActiveRef.current = false
      setHandshakePending(false)
      setHandshakeFailed(false)
    },
    [abortActiveSnapshot]
  )

  const cancelSupersededPoll = useCallback(() => {
    if (typeof qc.cancelQueries !== 'function') return
    const state = qc.getQueryState?.(queryKeyRef.current)
    if (state?.fetchStatus !== 'fetching' || isForwardPaginationState(state)) {
      return
    }
    const data =
      typeof qc.getQueryData === 'function'
        ? qc.getQueryData<
            InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
          >(queryKeyRef.current)
        : undefined
    const pageCount = data?.pages.length ?? 0
    if (pageCount < 1) return
    fallbackPollInFlightRef.current = false
    isOwnCacheWriteRef.current = true
    try {
      void qc.cancelQueries(
        { queryKey: queryKeyRef.current, exact: true },
        { revert: true }
      )
    } finally {
      isOwnCacheWriteRef.current = false
    }
  }, [qc])

  const capturePaginationErrorIfForward = useCallback(() => {
    const state = qc.getQueryState?.(queryKeyRef.current)
    if (
      state?.error != null &&
      state.data != null &&
      isForwardPaginationState(state)
    ) {
      const err =
        state.error instanceof Error
          ? state.error
          : new Error(String(state.error))
      updatePaginationError(err)
    }
  }, [qc, updatePaginationError])

  const triggerCursorlessRehandshake = useCallback(
    (withOverflowBackoff: boolean) => {
      if (unmountedRef.current) return
      invalidateGeneration()
      clearBuffers(true)
      if (withOverflowBackoff) {
        if (overflowTimerRef.current !== null) return
        const streak = overflowStreakRef.current
        overflowStreakRef.current = streak + 1
        const delayMs = streak === 0 ? 0 : computeReconnectBackoffMs(streak - 1)
        if (delayMs > 0) {
          overflowTimerRef.current = setTimeout(() => {
            overflowTimerRef.current = null
            if (unmountedRef.current) return
            setStreamResetSeq((n) => n + 1)
          }, delayMs)
          return
        }
      } else {
        clearOverflowTimer()
        overflowStreakRef.current = 0
      }
      setStreamResetSeq((n) => n + 1)
    },
    [clearBuffers, clearOverflowTimer, invalidateGeneration]
  )

  const enterExitedLive = useCallback(() => {
    recoveringToSinglePageRef.current = false
    if (exitedLiveRef.current) return
    exitedLiveRef.current = true
    setExitedLive(true)
    clearOverflowTimer()
    overflowStreakRef.current = 0
    invalidateGeneration()
    clearBuffers(true)
    clearExitedCounts()
  }, [
    clearBuffers,
    clearExitedCounts,
    clearOverflowTimer,
    invalidateGeneration,
  ])

  const runSnapshotRef = useRef<(gen: number, attempt: number) => void>(
    () => {}
  )
  const scheduleFlushRef = useRef<() => void>(() => {})

  const startRecoveryToSinglePage = useCallback(
    (fromFlushButton: boolean) => {
      exitedLiveRef.current = false
      setExitedLive(false)
      clearExitedCounts()
      recoveringToSinglePageRef.current = fromFlushButton
      clearOverflowTimer()
      overflowStreakRef.current = 0
      invalidateGeneration()
      clearBuffers(true)
      if (
        enabledRef.current &&
        snapshotReadyRef.current &&
        streamStatusRef.current !== 'polling'
      ) {
        setStreamResetSeq((n) => n + 1)
      } else if (fromFlushButton) {
        runSnapshotRef.current(generationRef.current, 0)
      }
    },
    [clearBuffers, clearExitedCounts, clearOverflowTimer, invalidateGeneration]
  )

  const requestRecoveryToSinglePage = useCallback(() => {
    if (unmountedRef.current) return
    const { isIdle } = getCacheEligibility()
    if (!isIdle) {
      pendingRecoveryRef.current = true
      return
    }
    pendingRecoveryRef.current = false
    startRecoveryToSinglePage(true)
  }, [getCacheEligibility, startRecoveryToSinglePage])

  const syncEligibility = useCallback(() => {
    if (
      unmountedRef.current ||
      !enabledRef.current ||
      !snapshotReadyRef.current
    )
      return
    const { isIdle, eligible, isFallbackPoll } = getCacheEligibility()
    if (isFallbackPoll) {
      return
    }
    if (!isIdle) {
      enterExitedLive()
      return
    }
    if (pendingRecoveryRef.current) {
      pendingRecoveryRef.current = false
      startRecoveryToSinglePage(true)
      return
    }
    if (recoveringToSinglePageRef.current) {
      return
    }
    if (!eligible) {
      enterExitedLive()
      return
    }
    if (exitedLiveRef.current) {
      startRecoveryToSinglePage(false)
      return
    }
    if (
      !handshakeActiveRef.current &&
      !pausedRef.current &&
      (staleRef.current ||
        bufferRowsRef.current.size > 0 ||
        bufferRemovalsRef.current.size > 0)
    ) {
      scheduleFlushRef.current()
    }
  }, [enterExitedLive, getCacheEligibility, startRecoveryToSinglePage])

  const commitBufferToCache = useCallback((): boolean => {
    if (unmountedRef.current || handshakeActiveRef.current) return false
    const eligibility = getCacheEligibility()
    if (exitedLiveRef.current || !eligibility.eligible) {
      if (!exitedLiveRef.current && eligibility.isFallbackPoll) {
        return false
      }
      enterExitedLive()
      return false
    }

    if (staleRef.current) {
      staleRef.current = false
      overflowCountRef.current = 0
      clearBuffers(true)
      void refreshUsageLogsQueries(qc)
      triggerCursorlessRehandshake(false)
      return true
    }

    if (
      bufferRowsRef.current.size === 0 &&
      bufferRemovalsRef.current.size === 0
    ) {
      bufferLastIdRef.current = ''
      bufferLastAckRef.current = null
      setPendingCount(0)
      return true
    }

    const rows = Array.from(bufferRowsRef.current.values())
    const removals = Array.from(bufferRemovalsRef.current)
    const nextCursor = bufferLastIdRef.current
    const lastAck = bufferLastAckRef.current
    const commitGen = generationRef.current

    let applied = false
    let needsSnapshotReset = false
    let meta: LiveMergeMeta | null = null

    capturePaginationErrorIfForward()
    cancelSupersededPoll()
    isOwnCacheWriteRef.current = true
    try {
      qc.setQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(queryKeyRef.current, (prev) => {
        if (!prev || prev.pages.length !== 1) return prev
        applied = true
        const result = applyLiveLogBatchWithMeta(prev, rows, {
          allowTrim: allowTrimRef.current,
          removeKeys: removals,
        })
        if (result.needsSnapshotReset) needsSnapshotReset = true
        if (result.enteredKeys.length > 0 || result.settledKeys.length > 0) {
          meta = {
            enteredKeys: result.enteredKeys,
            settledKeys: result.settledKeys,
          }
        }
        return result.data
      })
    } finally {
      isOwnCacheWriteRef.current = false
    }

    if (!applied) return false

    bufferRowsRef.current.clear()
    bufferRemovalsRef.current.clear()
    bufferLastIdRef.current = ''
    bufferLastAckRef.current = null
    windowArrivalsRef.current.clear()
    setPendingCount(0)

    if (generationRef.current === commitGen) {
      if (nextCursor) cursorRef.current = nextCursor
      lastAck?.()
    }

    if (meta) onRowsAppliedRef.current?.(meta)
    if (needsSnapshotReset) {
      void refreshUsageLogsQueries(qc)
    }
    return true
  }, [
    cancelSupersededPoll,
    capturePaginationErrorIfForward,
    clearBuffers,
    enterExitedLive,
    getCacheEligibility,
    qc,
    triggerCursorlessRehandshake,
  ])

  const scheduleBurstCheck = useCallback((windowMs: number) => {
    if (burstCheckTimerRef.current !== null) return
    burstCheckTimerRef.current = setTimeout(() => {
      burstCheckTimerRef.current = null
      scheduleFlushRef.current()
    }, windowMs)
  }, [])

  const runFlushWindow = useCallback(() => {
    if (
      unmountedRef.current ||
      handshakeActiveRef.current ||
      exitedLiveRef.current
    ) {
      return
    }
    const eligibility = getCacheEligibility()
    if (!eligibility.eligible) {
      if (!eligibility.isFallbackPoll) {
        enterExitedLive()
      }
      return
    }

    const windowMs = isMobileRef.current
      ? MOBILE_BATCH_WINDOW_MS
      : BATCH_WINDOW_MS

    if (pausedRef.current) {
      const count = staleRef.current
        ? overflowCountRef.current
        : bufferRowsRef.current.size
      if (count > 0) setPendingCount(count)
      return
    }

    if (
      typeof document !== 'undefined' &&
      document.visibilityState === 'hidden'
    ) {
      return
    }

    if (staleRef.current && !burstingRef.current) {
      commitBufferToCache()
      return
    }

    const now = Date.now()
    const elapsed = now - lastFlushAtRef.current
    if (elapsed < windowMs) {
      if (batchTimerRef.current === null) {
        batchTimerRef.current = setTimeout(() => {
          batchTimerRef.current = null
          scheduleFlushRef.current()
        }, windowMs - elapsed)
      }
      return
    }

    const windowArrivalCount = windowArrivalsRef.current.size
    if (
      bufferRowsRef.current.size === 0 &&
      bufferRemovalsRef.current.size === 0 &&
      !staleRef.current &&
      !burstingRef.current
    ) {
      return
    }

    lastFlushAtRef.current = now
    windowArrivalsRef.current.clear()

    if (windowArrivalCount > burstThresholdRef.current) {
      burstingRef.current = true
      calmWindowsRef.current = 0
      setBursting(true)
      setPendingCount(
        staleRef.current ? overflowCountRef.current : bufferRowsRef.current.size
      )
      scheduleBurstCheck(windowMs)
      return
    }

    if (burstingRef.current) {
      calmWindowsRef.current += 1
      if (calmWindowsRef.current >= 2) {
        burstingRef.current = false
        calmWindowsRef.current = 0
        setBursting(false)
        commitBufferToCache()
      } else {
        scheduleBurstCheck(windowMs)
      }
      return
    }

    commitBufferToCache()
  }, [
    commitBufferToCache,
    enterExitedLive,
    getCacheEligibility,
    scheduleBurstCheck,
  ])

  const scheduleFlush = useCallback(() => {
    if (
      unmountedRef.current ||
      rafIdRef.current !== null ||
      batchTimerRef.current !== null
    ) {
      return
    }
    rafIdRef.current = requestAnimationFrame(() => {
      rafIdRef.current = null
      if (unmountedRef.current) return
      runFlushWindow()
    })
  }, [runFlushWindow])
  scheduleFlushRef.current = scheduleFlush

  const recordExitedOps = useCallback((ops: readonly LiveStreamOp[]) => {
    const cap = maxBufferedRowsRef.current
    for (const op of ops) {
      if (op.kind === 'remove') {
        exitedKeysRef.current.delete(op.key)
      } else {
        const key = logRowKey(op.row)
        if (!key || exitedKeysRef.current.has(key)) continue
        if (exitedKeysRef.current.size < cap) {
          exitedKeysRef.current.add(key)
        } else {
          exitedExtraCountRef.current += 1
        }
      }
    }
    setPendingCount(exitedKeysRef.current.size + exitedExtraCountRef.current)
  }, [])

  const handleIncomingOps = useCallback(
    (ops: readonly LiveStreamOp[], ack?: () => void) => {
      if (unmountedRef.current || ops.length === 0) return
      if (overflowTimerRef.current !== null) return

      if (streamStatusRef.current === 'live' && !streamConfirmedRef.current) {
        streamConfirmedRef.current = true
        setStreamConfirmed(true)
      }

      if (!recoveringToSinglePageRef.current) {
        const { eligible, isFallbackPoll } = getCacheEligibility()
        if (!eligible && !isFallbackPoll) {
          enterExitedLive()
        }
      }

      if (exitedLiveRef.current) {
        recordExitedOps(ops)
        return
      }

      if (staleRef.current) {
        let added = 0
        for (const op of ops) {
          if (op.kind === 'log') added += 1
        }
        overflowCountRef.current += added
        if (pausedRef.current || burstingRef.current) {
          setPendingCount(overflowCountRef.current)
        }
        return
      }

      for (const op of ops) {
        if (op.id) bufferLastIdRef.current = op.id
        if (op.kind === 'remove') {
          bufferRowsRef.current.delete(op.key)
          bufferRemovalsRef.current.add(op.key)
        } else {
          const key = upsertRowPreservingTerminal(bufferRowsRef.current, op.row)
          if (key) {
            bufferRemovalsRef.current.delete(key)
            if (!handshakeActiveRef.current) {
              windowArrivalsRef.current.add(key)
            }
          }
        }
      }
      if (ack) bufferLastAckRef.current = ack

      const bufferSize =
        bufferRowsRef.current.size + bufferRemovalsRef.current.size
      if (bufferSize > maxBufferedRowsRef.current) {
        if (handshakeActiveRef.current) {
          triggerCursorlessRehandshake(true)
          return
        }
        const isHidden =
          typeof document !== 'undefined' &&
          document.visibilityState === 'hidden'
        if (pausedRef.current || isHidden) {
          cursorRef.current = ''
          generationRef.current += 1
          staleRef.current = true
          overflowCountRef.current = bufferSize
          bufferRowsRef.current.clear()
          bufferRemovalsRef.current.clear()
          bufferLastIdRef.current = ''
          bufferLastAckRef.current = null
          windowArrivalsRef.current.clear()
          setStale(true)
          if (pausedRef.current || burstingRef.current) {
            setPendingCount(overflowCountRef.current)
          }
          return
        }
        triggerCursorlessRehandshake(true)
        return
      }

      if (handshakeActiveRef.current) return

      if (pausedRef.current || burstingRef.current) {
        setPendingCount(bufferRowsRef.current.size)
        return
      }

      if (
        typeof document !== 'undefined' &&
        document.visibilityState === 'hidden'
      ) {
        return
      }

      scheduleFlush()
    },
    [
      enterExitedLive,
      getCacheEligibility,
      recordExitedOps,
      scheduleFlush,
      triggerCursorlessRehandshake,
    ]
  )

  const syncEligibilityRef = useRef(syncEligibility)
  syncEligibilityRef.current = syncEligibility
  const capturePaginationErrorRef = useRef(capturePaginationErrorIfForward)
  capturePaginationErrorRef.current = capturePaginationErrorIfForward
  const cancelSupersededPollRef = useRef(cancelSupersededPoll)
  cancelSupersededPollRef.current = cancelSupersededPoll
  const handleExplicitResetRef = useRef<(fromFilterChange?: boolean) => void>(
    () => {}
  )

  useEffect(() => {
    const cache = qc.getQueryCache?.()
    if (!cache || typeof cache.subscribe !== 'function') return
    return cache.subscribe((event?: unknown) => {
      if (unmountedRef.current) return
      const ev = event as
        | {
            type?: string
            query?: { queryKey?: unknown; state?: unknown }
            action?: { type?: string }
          }
        | undefined
      if (ev?.type !== 'updated' && ev?.type !== 'removed') return
      if (ev.query?.queryKey !== undefined) {
        let sameKey = false
        try {
          sameKey =
            JSON.stringify(ev.query.queryKey) === queryKeyHashRef.current
        } catch {
          sameKey = false
        }
        if (sameKey) {
          const prevReady = snapshotReadyRef.current
          const nextHasData =
            typeof qc.getQueryData !== 'function' ||
            qc.getQueryData(queryKeyRef.current) !== undefined
          const isExplicitReset =
            ev.type === 'removed' || (hadKeyDataRef.current && !nextHasData)
          hadKeyDataRef.current = nextHasData
          if (isExplicitReset && !isOwnCacheWriteRef.current) {
            handleExplicitResetRef.current(false)
          }
          if (ev.type === 'removed') {
            updatePaginationError(null)
          } else if (ev.type === 'updated') {
            const actionType = ev.action?.type
            if (actionType === 'fetch' || actionType === 'invalidate') {
              updatePaginationError(null)
            } else if (
              actionType === 'success' &&
              !isOwnCacheWriteRef.current
            ) {
              updatePaginationError(null)
            } else if (actionType === 'error') {
              const state =
                ev.query.state ?? qc.getQueryState?.(queryKeyRef.current)
              if (isForwardPaginationState(state)) {
                capturePaginationErrorRef.current()
              } else {
                updatePaginationError(null)
              }
            }
          }
          if (!isOwnCacheWriteRef.current) {
            if (prevReady !== nextHasData) {
              setKeyDataRevision((n) => n + 1)
            }
            syncEligibilityRef.current()
          }
        }
      }
    })
  }, [qc, updatePaginationError])

  useEffect(() => {
    syncEligibility()
  }, [isFetching, syncEligibility])

  const prevPausedRef = useRef(isPaused)
  useEffect(() => {
    const wasPaused = prevPausedRef.current
    prevPausedRef.current = isPaused
    if (exitedLiveRef.current) return

    if (!wasPaused && isPaused) {
      const count = staleRef.current
        ? overflowCountRef.current
        : bufferRowsRef.current.size
      if (count > 0) setPendingCount(count)
      return
    }

    if (wasPaused && !isPaused && !handshakeActiveRef.current) {
      if (burstingRef.current) {
        calmWindowsRef.current = 0
        windowArrivalsRef.current.clear()
        if (burstCheckTimerRef.current !== null) {
          clearTimeout(burstCheckTimerRef.current)
          burstCheckTimerRef.current = null
        }
        const windowMs = isMobileRef.current
          ? MOBILE_BATCH_WINDOW_MS
          : BATCH_WINDOW_MS
        scheduleBurstCheck(windowMs)
        return
      }
      if (
        staleRef.current ||
        bufferRowsRef.current.size > 0 ||
        bufferRemovalsRef.current.size > 0
      ) {
        const frame = requestAnimationFrame(() => {
          if (
            !unmountedRef.current &&
            !pausedRef.current &&
            !burstingRef.current &&
            !exitedLiveRef.current
          ) {
            commitBufferToCache()
          }
        })
        return () => cancelAnimationFrame(frame)
      }
    }
  }, [isPaused, commitBufferToCache, scheduleBurstCheck])

  const activeScrollElRef = useRef<HTMLDivElement | null>(null)
  useEffect(() => {
    const el = scrollElement ?? scrollRef.current
    activeScrollElRef.current = el

    if (!el) {
      setScrolledPastHalfRow(false)
      setMobileScrolling(false)
      setFocusWithin(false)
      setHasSelection(false)
      return
    }

    const halfRow = rowHeight / 2
    setScrolledPastHalfRow(el.scrollTop > halfRow)
    setMobileScrolling(false)
    setFocusWithin(isElementFocusedWithin(el))
    setHasSelection(isSelectionInside(el))

    const onScroll = () => {
      setScrolledPastHalfRow(el.scrollTop > halfRow)
      if (isMobile) {
        setMobileScrolling(true)
        if (mobileScrollTimerRef.current !== null) {
          clearTimeout(mobileScrollTimerRef.current)
        }
        mobileScrollTimerRef.current = setTimeout(() => {
          mobileScrollTimerRef.current = null
          setMobileScrolling(false)
        }, MOBILE_SCROLL_IDLE_MS)
      }
    }
    const onFocusIn = (event: FocusEvent) => {
      const target =
        event.target ??
        (typeof document !== 'undefined' ? document.activeElement : null)
      setFocusWithin(isKeyboardFocusTarget(target))
    }
    const onFocusOut = (event: FocusEvent) => {
      const nextTarget = event.relatedTarget as Node | null
      if (!nextTarget || !el.contains(nextTarget)) setFocusWithin(false)
    }
    const onSelectionChange = () => setHasSelection(isSelectionInside(el))

    el.addEventListener('scroll', onScroll, { passive: true })
    el.addEventListener('focusin', onFocusIn)
    el.addEventListener('focusout', onFocusOut)
    if (typeof document !== 'undefined') {
      document.addEventListener('selectionchange', onSelectionChange)
    }

    return () => {
      el.removeEventListener('scroll', onScroll)
      el.removeEventListener('focusin', onFocusIn)
      el.removeEventListener('focusout', onFocusOut)
      if (typeof document !== 'undefined') {
        document.removeEventListener('selectionchange', onSelectionChange)
      }
      if (mobileScrollTimerRef.current !== null) {
        clearTimeout(mobileScrollTimerRef.current)
        mobileScrollTimerRef.current = null
      }
      if (activeScrollElRef.current === el) activeScrollElRef.current = null
    }
  }, [scrollRef, scrollElement, snapshotReady, rowHeight, isMobile])

  useEffect(() => {
    if (!focusWithin) return
    const el = scrollElement ?? scrollRef.current
    if (!el) {
      setFocusWithin(false)
      return
    }
    const syncFocus = () => {
      if (!isElementFocusedWithin(el)) {
        setFocusWithin(false)
      }
    }
    const onDocumentFocusIn = (event: FocusEvent) => {
      const target = event.target as Node | null
      if (!target || !el.contains(target) || !isKeyboardFocusTarget(target)) {
        setFocusWithin(false)
      }
    }
    const onDocumentPointerDown = () => {
      setFocusWithin(false)
    }

    let observer: MutationObserver | null = null
    if (
      typeof MutationObserver === 'function' &&
      typeof Node !== 'undefined' &&
      el instanceof Node
    ) {
      observer = new MutationObserver(syncFocus)
      observer.observe(el, { childList: true, subtree: true })
    }

    if (typeof document !== 'undefined') {
      document.addEventListener('focusin', onDocumentFocusIn)
      document.addEventListener('pointerdown', onDocumentPointerDown, true)
    }

    return () => {
      observer?.disconnect()
      if (typeof document !== 'undefined') {
        document.removeEventListener('focusin', onDocumentFocusIn)
        document.removeEventListener('pointerdown', onDocumentPointerDown, true)
      }
    }
  }, [focusWithin, scrollElement, scrollRef])

  useEffect(() => {
    if (typeof document === 'undefined') return
    const onVisibilityChange = () => {
      if (document.visibilityState === 'hidden') {
        if (hiddenTimerRef.current !== null) {
          clearTimeout(hiddenTimerRef.current)
        }
        hiddenTimerRef.current = setTimeout(() => {
          hiddenTimerRef.current = null
          hiddenDisconnectedRef.current = true
          clearBuffers(true)
          setHiddenDisconnected(true)
        }, HIDDEN_DISCONNECT_MS)
      } else {
        if (hiddenTimerRef.current !== null) {
          clearTimeout(hiddenTimerRef.current)
          hiddenTimerRef.current = null
        }
        const wasHiddenDisconnected = hiddenDisconnectedRef.current
        hiddenDisconnectedRef.current = false
        setHiddenDisconnected(false)
        if (wasHiddenDisconnected) {
          clearBuffers(true)
          return
        }
        if (!pausedRef.current && !exitedLiveRef.current) {
          if (burstingRef.current) {
            calmWindowsRef.current = 0
            windowArrivalsRef.current.clear()
            scheduleBurstCheck(
              isMobileRef.current ? MOBILE_BATCH_WINDOW_MS : BATCH_WINDOW_MS
            )
          } else if (
            bufferRowsRef.current.size > 0 ||
            bufferRemovalsRef.current.size > 0 ||
            staleRef.current
          ) {
            scheduleFlush()
          }
        }
      }
    }
    document.addEventListener('visibilitychange', onVisibilityChange)
    return () => {
      document.removeEventListener('visibilitychange', onVisibilityChange)
      if (hiddenTimerRef.current !== null) {
        clearTimeout(hiddenTimerRef.current)
        hiddenTimerRef.current = null
      }
    }
  }, [clearBuffers, scheduleBurstCheck, scheduleFlush])

  const lastFiltersKeyRef = useRef(filtersKey)
  const resetNonLiveClock = useCallback(() => {
    if (nonLiveTimerRef.current !== null) {
      clearTimeout(nonLiveTimerRef.current)
      nonLiveTimerRef.current = null
    }
    unconfirmedSinceRef.current = null
    if (nonLiveFallbackRef.current) {
      nonLiveFallbackRef.current = false
      setNonLiveFallback(false)
    }
  }, [])

  const handleExplicitReset = useCallback(
    (fromFilterChange = false) => {
      overflowStreakRef.current = 0
      fallbackPollInFlightRef.current = false
      exitedLiveRef.current = false
      recoveringToSinglePageRef.current = false
      pendingRecoveryRef.current = false
      setExitedLive(false)
      updatePaginationError(null)
      clearExitedCounts()
      clearOverflowTimer()
      resetNonLiveClock()
      resetGenerationRef.current += 1
      setResetGeneration(resetGenerationRef.current)
      if (enabledRef.current && !hiddenDisconnectedRef.current) {
        unconfirmedSinceRef.current = Date.now()
      }
      awaitingStreamConfirmRef.current = false
      if (streamConfirmedRef.current) {
        streamConfirmedRef.current = false
        setStreamConfirmed(false)
      }
      if (enabledRef.current) {
        streamStatusRef.current = 'reconnecting'
        setStreamStatus('reconnecting')
      }
      invalidateGeneration()
      clearBuffers(true)
      if (!fromFilterChange) {
        setStreamResetSeq((n) => n + 1)
      }
    },
    [
      clearBuffers,
      clearExitedCounts,
      clearOverflowTimer,
      invalidateGeneration,
      resetNonLiveClock,
      updatePaginationError,
    ]
  )
  handleExplicitResetRef.current = handleExplicitReset

  useEffect(() => {
    if (lastFiltersKeyRef.current !== filtersKey) {
      lastFiltersKeyRef.current = filtersKey
      hadKeyDataRef.current = hasCurrentKeyData
      handleExplicitReset(true)
    }
  }, [filtersKey, handleExplicitReset, hasCurrentKeyData])

  const confirmedLive =
    enabled &&
    effectiveSnapshotReady &&
    !hiddenDisconnected &&
    streamStatus === 'live' &&
    streamConfirmed &&
    !handshakePending &&
    !handshakeFailed

  useEffect(() => {
    const clearNonLiveTimer = () => {
      if (nonLiveTimerRef.current !== null) {
        clearTimeout(nonLiveTimerRef.current)
        nonLiveTimerRef.current = null
      }
    }

    if (!enabled || hiddenDisconnected) {
      resetNonLiveClock()
      return
    }

    if (confirmedLive) {
      resetNonLiveClock()
      return
    }

    const now = Date.now()
    if (unconfirmedSinceRef.current === null) {
      unconfirmedSinceRef.current = now
    }
    if (nonLiveFallbackRef.current) {
      clearNonLiveTimer()
      return
    }
    const elapsed = now - unconfirmedSinceRef.current
    const remaining = NON_LIVE_POLLING_THRESHOLD_MS - elapsed
    if (remaining <= 0) {
      clearNonLiveTimer()
      nonLiveFallbackRef.current = true
      setNonLiveFallback(true)
      return
    }
    clearNonLiveTimer()
    const timerResetGen = resetGenerationRef.current
    nonLiveTimerRef.current = setTimeout(() => {
      nonLiveTimerRef.current = null
      if (
        unmountedRef.current ||
        resetGenerationRef.current !== timerResetGen
      ) {
        return
      }
      nonLiveFallbackRef.current = true
      setNonLiveFallback(true)
    }, remaining)
  }, [
    enabled,
    hiddenDisconnected,
    confirmedLive,
    effectiveSnapshotReady,
    filtersKey,
    resetGeneration,
    resetNonLiveClock,
  ])

  const handleIncomingOpsRef = useRef(handleIncomingOps)
  handleIncomingOpsRef.current = handleIncomingOps
  const invalidateGenerationRef = useRef(invalidateGeneration)
  invalidateGenerationRef.current = invalidateGeneration
  const clearBuffersRef = useRef(clearBuffers)
  clearBuffersRef.current = clearBuffers
  const clearOverflowTimerRef = useRef(clearOverflowTimer)
  clearOverflowTimerRef.current = clearOverflowTimer
  const getCacheEligibilityRef = useRef(getCacheEligibility)
  getCacheEligibilityRef.current = getCacheEligibility
  const enterExitedLiveRef = useRef(enterExitedLive)
  enterExitedLiveRef.current = enterExitedLive
  const abortActiveSnapshotRef = useRef(abortActiveSnapshot)
  abortActiveSnapshotRef.current = abortActiveSnapshot

  useEffect(() => {
    unmountedRef.current = false
    return () => {
      unmountedRef.current = true
      clearOverflowTimerRef.current()
      invalidateGenerationRef.current()
      clearBuffersRef.current(false)
      if (mobileScrollTimerRef.current !== null) {
        clearTimeout(mobileScrollTimerRef.current)
        mobileScrollTimerRef.current = null
      }
      if (hiddenTimerRef.current !== null) {
        clearTimeout(hiddenTimerRef.current)
        hiddenTimerRef.current = null
      }
      if (nonLiveTimerRef.current !== null) {
        clearTimeout(nonLiveTimerRef.current)
        nonLiveTimerRef.current = null
      }
    }
  }, [])

  const runSnapshot = useCallback(
    (gen: number, attempt: number) => {
      if (unmountedRef.current || generationRef.current !== gen) {
        return
      }
      abortActiveSnapshotRef.current()

      const snapAc = new AbortController()
      snapshotAbortRef.current = snapAc

      let timedOut = false
      let retryScheduled = false
      let localTimeout: ReturnType<typeof setTimeout> | null = null

      const clearLocalTimeout = () => {
        if (localTimeout !== null) {
          clearTimeout(localTimeout)
          if (snapshotTimeoutRef.current === localTimeout) {
            snapshotTimeoutRef.current = null
          }
          localTimeout = null
        }
      }

      const scheduleRetry = () => {
        if (
          retryScheduled ||
          unmountedRef.current ||
          generationRef.current !== gen
        ) {
          return
        }
        retryScheduled = true
        if (handshakeActiveRef.current) {
          setHandshakeFailed(true)
        }
        const delayMs = computeReconnectBackoffMs(attempt)
        const localRetryTimer = setTimeout(() => {
          if (snapshotRetryTimerRef.current === localRetryTimer) {
            snapshotRetryTimerRef.current = null
          }
          if (unmountedRef.current || generationRef.current !== gen) {
            return
          }
          runSnapshotRef.current(gen, attempt + 1)
        }, delayMs)
        snapshotRetryTimerRef.current = localRetryTimer
      }

      localTimeout = setTimeout(() => {
        const timerId = localTimeout
        localTimeout = null
        if (snapshotTimeoutRef.current === timerId) {
          snapshotTimeoutRef.current = null
        }
        timedOut = true
        snapAc.abort()
        scheduleRetry()
      }, snapshotTimeoutMsRef.current)
      snapshotTimeoutRef.current = localTimeout

      const loader =
        fetchSnapshotRef.current ??
        ((f: UsageLogFilters, sig?: AbortSignal) =>
          fetchUsageLogsPage(f, null, sig))

      void loader(filtersRef.current, snapAc.signal)
        .then((freshFirstPage) => {
          clearLocalTimeout()
          if (snapshotAbortRef.current === snapAc) {
            snapshotAbortRef.current = null
          }
          if (unmountedRef.current || generationRef.current !== gen) {
            return
          }
          if (
            timedOut ||
            snapAc.signal.aborted ||
            !freshFirstPage ||
            !Array.isArray(freshFirstPage.logs)
          ) {
            scheduleRetry()
            return
          }
          const eligibility = getCacheEligibilityRef.current()
          if (
            !recoveringToSinglePageRef.current &&
            !eligibility.eligible &&
            !eligibility.isFallbackPoll
          ) {
            enterExitedLiveRef.current()
            return
          }

          handshakeActiveRef.current = false
          recoveringToSinglePageRef.current = false
          overflowStreakRef.current = 0
          setHandshakePending(false)
          setHandshakeFailed(false)

          const partitionedLogs = partitionFirstPageLogs(freshFirstPage.logs)
          const basePage: UsageLogsBatchResult =
            partitionedLogs === freshFirstPage.logs
              ? freshFirstPage
              : { ...freshFirstPage, logs: partitionedLogs }
          const singlePageData: InfiniteData<
            UsageLogsBatchResult,
            UsageLogCursor | null
          > = {
            pages: [basePage],
            pageParams: [null],
          }

          const isHidden =
            typeof document !== 'undefined' &&
            document.visibilityState === 'hidden'
          const shouldApplyBufferedNow = !pausedRef.current && !isHidden
          const bufferedRows = shouldApplyBufferedNow
            ? Array.from(bufferRowsRef.current.values())
            : []
          const bufferedRemovals = shouldApplyBufferedNow
            ? Array.from(bufferRemovalsRef.current)
            : []
          const bufferedCursor = shouldApplyBufferedNow
            ? bufferLastIdRef.current
            : ''
          const bufferedAck = shouldApplyBufferedNow
            ? bufferLastAckRef.current
            : null

          let finalData = singlePageData
          let meta: LiveMergeMeta | null = null
          let needsSnapshotReset = false

          if (
            shouldApplyBufferedNow &&
            (bufferedRows.length > 0 || bufferedRemovals.length > 0)
          ) {
            const merged = applyLiveLogBatchWithMeta(
              singlePageData,
              bufferedRows,
              {
                allowTrim: allowTrimRef.current,
                removeKeys: bufferedRemovals,
              }
            )
            if (merged.data) finalData = merged.data
            if (merged.needsSnapshotReset) needsSnapshotReset = true
            if (
              merged.enteredKeys.length > 0 ||
              merged.settledKeys.length > 0
            ) {
              meta = {
                enteredKeys: merged.enteredKeys,
                settledKeys: merged.settledKeys,
              }
            }
          }

          capturePaginationErrorRef.current()
          cancelSupersededPollRef.current()
          isOwnCacheWriteRef.current = true
          try {
            qc.setQueryData<
              InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
            >(queryKeyRef.current, () => finalData)
          } finally {
            isOwnCacheWriteRef.current = false
          }

          if (shouldApplyBufferedNow) {
            bufferRowsRef.current.clear()
            bufferRemovalsRef.current.clear()
            bufferLastIdRef.current = ''
            bufferLastAckRef.current = null
            windowArrivalsRef.current.clear()
            setPendingCount(0)
            if (generationRef.current === gen) {
              if (bufferedCursor) cursorRef.current = bufferedCursor
              bufferedAck?.()
            }
            if (meta) onRowsAppliedRef.current?.(meta)
            if (needsSnapshotReset) {
              void refreshUsageLogsQueries(qc)
            }
          } else if (pausedRef.current && bufferRowsRef.current.size > 0) {
            setPendingCount(bufferRowsRef.current.size)
          }
        })
        .catch(() => {
          clearLocalTimeout()
          if (snapshotAbortRef.current === snapAc) {
            snapshotAbortRef.current = null
          }
          if (unmountedRef.current || generationRef.current !== gen) {
            return
          }
          scheduleRetry()
        })
    },
    [qc]
  )
  runSnapshotRef.current = runSnapshot

  useEffect(() => {
    if (!enabled || !effectiveSnapshotReady || hiddenDisconnected) {
      const preserveCursor =
        hiddenDisconnected &&
        enabled &&
        effectiveSnapshotReady &&
        lastFiltersKeyRef.current === filtersKey
      clearOverflowTimerRef.current()
      invalidateGenerationRef.current(preserveCursor)
      if (hiddenDisconnected) {
        clearBuffersRef.current(true)
      }
      if (!enabled || !effectiveSnapshotReady) {
        exitedLiveRef.current = false
        recoveringToSinglePageRef.current = false
        pendingRecoveryRef.current = false
        setExitedLive(false)
        clearExitedCounts()
      }
      if (!enabled) {
        overflowStreakRef.current = 0
        awaitingStreamConfirmRef.current = false
        if (streamConfirmedRef.current) {
          streamConfirmedRef.current = false
          setStreamConfirmed(false)
        }
        streamStatusRef.current = 'polling'
        setStreamStatus('polling')
        clearBuffersRef.current(true)
      } else if (streamStatusRef.current === 'live') {
        awaitingStreamConfirmRef.current = false
        if (streamConfirmedRef.current) {
          streamConfirmedRef.current = false
          setStreamConfirmed(false)
        }
        streamStatusRef.current = 'reconnecting'
        setStreamStatus('reconnecting')
      }
      return
    }

    {
      const eligibility = getCacheEligibilityRef.current()
      if (
        !recoveringToSinglePageRef.current &&
        !eligibility.eligible &&
        !eligibility.isFallbackPoll
      ) {
        enterExitedLiveRef.current()
      }
    }

    const controller = new AbortController()

    const stop = startStreamRef.current({
      filters: filtersRef.current,
      initialCursor: cursorRef.current || undefined,
      getCursor: () => cursorRef.current || undefined,
      signal: controller.signal,
      onStatus: (nextStatus, reason) => {
        if (controller.signal.aborted || unmountedRef.current) return
        const effectiveStatus: LiveLogsStatus =
          nextStatus === 'polling' && reason?.startsWith('transient:')
            ? 'reconnecting'
            : nextStatus
        streamStatusRef.current = effectiveStatus
        setStreamStatus(effectiveStatus)
        if (effectiveStatus === 'live') {
          if (
            (reason === 'heartbeat' || !awaitingStreamConfirmRef.current) &&
            !streamConfirmedRef.current
          ) {
            streamConfirmedRef.current = true
            setStreamConfirmed(true)
          }
        } else {
          awaitingStreamConfirmRef.current = false
          if (streamConfirmedRef.current) {
            streamConfirmedRef.current = false
            setStreamConfirmed(false)
          }
        }
        if (
          effectiveStatus === 'polling' &&
          recoveringToSinglePageRef.current &&
          !snapshotAbortRef.current &&
          !snapshotRetryTimerRef.current
        ) {
          runSnapshotRef.current(generationRef.current, 0)
        }
      },
      onConnected: ({ resumed }) => {
        if (controller.signal.aborted || unmountedRef.current) return
        awaitingStreamConfirmRef.current = true
        if (streamConfirmedRef.current) {
          streamConfirmedRef.current = false
          setStreamConfirmed(false)
        }
        cancelSupersededPollRef.current()
        if (resumed) return
        const eligibility = getCacheEligibilityRef.current()
        if (
          !recoveringToSinglePageRef.current &&
          !eligibility.eligible &&
          !eligibility.isFallbackPoll
        ) {
          enterExitedLiveRef.current()
          return
        }
        invalidateGenerationRef.current()
        clearBuffersRef.current(true)
        const gen = generationRef.current
        handshakeActiveRef.current = true
        setHandshakePending(true)
        setHandshakeFailed(false)
        runSnapshotRef.current(gen, 0)
      },
      onOps: (ops) => {
        if (controller.signal.aborted || unmountedRef.current) return
        handleIncomingOpsRef.current(ops)
      },
      onRows: (rows, nextCursor, ack) => {
        if (
          controller.signal.aborted ||
          unmountedRef.current ||
          rows.length === 0
        ) {
          return
        }
        const ops: LiveStreamOp[] = rows.map((row, idx) => ({
          kind: 'log',
          row,
          id: idx === rows.length - 1 ? nextCursor : undefined,
        }))
        handleIncomingOpsRef.current(ops, ack)
      },
      onRemove: (keys, nextCursor, ack) => {
        if (
          controller.signal.aborted ||
          unmountedRef.current ||
          keys.length === 0
        ) {
          return
        }
        const ops: LiveStreamOp[] = keys.map((key, idx) => ({
          kind: 'remove',
          key,
          id: idx === keys.length - 1 ? nextCursor : undefined,
        }))
        handleIncomingOpsRef.current(ops, ack)
      },
      onSnapshotRequired: () => {
        if (controller.signal.aborted || unmountedRef.current) return
        clearOverflowTimerRef.current()
        overflowStreakRef.current = 0
        invalidateGenerationRef.current()
        if (exitedLiveRef.current) {
          clearBuffersRef.current(false)
          return
        }
        clearBuffersRef.current(true)
        capturePaginationErrorRef.current()
        isOwnCacheWriteRef.current = true
        try {
          qc.setQueryData<
            InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
          >(queryKeyRef.current, (prev) => removeInFlightLogRows(prev))
        } finally {
          isOwnCacheWriteRef.current = false
        }
        void refreshUsageLogsQueries(qc)
      },
    })

    return () => {
      controller.abort()
      stop()
      const preserveCursor =
        hiddenDisconnectedRef.current &&
        enabledRef.current &&
        snapshotReadyRef.current &&
        lastFiltersKeyRef.current === filtersKey
      invalidateGenerationRef.current(preserveCursor)
      if (preserveCursor) {
        clearBuffersRef.current(true)
      }
      clearScheduledFlush()
    }
  }, [
    enabled,
    effectiveSnapshotReady,
    hiddenDisconnected,
    filtersKey,
    qc,
    streamResetSeq,
    clearExitedCounts,
    clearScheduledFlush,
  ])

  const clearFocusAndSelectionInside = useCallback(
    (el: HTMLDivElement | null) => {
      if (
        el &&
        typeof document !== 'undefined' &&
        document.activeElement &&
        el.contains(document.activeElement)
      ) {
        const active = document.activeElement as { blur?: () => void }
        active.blur?.()
      }
      setFocusWithin(false)
      if (el && isSelectionInside(el)) {
        try {
          window.getSelection?.()?.removeAllRanges?.()
        } catch {
          // ignore
        }
      }
      setHasSelection(false)
    },
    []
  )

  const flush = useCallback(() => {
    if (unmountedRef.current) return
    const el = activeScrollElRef.current ?? scrollRef.current
    resetScrollTop(el)
    setScrolledPastHalfRow(false)
    setMobileScrolling(false)
    setManualPaused(false)
    clearFocusAndSelectionInside(el)
    burstingRef.current = false
    calmWindowsRef.current = 0
    setBursting(false)
    clearScheduledFlush()

    if (exitedLiveRef.current || !getCacheEligibility().eligible) {
      requestRecoveryToSinglePage()
      return
    }

    flushRafIdRef.current = requestAnimationFrame(() => {
      flushRafIdRef.current = null
      if (unmountedRef.current) return
      commitBufferToCache()
    })
  }, [
    clearFocusAndSelectionInside,
    clearScheduledFlush,
    commitBufferToCache,
    getCacheEligibility,
    requestRecoveryToSinglePage,
    scrollRef,
  ])

  const setPaused = useCallback(
    (paused: boolean) => {
      if (paused) {
        setManualPaused(true)
        return
      }
      setManualPaused(false)
      const el = activeScrollElRef.current ?? scrollRef.current
      if (el && el.scrollTop > 0) {
        resetScrollTop(el)
      }
      setScrolledPastHalfRow(false)
      setMobileScrolling(false)
      clearFocusAndSelectionInside(el)
      if (exitedLiveRef.current || !getCacheEligibility().eligible) {
        resetScrollTop(el)
        burstingRef.current = false
        calmWindowsRef.current = 0
        setBursting(false)
        clearScheduledFlush()
        requestRecoveryToSinglePage()
      }
    },
    [
      clearFocusAndSelectionInside,
      clearScheduledFlush,
      getCacheEligibility,
      requestRecoveryToSinglePage,
      scrollRef,
    ]
  )

  const retryLogs = useCallback(
    (actions: { refetch: () => void; fetchNextPage: () => void }) => {
      const state = qc.getQueryState?.(queryKeyRef.current)
      const isPaginationFailure =
        paginationErrorRef.current !== null ||
        (state?.error != null && isForwardPaginationState(state))
      if (isPaginationFailure) {
        actions.fetchNextPage()
      } else {
        actions.refetch()
      }
    },
    [qc]
  )

  const liveActive =
    enabled &&
    effectiveSnapshotReady &&
    !hiddenDisconnected &&
    streamStatus === 'live' &&
    !handshakeFailed &&
    !nonLiveFallback

  const pollingFallback =
    !enabled || streamStatus === 'polling' || nonLiveFallback

  let status: LiveLogsStatus
  if (!enabled) {
    status = 'polling'
  } else if (streamStatus === 'polling' || nonLiveFallback) {
    status = 'polling'
  } else if (
    streamStatus === 'reconnecting' ||
    handshakePending ||
    !effectiveSnapshotReady
  ) {
    status = 'reconnecting'
  } else if (isPaused || exitedLive) {
    status = 'paused'
  } else {
    status = 'live'
  }

  let pauseReason: LivePauseReason | null = null
  if (status === 'paused') {
    if (manualPaused) {
      pauseReason = 'manual'
    } else if (exitedLive) {
      pauseReason = 'multi-page'
    } else if (detailOpen) {
      pauseReason = 'detail'
    } else if (scrolledPastHalfRow || mobileScrolling) {
      pauseReason = 'scrolled'
    } else if (hasSelection) {
      pauseReason = 'selection'
    } else if (focusWithin) {
      pauseReason = 'focus'
    }
  }

  return {
    status,
    bursting: status === 'live' && bursting,
    pendingCount,
    stale,
    paused: isPaused,
    pauseReason,
    scrolledPastHalfRow,
    flush,
    setPaused,
    liveActive,
    pollingFallback,
    paginationError,
    retryLogs,
  }
}
