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
  HOVER_RELEASE_GRACE_MS,
  MAX_PAUSED_BUFFER,
  MOBILE_BATCH_WINDOW_MS,
  applyLiveLogBatchWithMeta,
  removeInFlightLogRows,
  shouldPreserveExistingLogRow,
  type LiveMergeMeta,
} from './live-merge'
import {
  computeReconnectBackoffMs,
  startUsageLogsStream,
  type LiveLogsStatus,
} from './live-stream'
import { logRowKey } from './log-display'
import {
  fetchUsageLogsPage,
  mergeFirstUsageLogsPage,
  refreshUsageLogsQueries,
} from './queries'

export type { LiveLogsStatus } from './live-stream'

export type UseLiveUsageLogsOptions = {
  filters: UsageLogFilters
  /** 总开关：index.tsx 的「实时更新」Switch。 */
  enabled: boolean
  /** 快照是否就绪（query.data && !query.isPlaceholderData）；未就绪不连接。 */
  snapshotReady: boolean
  /** 列表分页/拉取是否进行中（配合 QueryClient.getQueryState 防止并发翻页覆盖 SSE 写入）。 */
  isFetching?: boolean
  /** 写入目标，= usageLogsBatchQueryOptions(...).queryKey。 */
  queryKey: readonly unknown[]
  /** 暂停判定所需的滚动容器 ref。 */
  scrollRef: React.RefObject<HTMLDivElement | null>
  /** 可选直接元素引用，便于滚动容器异步挂载或全屏切换时重新绑定监听。 */
  scrollElement?: HTMLDivElement | null
  /** 当前行高（用于半行滚动阈值判定 `scrollTop > rowHeight / 2`）。 */
  rowHeight?: number
  /** 是否移动端（合帧窗 400ms、用滚动速度替代 hover 暂停）。 */
  isMobile?: boolean
  /** 详情弹窗是否打开。 */
  detailOpen: boolean
  /** 本批新入场或终态转换的行键回调（供表格直接写 DOM 属性，不触发 React 重渲）。 */
  onRowsApplied?: (meta: LiveMergeMeta) => void
  /** 可选注入流启动函数（便于单测）。 */
  startStream?: typeof startUsageLogsStream
  /** 可选注入首连快照拉取函数（便于单测）。 */
  fetchSnapshot?: (filters: UsageLogFilters) => Promise<UsageLogsBatchResult>
}

export type UseLiveUsageLogsResult = {
  status: LiveLogsStatus
  /** 突发熔断中（status 仍为 live）。 */
  bursting: boolean
  /** 暂停期间累积、尚未插入的条数。 */
  pendingCount: number
  /** 缓冲超过 300 溢出，flush 时走重拉快照。 */
  stale: boolean
  /** 是否处于手动或自动暂停。 */
  paused: boolean
  /** 是否已向下滚动超过半行。 */
  scrolledPastHalfRow: boolean
  /** 回顶 + flush 缓冲。由合并后的浮动按钮调用。 */
  flush: () => void
  /** 用户手动暂停 / 恢复。 */
  setPaused: (paused: boolean) => void
  /** 供表格与查询关掉轮询（SSE 健康连接且握手完成时为 true）。 */
  liveActive: boolean
  /** 翻页失败后即使 SSE 写入覆盖了 query.error，也单独保留供界面展示的分页错误。 */
  paginationError: Error | null
}

type PendingAckEntry = {
  cursor?: string
  ack?: () => void
  gen: number
}

const MOBILE_SCROLL_IDLE_MS = 300
const DEFAULT_ROW_HEIGHT = 36
const OVERFLOW_REHANDSHAKE_MIN_INTERVAL_MS = 1000
const FALLBACK_ACK_KEY = '__latest__'

function recordCompactedAck(
  target: Map<string, PendingAckEntry>,
  keys: readonly string[],
  entry: PendingAckEntry
): void {
  if (keys.length === 0) {
    target.delete(FALLBACK_ACK_KEY)
    target.set(FALLBACK_ACK_KEY, entry)
    return
  }
  for (const key of keys) {
    target.delete(key)
    target.set(key, entry)
  }
}

function mergeCompactedAcks(
  target: Map<string, PendingAckEntry>,
  source: ReadonlyMap<string, PendingAckEntry>
): void {
  for (const [key, entry] of source) {
    target.delete(key)
    target.set(key, entry)
  }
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

function isElementHovered(el: HTMLDivElement): boolean {
  if (typeof el.matches !== 'function') return false
  try {
    return el.matches(':hover')
  } catch {
    return false
  }
}

function isElementFocusedWithin(el: HTMLDivElement): boolean {
  if (typeof document === 'undefined' || !document.activeElement) return false
  return el.contains(document.activeElement)
}

function resetScrollTop(el: HTMLDivElement | null): void {
  if (el) {
    el.scrollTop = 0
  }
}

/** 按到达顺序写入同一个 Map，且保证终态（inFlight=false）不被进行中帧回退。 */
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
    onRowsApplied,
    startStream = startUsageLogsStream,
    fetchSnapshot,
  } = options

  const qc = useQueryClient()

  const [streamStatus, setStreamStatus] = useState<LiveLogsStatus>('polling')
  const [handshakePending, setHandshakePending] = useState(false)
  const [bursting, setBursting] = useState(false)
  const [pendingCount, setPendingCount] = useState(0)
  const [stale, setStale] = useState(false)
  const [manualPaused, setManualPaused] = useState(false)
  const [scrolledPastHalfRow, setScrolledPastHalfRow] = useState(false)
  const [mobileScrolling, setMobileScrolling] = useState(false)
  const [focusWithin, setFocusWithin] = useState(false)
  const [hovered, setHovered] = useState(false)
  const [hasSelection, setHasSelection] = useState(false)
  const [hiddenDisconnected, setHiddenDisconnected] = useState(false)
  const [streamResetSeq, setStreamResetSeq] = useState(0)
  const [paginationError, setPaginationError] = useState<Error | null>(null)

  const queryKeyRef = useRef(queryKey)
  queryKeyRef.current = queryKey
  const queryKeyHash = JSON.stringify(queryKey)
  const queryKeyHashRef = useRef(queryKeyHash)
  queryKeyHashRef.current = queryKeyHash
  const filtersRef = useRef(filters)
  filtersRef.current = filters
  const onRowsAppliedRef = useRef(onRowsApplied)
  onRowsAppliedRef.current = onRowsApplied
  const isMobileRef = useRef(isMobile)
  isMobileRef.current = isMobile
  const isFetchingRef = useRef(isFetching)
  isFetchingRef.current = isFetching
  const fetchSnapshotRef = useRef(fetchSnapshot)
  fetchSnapshotRef.current = fetchSnapshot

  const unmountedRef = useRef(false)
  const isOwnCacheWriteRef = useRef(false)

  /** 仅在批次成功写入 query 缓存后由 ACK 推进的续传游标。 */
  const cursorRef = useRef('')

  /** 每次无游标握手/溢出重置递增的逻辑代次；ACK 与待合入批次仅针对当前代生效。 */
  const liveGenerationRef = useRef(0)

  /** 单一按到达顺序维护的未提交行队列（合并 pending 与 paused，避免跨暂停边界乱序覆盖）。 */
  const bufferedRowsRef = useRef<Map<string, UsageLogRow>>(new Map())
  /** 待删除的行键集合（来自 `event: remove`，与 `bufferedRowsRef` 同批次原子落盘）。 */
  const bufferedRemovalsRef = useRef<Set<string>>(new Set())
  /** 按行键压缩的待 ACK 映射：同键只保留最新游标，避免高频单键 ACK 无限积压。 */
  const bufferedAcksRef = useRef<Map<string, PendingAckEntry>>(new Map())
  const windowArrivalsRef = useRef<Set<string>>(new Set())

  /** 握手期间的独立代次缓冲（每次握手分配新 generation，上限 MAX_PAUSED_BUFFER）。 */
  const handshakeGenerationRef = useRef(0)
  const handshakeAppliedGenRef = useRef(0)
  const handshakeBufferingRef = useRef(false)
  const handshakeInFlightRef = useRef(false)
  const handshakeOverflowedRef = useRef(false)
  const handshakeOverflowAttemptRef = useRef(0)
  const handshakeBufferRef = useRef<Map<string, UsageLogRow>>(new Map())
  const handshakeRemovalsRef = useRef<Set<string>>(new Set())
  const handshakeAcksRef = useRef<Map<string, PendingAckEntry>>(new Map())
  const handshakeRetryTimerRef = useRef<ReturnType<typeof setTimeout> | null>(
    null
  )
  const deferredHandshakeRef = useRef<{
    gen: number
    page: UsageLogsBatchResult
    scheduleOverflowFollowup?: () => void
  } | null>(null)

  /** 溢出后单飞限流重握手状态。 */
  const overflowRehandshakeInFlightRef = useRef(false)
  const overflowRehandshakeTimerRef = useRef<ReturnType<
    typeof setTimeout
  > | null>(null)
  const lastOverflowRehandshakeAtRef = useRef(-Infinity)
  const overflowStreakRef = useRef(0)

  const staleRef = useRef(false)
  const overflowCountRef = useRef(0)
  const burstingRef = useRef(false)
  const calmWindowsRef = useRef(0)
  const lastFlushAtRef = useRef(-Infinity)

  const rafIdRef = useRef<number | null>(null)
  const flushRafIdRef = useRef<number | null>(null)
  const batchTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const burstCheckTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const hoverGraceTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const mobileScrollTimerRef = useRef<ReturnType<typeof setTimeout> | null>(
    null
  )
  const hiddenTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)

  const autoPaused =
    scrolledPastHalfRow ||
    mobileScrolling ||
    focusWithin ||
    hovered ||
    hasSelection ||
    detailOpen
  const isPaused = manualPaused || autoPaused
  const pausedRef = useRef(isPaused)
  pausedRef.current = isPaused

  const filtersKey = JSON.stringify(filters)

  const isQueryFetching = useCallback(() => {
    if (isFetchingRef.current) return true
    const state = qc.getQueryState?.(queryKeyRef.current)
    return Boolean(
      state && state.fetchStatus != null && state.fetchStatus !== 'idle'
    )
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

  const clearOverflowRehandshakeState = useCallback(() => {
    if (overflowRehandshakeTimerRef.current !== null) {
      clearTimeout(overflowRehandshakeTimerRef.current)
      overflowRehandshakeTimerRef.current = null
    }
    overflowRehandshakeInFlightRef.current = false
  }, [])

  const clearHandshakeState = useCallback((invalidateGeneration: boolean) => {
    if (invalidateGeneration) {
      handshakeGenerationRef.current += 1
      liveGenerationRef.current += 1
    }
    if (handshakeRetryTimerRef.current !== null) {
      clearTimeout(handshakeRetryTimerRef.current)
      handshakeRetryTimerRef.current = null
    }
    handshakeBufferingRef.current = false
    handshakeInFlightRef.current = false
    handshakeOverflowedRef.current = false
    handshakeOverflowAttemptRef.current = 0
    handshakeBufferRef.current.clear()
    handshakeRemovalsRef.current.clear()
    handshakeAcksRef.current.clear()
    deferredHandshakeRef.current = null
    setHandshakePending(false)
  }, [])

  const capturePaginationErrorBeforeCacheWrite = useCallback(() => {
    const prevState = qc.getQueryState?.(queryKeyRef.current)
    if (prevState?.error != null && prevState.data != null) {
      const err =
        prevState.error instanceof Error
          ? prevState.error
          : new Error(String(prevState.error))
      setPaginationError(err)
    }
  }, [qc])

  const acknowledgeEntries = useCallback(
    (entries: Iterable<PendingAckEntry>) => {
      const currentGen = liveGenerationRef.current
      const calledAcks = new Set<() => void>()
      let latestCursor: string | undefined
      for (const entry of entries) {
        if (entry.gen !== currentGen) continue
        if (entry.cursor) latestCursor = entry.cursor
        if (entry.ack && !calledAcks.has(entry.ack)) {
          calledAcks.add(entry.ack)
          entry.ack()
        }
      }
      if (latestCursor) {
        cursorRef.current = latestCursor
      }
    },
    []
  )

  const commitRowsToCache = useCallback(
    (
      rows: readonly UsageLogRow[],
      allowTrim: boolean,
      acks: Iterable<PendingAckEntry>,
      removeKeys?: readonly string[]
    ): boolean => {
      if (unmountedRef.current) return false
      if (rows.length === 0 && (!removeKeys || removeKeys.length === 0)) {
        return true
      }
      if (isQueryFetching()) return false

      let applied = false
      let needsSnapshotReset = false
      let meta: LiveMergeMeta | null = null

      capturePaginationErrorBeforeCacheWrite()
      isOwnCacheWriteRef.current = true
      try {
        qc.setQueryData<
          InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
        >(queryKeyRef.current, (prev) => {
          if (!prev || prev.pages.length === 0) {
            return prev
          }
          applied = true
          const result = applyLiveLogBatchWithMeta(prev, rows, {
            allowTrim,
            removeKeys,
          })
          if (result.needsSnapshotReset) {
            needsSnapshotReset = true
          }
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

      acknowledgeEntries(acks)

      if (meta) {
        onRowsAppliedRef.current?.(meta)
      }
      if (needsSnapshotReset) {
        void refreshUsageLogsQueries(qc)
      }
      return true
    },
    [
      acknowledgeEntries,
      capturePaginationErrorBeforeCacheWrite,
      isQueryFetching,
      qc,
    ]
  )

  const resetBuffersAndCounts = useCallback(() => {
    clearScheduledFlush()
    bufferedRowsRef.current.clear()
    bufferedRemovalsRef.current.clear()
    bufferedAcksRef.current.clear()
    windowArrivalsRef.current.clear()
    staleRef.current = false
    overflowCountRef.current = 0
    burstingRef.current = false
    calmWindowsRef.current = 0
    setStale(false)
    setBursting(false)
    setPendingCount(0)
  }, [clearScheduledFlush])

  const scheduleOverflowRehandshake = useCallback(() => {
    cursorRef.current = ''
    liveGenerationRef.current += 1
    if (unmountedRef.current) return
    if (
      overflowRehandshakeInFlightRef.current ||
      overflowRehandshakeTimerRef.current !== null ||
      handshakeBufferingRef.current
    ) {
      return
    }

    const triggerNow = () => {
      if (unmountedRef.current) return
      lastOverflowRehandshakeAtRef.current = Date.now()
      overflowStreakRef.current += 1
      overflowRehandshakeInFlightRef.current = true
      cursorRef.current = ''
      liveGenerationRef.current += 1
      resetBuffersAndCounts()
      setStreamResetSeq((n) => n + 1)
    }

    const elapsed = Date.now() - lastOverflowRehandshakeAtRef.current
    const throttleRemaining = Math.max(
      0,
      OVERFLOW_REHANDSHAKE_MIN_INTERVAL_MS - elapsed
    )
    const backoffDelay =
      overflowStreakRef.current > 0
        ? computeReconnectBackoffMs(overflowStreakRef.current - 1)
        : 0
    const delayMs = Math.max(throttleRemaining, backoffDelay)

    if (delayMs > 0) {
      overflowRehandshakeTimerRef.current = setTimeout(() => {
        overflowRehandshakeTimerRef.current = null
        triggerNow()
      }, delayMs)
      return
    }

    triggerNow()
  }, [resetBuffersAndCounts])

  const commitBufferedOrReload = useCallback(() => {
    if (unmountedRef.current) return
    // 分页/列表请求进行中（含离线 paused）时暂存批次，等请求归 idle 后再合并与 ACK，避免响应回写覆盖 SSE。
    if (isQueryFetching()) {
      return
    }
    if (handshakeBufferingRef.current) {
      return
    }
    if (staleRef.current) {
      staleRef.current = false
      overflowCountRef.current = 0
      bufferedRowsRef.current.clear()
      bufferedRemovalsRef.current.clear()
      bufferedAcksRef.current.clear()
      windowArrivalsRef.current.clear()
      setStale(false)
      setPendingCount(0)
      void refreshUsageLogsQueries(qc)
      scheduleOverflowRehandshake()
      return
    }
    if (
      bufferedRowsRef.current.size === 0 &&
      bufferedRemovalsRef.current.size === 0
    ) {
      bufferedAcksRef.current.clear()
      setPendingCount(0)
      return
    }
    const batch = Array.from(bufferedRowsRef.current.values())
    const removals = Array.from(bufferedRemovalsRef.current)
    const acks = Array.from(bufferedAcksRef.current.values())
    const committed = commitRowsToCache(batch, true, acks, removals)
    if (committed) {
      bufferedRowsRef.current.clear()
      bufferedRemovalsRef.current.clear()
      bufferedAcksRef.current.clear()
      windowArrivalsRef.current.clear()
      setPendingCount(0)
    }
  }, [commitRowsToCache, isQueryFetching, qc, scheduleOverflowRehandshake])

  const scheduleFlushRef = useRef<() => void>(() => {})

  const scheduleBurstCheck = useCallback((windowMs: number) => {
    if (burstCheckTimerRef.current !== null) return
    burstCheckTimerRef.current = setTimeout(() => {
      burstCheckTimerRef.current = null
      scheduleFlushRef.current()
    }, windowMs)
  }, [])

  const runFlushWindow = useCallback(() => {
    if (unmountedRef.current || handshakeBufferingRef.current) return
    const windowMs = isMobileRef.current
      ? MOBILE_BATCH_WINDOW_MS
      : BATCH_WINDOW_MS

    if (pausedRef.current) {
      const count = staleRef.current
        ? overflowCountRef.current
        : bufferedRowsRef.current.size
      if (count > 0) {
        setPendingCount(count)
      }
      return
    }

    if (
      typeof document !== 'undefined' &&
      document.visibilityState === 'hidden'
    ) {
      return
    }

    // 并发分页期间延后提交，等待 queryCache/isFetching 归 idle 后再合并与 ACK。
    if (isQueryFetching()) {
      return
    }

    if (staleRef.current && !burstingRef.current) {
      commitBufferedOrReload()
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
      bufferedRowsRef.current.size === 0 &&
      bufferedRemovalsRef.current.size === 0 &&
      !staleRef.current &&
      !burstingRef.current
    ) {
      return
    }

    lastFlushAtRef.current = now
    windowArrivalsRef.current.clear()

    if (windowArrivalCount > BURST_THRESHOLD) {
      burstingRef.current = true
      calmWindowsRef.current = 0
      setBursting(true)
      setPendingCount(
        staleRef.current
          ? overflowCountRef.current
          : bufferedRowsRef.current.size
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
        commitBufferedOrReload()
      } else {
        scheduleBurstCheck(windowMs)
      }
      return
    }

    commitBufferedOrReload()
  }, [commitBufferedOrReload, isQueryFetching, scheduleBurstCheck])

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

  const enqueueIncomingRows = useCallback(
    (
      rows: readonly UsageLogRow[],
      ackSource?: PendingAckEntry | Map<string, PendingAckEntry>,
      removeKeys?: readonly string[]
    ) => {
      if (
        unmountedRef.current ||
        (rows.length === 0 && (!removeKeys || removeKeys.length === 0))
      ) {
        return
      }

      if (staleRef.current) {
        overflowCountRef.current += rows.length
        if (pausedRef.current || burstingRef.current) {
          setPendingCount(overflowCountRef.current)
        }
        return
      }

      const touchedKeys: string[] = []
      if (removeKeys && removeKeys.length > 0) {
        for (const key of removeKeys) {
          if (!key) continue
          bufferedRowsRef.current.delete(key)
          bufferedRemovalsRef.current.add(key)
          touchedKeys.push(key)
        }
      }
      for (const row of rows) {
        const key = upsertRowPreservingTerminal(bufferedRowsRef.current, row)
        if (key) {
          bufferedRemovalsRef.current.delete(key)
          touchedKeys.push(key)
          windowArrivalsRef.current.add(key)
        }
      }

      if (ackSource) {
        if (ackSource instanceof Map) {
          mergeCompactedAcks(bufferedAcksRef.current, ackSource)
        } else {
          recordCompactedAck(bufferedAcksRef.current, touchedKeys, ackSource)
        }
      }

      // 无论暂停、高频还是后台隐藏，缓冲区都受 MAX_PAUSED_BUFFER 上限约束：
      // - 暂停或后台隐藏时清游标并标 stale，恢复时重拉首页并单飞重握手；
      // - 活跃前台溢出时立即清游标、单飞并限流发起无游标重握手，避免相同旧游标反复重放。
      if (
        bufferedRowsRef.current.size + bufferedRemovalsRef.current.size >
        MAX_PAUSED_BUFFER
      ) {
        const isHidden =
          typeof document !== 'undefined' &&
          document.visibilityState === 'hidden'
        if (pausedRef.current || isHidden) {
          cursorRef.current = ''
          liveGenerationRef.current += 1
          staleRef.current = true
          overflowCountRef.current =
            bufferedRowsRef.current.size + bufferedRemovalsRef.current.size
          bufferedRowsRef.current.clear()
          bufferedRemovalsRef.current.clear()
          bufferedAcksRef.current.clear()
          windowArrivalsRef.current.clear()
          setStale(true)
          if (pausedRef.current || burstingRef.current) {
            setPendingCount(overflowCountRef.current)
          }
          return
        }
        resetBuffersAndCounts()
        scheduleOverflowRehandshake()
        return
      }

      if (pausedRef.current || burstingRef.current) {
        setPendingCount(bufferedRowsRef.current.size)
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
    [resetBuffersAndCounts, scheduleFlush, scheduleOverflowRehandshake]
  )

  const finishHandshake = useCallback(
    (
      handshakeGen: number,
      freshFirstPage: UsageLogsBatchResult,
      scheduleOverflowFollowup?: () => void
    ) => {
      if (unmountedRef.current) return
      const isCurrentGen = handshakeGenerationRef.current === handshakeGen
      if (handshakeGen > handshakeAppliedGenRef.current) {
        handshakeAppliedGenRef.current = handshakeGen
        capturePaginationErrorBeforeCacheWrite()
        isOwnCacheWriteRef.current = true
        try {
          qc.setQueryData<
            InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
          >(queryKeyRef.current, (prev) =>
            mergeFirstUsageLogsPage(prev, freshFirstPage)
          )
        } finally {
          isOwnCacheWriteRef.current = false
        }
      }
      if (!isCurrentGen) return
      deferredHandshakeRef.current = null
      if (handshakeOverflowedRef.current) {
        handshakeBufferRef.current.clear()
        handshakeRemovalsRef.current.clear()
        handshakeAcksRef.current.clear()
        scheduleOverflowFollowup?.()
        return
      }
      handshakeBufferingRef.current = false
      handshakeInFlightRef.current = false
      handshakeOverflowAttemptRef.current = 0
      overflowRehandshakeInFlightRef.current = false
      overflowStreakRef.current = 0
      setHandshakePending(false)
      const buffered = Array.from(handshakeBufferRef.current.values())
      const removals = Array.from(handshakeRemovalsRef.current)
      const acks = new Map(handshakeAcksRef.current)
      handshakeBufferRef.current.clear()
      handshakeRemovalsRef.current.clear()
      handshakeAcksRef.current.clear()
      if (buffered.length > 0 || removals.length > 0) {
        enqueueIncomingRows(buffered, acks, removals)
      }
    },
    [capturePaginationErrorBeforeCacheWrite, enqueueIncomingRows, qc]
  )

  const drainAfterQueryIdle = useCallback(() => {
    if (unmountedRef.current || isQueryFetching()) return
    if (deferredHandshakeRef.current) {
      const { gen, page, scheduleOverflowFollowup } =
        deferredHandshakeRef.current
      finishHandshake(gen, page, scheduleOverflowFollowup)
      return
    }
    if (
      !handshakeBufferingRef.current &&
      !pausedRef.current &&
      (typeof document === 'undefined' || document.visibilityState !== 'hidden')
    ) {
      if (burstingRef.current) {
        if (burstCheckTimerRef.current === null) {
          const windowMs = isMobileRef.current
            ? MOBILE_BATCH_WINDOW_MS
            : BATCH_WINDOW_MS
          scheduleBurstCheck(windowMs)
        }
      } else if (
        bufferedRowsRef.current.size > 0 ||
        bufferedRemovalsRef.current.size > 0 ||
        staleRef.current
      ) {
        scheduleFlush()
      }
    }
  }, [finishHandshake, isQueryFetching, scheduleBurstCheck, scheduleFlush])

  // 订阅 QueryCache 变化与外部 isFetching 状态：
  // 1) 翻页请求归 idle 后立即合并暂存的 SSE 批次并 ACK（或重启被翻页中断的熔断冷却计时）；
  // 2) 监听分页失败与重试结果，维护独立 paginationError。
  useEffect(() => {
    const cache = qc.getQueryCache?.()
    if (!cache || typeof cache.subscribe !== 'function') return
    return cache.subscribe((event?: unknown) => {
      if (unmountedRef.current) return
      const ev = event as
        | {
            type?: string
            query?: { queryKey?: unknown }
            action?: { type?: string }
          }
        | undefined
      if (ev?.query?.queryKey !== undefined) {
        let sameKey = false
        try {
          sameKey =
            JSON.stringify(ev.query.queryKey) === queryKeyHashRef.current
        } catch {
          sameKey = false
        }
        if (sameKey) {
          if (ev.type === 'removed') {
            setPaginationError(null)
          } else if (ev.type === 'updated') {
            const actionType = ev.action?.type
            if (actionType === 'fetch' || actionType === 'invalidate') {
              setPaginationError(null)
            } else if (
              actionType === 'success' &&
              !isOwnCacheWriteRef.current
            ) {
              setPaginationError(null)
            } else if (actionType === 'error') {
              capturePaginationErrorBeforeCacheWrite()
            }
          }
        }
      }
      drainAfterQueryIdle()
    })
  }, [qc, capturePaginationErrorBeforeCacheWrite, drainAfterQueryIdle])

  const prevIsFetchingRef = useRef(isFetching)
  useEffect(() => {
    const wasFetching = prevIsFetchingRef.current
    prevIsFetchingRef.current = isFetching
    if (wasFetching && !isFetching) {
      drainAfterQueryIdle()
    }
  }, [isFetching, drainAfterQueryIdle])

  // 暂停状态切换：进入暂停时同步待插入计数；恢复时若处于 bursting 则重启冷却计时，否则下一帧合入。
  const prevPausedRef = useRef(isPaused)
  useEffect(() => {
    const wasPaused = prevPausedRef.current
    prevPausedRef.current = isPaused

    if (!wasPaused && isPaused) {
      const count = staleRef.current
        ? overflowCountRef.current
        : bufferedRowsRef.current.size
      if (count > 0) {
        setPendingCount(count)
      }
      return
    }

    if (wasPaused && !isPaused) {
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
        bufferedRowsRef.current.size > 0 ||
        bufferedRemovalsRef.current.size > 0
      ) {
        const frame = requestAnimationFrame(() => {
          if (!pausedRef.current && !burstingRef.current) {
            commitBufferedOrReload()
          }
        })
        return () => cancelAnimationFrame(frame)
      }
    }
  }, [isPaused, commitBufferedOrReload, scheduleBurstCheck])

  // 绑定滚动、聚焦、悬停、文字选区监听；换绑容器时重新采样，避免取消宽限计时后标记残留导致永久暂停。
  const activeScrollElRef = useRef<HTMLDivElement | null>(null)
  useEffect(() => {
    const el = scrollElement ?? scrollRef.current
    activeScrollElRef.current = el

    if (!el) {
      setScrolledPastHalfRow(false)
      setMobileScrolling(false)
      setFocusWithin(false)
      setHovered(false)
      setHasSelection(false)
      return
    }

    const halfRow = rowHeight / 2

    // 换绑容器时对所有容器态暂停标记重新采样。
    setScrolledPastHalfRow(el.scrollTop > halfRow)
    setMobileScrolling(false)
    setFocusWithin(isElementFocusedWithin(el))
    setHovered(!isMobile && isElementHovered(el))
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

    const onFocusIn = () => setFocusWithin(true)
    const onFocusOut = (event: FocusEvent) => {
      const nextTarget = event.relatedTarget as Node | null
      if (!nextTarget || !el.contains(nextTarget)) {
        setFocusWithin(false)
      }
    }

    const onPointerEnter = () => {
      if (isMobile) return
      if (hoverGraceTimerRef.current !== null) {
        clearTimeout(hoverGraceTimerRef.current)
        hoverGraceTimerRef.current = null
      }
      setHovered(true)
    }
    const onPointerLeave = () => {
      if (isMobile) return
      if (hoverGraceTimerRef.current !== null) {
        clearTimeout(hoverGraceTimerRef.current)
      }
      hoverGraceTimerRef.current = setTimeout(() => {
        hoverGraceTimerRef.current = null
        setHovered(false)
      }, HOVER_RELEASE_GRACE_MS)
    }

    const onSelectionChange = () => {
      setHasSelection(isSelectionInside(el))
    }

    el.addEventListener('scroll', onScroll, { passive: true })
    el.addEventListener('focusin', onFocusIn)
    el.addEventListener('focusout', onFocusOut)
    if (!isMobile) {
      el.addEventListener('pointerenter', onPointerEnter)
      el.addEventListener('pointerleave', onPointerLeave)
    }
    if (typeof document !== 'undefined') {
      document.addEventListener('selectionchange', onSelectionChange)
    }

    return () => {
      el.removeEventListener('scroll', onScroll)
      el.removeEventListener('focusin', onFocusIn)
      el.removeEventListener('focusout', onFocusOut)
      if (!isMobile) {
        el.removeEventListener('pointerenter', onPointerEnter)
        el.removeEventListener('pointerleave', onPointerLeave)
      }
      if (typeof document !== 'undefined') {
        document.removeEventListener('selectionchange', onSelectionChange)
      }
      if (hoverGraceTimerRef.current !== null) {
        clearTimeout(hoverGraceTimerRef.current)
        hoverGraceTimerRef.current = null
      }
      if (mobileScrollTimerRef.current !== null) {
        clearTimeout(mobileScrollTimerRef.current)
        mobileScrollTimerRef.current = null
      }
      if (activeScrollElRef.current === el) {
        activeScrollElRef.current = null
      }
    }
  }, [scrollRef, scrollElement, snapshotReady, rowHeight, isMobile])

  // 页签可见性：隐藏超过 30s 断开连接（保留已 ACK 游标），恢复可见时续传并 flush 累积帧或重载 stale。
  useEffect(() => {
    if (typeof document === 'undefined') return
    const onVisibilityChange = () => {
      if (document.visibilityState === 'hidden') {
        if (hiddenTimerRef.current !== null) {
          clearTimeout(hiddenTimerRef.current)
        }
        hiddenTimerRef.current = setTimeout(() => {
          hiddenTimerRef.current = null
          setHiddenDisconnected(true)
        }, HIDDEN_DISCONNECT_MS)
      } else {
        if (hiddenTimerRef.current !== null) {
          clearTimeout(hiddenTimerRef.current)
          hiddenTimerRef.current = null
        }
        setHiddenDisconnected(false)
        if (!pausedRef.current) {
          if (burstingRef.current) {
            calmWindowsRef.current = 0
            windowArrivalsRef.current.clear()
            scheduleBurstCheck(
              isMobileRef.current ? MOBILE_BATCH_WINDOW_MS : BATCH_WINDOW_MS
            )
          } else if (
            bufferedRowsRef.current.size > 0 ||
            bufferedRemovalsRef.current.size > 0 ||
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
  }, [scheduleBurstCheck, scheduleFlush])

  // 筛选变化时清空游标、握手、分页错误与缓冲，准备重新握手。
  const lastFiltersKeyRef = useRef(filtersKey)
  useEffect(() => {
    if (lastFiltersKeyRef.current !== filtersKey) {
      lastFiltersKeyRef.current = filtersKey
      cursorRef.current = ''
      overflowStreakRef.current = 0
      setPaginationError(null)
      clearOverflowRehandshakeState()
      clearHandshakeState(true)
      resetBuffersAndCounts()
    }
  }, [
    filtersKey,
    clearHandshakeState,
    clearOverflowRehandshakeState,
    resetBuffersAndCounts,
  ])

  const startStreamRef = useRef(startStream)
  startStreamRef.current = startStream
  const enqueueIncomingRowsRef = useRef(enqueueIncomingRows)
  enqueueIncomingRowsRef.current = enqueueIncomingRows
  const resetBuffersAndCountsRef = useRef(resetBuffersAndCounts)
  resetBuffersAndCountsRef.current = resetBuffersAndCounts
  const clearScheduledFlushRef = useRef(clearScheduledFlush)
  clearScheduledFlushRef.current = clearScheduledFlush
  const clearHandshakeStateRef = useRef(clearHandshakeState)
  clearHandshakeStateRef.current = clearHandshakeState
  const clearOverflowRehandshakeStateRef = useRef(clearOverflowRehandshakeState)
  clearOverflowRehandshakeStateRef.current = clearOverflowRehandshakeState
  const finishHandshakeRef = useRef(finishHandshake)
  finishHandshakeRef.current = finishHandshake
  const capturePaginationErrorRef = useRef(
    capturePaginationErrorBeforeCacheWrite
  )
  capturePaginationErrorRef.current = capturePaginationErrorBeforeCacheWrite
  const isQueryFetchingRef = useRef(isQueryFetching)
  isQueryFetchingRef.current = isQueryFetching

  // 卸载时标记 unmounted 并取消全部已排程的 rAF / 定时器，确保不再写缓存。
  useEffect(() => {
    unmountedRef.current = false
    return () => {
      unmountedRef.current = true
      clearScheduledFlushRef.current()
      clearHandshakeStateRef.current(true)
      clearOverflowRehandshakeStateRef.current()
      if (hoverGraceTimerRef.current !== null) {
        clearTimeout(hoverGraceTimerRef.current)
        hoverGraceTimerRef.current = null
      }
      if (mobileScrollTimerRef.current !== null) {
        clearTimeout(mobileScrollTimerRef.current)
        mobileScrollTimerRef.current = null
      }
      if (hiddenTimerRef.current !== null) {
        clearTimeout(hiddenTimerRef.current)
        hiddenTimerRef.current = null
      }
    }
  }, [])

  // 主 SSE 连接生命周期。
  useEffect(() => {
    if (!enabled || !snapshotReady || hiddenDisconnected) {
      clearHandshakeStateRef.current(true)
      clearOverflowRehandshakeStateRef.current()
      if (!enabled) {
        overflowStreakRef.current = 0
        setStreamStatus('polling')
        resetBuffersAndCountsRef.current()
      }
      return
    }

    const controller = new AbortController()

    const scheduleHandshakeOverflowRetry = () => {
      if (controller.signal.aborted || unmountedRef.current) return
      if (handshakeRetryTimerRef.current !== null) return
      const delayMs = computeReconnectBackoffMs(
        Math.max(0, handshakeOverflowAttemptRef.current - 1)
      )
      handshakeOverflowAttemptRef.current += 1
      handshakeRetryTimerRef.current = setTimeout(() => {
        handshakeRetryTimerRef.current = null
        if (controller.signal.aborted || unmountedRef.current) return
        runHandshake(0, false)
      }, delayMs)
    }

    const runHandshake = (attempt: number, preserveBuffer: boolean) => {
      if (controller.signal.aborted || unmountedRef.current) return
      if (handshakeRetryTimerRef.current !== null) {
        clearTimeout(handshakeRetryTimerRef.current)
        handshakeRetryTimerRef.current = null
      }
      // 每次握手使用独立代次（generation），同实例断档重试不再受旧 epoch 阻塞。
      const handshakeGen = ++handshakeGenerationRef.current
      handshakeBufferingRef.current = true
      handshakeInFlightRef.current = true
      handshakeOverflowedRef.current = false
      deferredHandshakeRef.current = null
      if (!preserveBuffer) {
        handshakeBufferRef.current.clear()
        handshakeRemovalsRef.current.clear()
        handshakeAcksRef.current.clear()
      }
      setHandshakePending(true)

      const snapshotLoader =
        fetchSnapshotRef.current ??
        ((f: UsageLogFilters) => fetchUsageLogsPage(f, null))

      void snapshotLoader(filtersRef.current)
        .then((freshFirstPage) => {
          if (controller.signal.aborted || unmountedRef.current) {
            return
          }
          if (handshakeGenerationRef.current === handshakeGen) {
            handshakeInFlightRef.current = false
          }
          if (isQueryFetchingRef.current()) {
            if (
              !deferredHandshakeRef.current ||
              handshakeGen > deferredHandshakeRef.current.gen
            ) {
              deferredHandshakeRef.current = {
                gen: handshakeGen,
                page: freshFirstPage,
                scheduleOverflowFollowup: scheduleHandshakeOverflowRetry,
              }
            }
            return
          }
          finishHandshakeRef.current(
            handshakeGen,
            freshFirstPage,
            scheduleHandshakeOverflowRetry
          )
        })
        .catch(() => {
          if (
            controller.signal.aborted ||
            unmountedRef.current ||
            handshakeGenerationRef.current !== handshakeGen
          ) {
            return
          }
          handshakeInFlightRef.current = false
          // 快照失败时保持 reconnecting 与握手缓冲，按退避重试握手，不能直接进入 live。
          const delayMs = computeReconnectBackoffMs(attempt)
          handshakeRetryTimerRef.current = setTimeout(() => {
            handshakeRetryTimerRef.current = null
            if (
              controller.signal.aborted ||
              unmountedRef.current ||
              handshakeGenerationRef.current !== handshakeGen
            ) {
              return
            }
            runHandshake(attempt + 1, true)
          }, delayMs)
        })
    }

    const stop = startStreamRef.current({
      filters: filtersRef.current,
      initialCursor: cursorRef.current || undefined,
      signal: controller.signal,
      onStatus: (nextStatus) => {
        if (controller.signal.aborted || unmountedRef.current) return
        if (
          nextStatus === 'polling' ||
          (nextStatus === 'live' && !handshakeBufferingRef.current)
        ) {
          overflowRehandshakeInFlightRef.current = false
        }
        setStreamStatus(nextStatus)
      },
      onConnected: ({ resumed }) => {
        if (controller.signal.aborted || unmountedRef.current || resumed) return
        // 无游标重握手换代：清空上一代缓冲与待 ACK 项，避免旧在飞行复活及旧游标写回。
        cursorRef.current = ''
        liveGenerationRef.current += 1
        handshakeOverflowAttemptRef.current = 0
        resetBuffersAndCountsRef.current()
        runHandshake(0, false)
      },
      onRows: (rows, nextCursor, ack) => {
        if (
          controller.signal.aborted ||
          unmountedRef.current ||
          rows.length === 0
        ) {
          return
        }
        // 已排程溢出重握手时丢弃旧连接残留帧，防止在节流窗口内反复入队或 ACK。
        if (overflowRehandshakeTimerRef.current !== null) {
          return
        }
        const ackEntry: PendingAckEntry | undefined =
          nextCursor || ack
            ? { cursor: nextCursor, ack, gen: liveGenerationRef.current }
            : undefined

        if (handshakeBufferingRef.current) {
          if (handshakeOverflowedRef.current) {
            return
          }
          const keys: string[] = []
          for (const row of rows) {
            const key = upsertRowPreservingTerminal(
              handshakeBufferRef.current,
              row
            )
            if (key) {
              handshakeRemovalsRef.current.delete(key)
              keys.push(key)
            }
          }
          if (ackEntry) {
            recordCompactedAck(handshakeAcksRef.current, keys, ackEntry)
          }
          // 握手缓冲超上限：首次立即补拉一次；若持续溢出则保留当前在途握手写回快照并按退避续拉，避免活锁。
          if (
            handshakeBufferRef.current.size +
              handshakeRemovalsRef.current.size >
            MAX_PAUSED_BUFFER
          ) {
            cursorRef.current = ''
            liveGenerationRef.current += 1
            handshakeBufferRef.current.clear()
            handshakeRemovalsRef.current.clear()
            handshakeAcksRef.current.clear()
            if (handshakeOverflowAttemptRef.current === 0) {
              handshakeOverflowAttemptRef.current = 1
              runHandshake(0, false)
            } else {
              handshakeOverflowedRef.current = true
              if (!handshakeInFlightRef.current) {
                scheduleHandshakeOverflowRetry()
              }
            }
          }
          return
        }

        enqueueIncomingRowsRef.current(rows, ackEntry)
      },
      onRemove: (keys, nextCursor, ack) => {
        if (
          controller.signal.aborted ||
          unmountedRef.current ||
          keys.length === 0
        ) {
          return
        }
        if (overflowRehandshakeTimerRef.current !== null) {
          return
        }
        const ackEntry: PendingAckEntry | undefined =
          nextCursor || ack
            ? { cursor: nextCursor, ack, gen: liveGenerationRef.current }
            : undefined

        if (handshakeBufferingRef.current) {
          if (handshakeOverflowedRef.current) {
            return
          }
          for (const key of keys) {
            handshakeBufferRef.current.delete(key)
            handshakeRemovalsRef.current.add(key)
          }
          if (ackEntry) {
            recordCompactedAck(handshakeAcksRef.current, keys, ackEntry)
          }
          if (
            handshakeBufferRef.current.size +
              handshakeRemovalsRef.current.size >
            MAX_PAUSED_BUFFER
          ) {
            cursorRef.current = ''
            liveGenerationRef.current += 1
            handshakeBufferRef.current.clear()
            handshakeRemovalsRef.current.clear()
            handshakeAcksRef.current.clear()
            if (handshakeOverflowAttemptRef.current === 0) {
              handshakeOverflowAttemptRef.current = 1
              runHandshake(0, false)
            } else {
              handshakeOverflowedRef.current = true
              if (!handshakeInFlightRef.current) {
                scheduleHandshakeOverflowRetry()
              }
            }
          }
          return
        }

        enqueueIncomingRowsRef.current([], ackEntry, keys)
      },
      onSnapshotRequired: () => {
        if (controller.signal.aborted || unmountedRef.current) return
        cursorRef.current = ''
        clearHandshakeStateRef.current(true)
        resetBuffersAndCountsRef.current()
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
      clearHandshakeStateRef.current(true)
      clearScheduledFlushRef.current()
    }
  }, [
    enabled,
    snapshotReady,
    hiddenDisconnected,
    filtersKey,
    qc,
    streamResetSeq,
  ])

  const flush = useCallback(() => {
    if (unmountedRef.current) return
    // 规格 §1.5：顺序必须是先瞬时置 scrollTop = 0，再在下一帧写入缓存。
    resetScrollTop(activeScrollElRef.current ?? scrollRef.current)
    setScrolledPastHalfRow(false)
    setManualPaused(false)
    burstingRef.current = false
    calmWindowsRef.current = 0
    setBursting(false)
    clearScheduledFlush()
    flushRafIdRef.current = requestAnimationFrame(() => {
      flushRafIdRef.current = null
      if (unmountedRef.current) return
      commitBufferedOrReload()
    })
  }, [scrollRef, clearScheduledFlush, commitBufferedOrReload])

  const setPaused = useCallback((paused: boolean) => {
    setManualPaused(paused)
  }, [])

  const liveActive =
    enabled &&
    snapshotReady &&
    !hiddenDisconnected &&
    !handshakePending &&
    streamStatus === 'live'

  let status: LiveLogsStatus
  if (!enabled) {
    status = 'polling'
  } else if (streamStatus === 'polling') {
    status = 'polling'
  } else if (streamStatus === 'reconnecting' || handshakePending) {
    status = 'reconnecting'
  } else if (isPaused) {
    status = 'paused'
  } else {
    status = 'live'
  }

  return {
    status,
    bursting: status === 'live' && bursting,
    pendingCount,
    stale,
    paused: isPaused,
    scrolledPastHalfRow,
    flush,
    setPaused,
    liveActive,
    paginationError,
  }
}
