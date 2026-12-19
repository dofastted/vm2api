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
}

type PendingAckEntry = {
  cursor?: string
  ack?: () => void
}

const MOBILE_SCROLL_IDLE_MS = 300
const DEFAULT_ROW_HEIGHT = 36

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

  const queryKeyRef = useRef(queryKey)
  queryKeyRef.current = queryKey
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

  /** 仅在批次成功写入 query 缓存后由 ACK 推进的续传游标。 */
  const cursorRef = useRef('')

  /** 单一按到达顺序维护的未提交行队列（合并 pending 与 paused，避免跨暂停边界乱序覆盖）。 */
  const bufferedRowsRef = useRef<Map<string, UsageLogRow>>(new Map())
  const bufferedAcksRef = useRef<PendingAckEntry[]>([])
  const windowArrivalsRef = useRef<Set<string>>(new Set())

  /** 握手期间的独立代次缓冲（每次握手分配新 generation，上限 MAX_PAUSED_BUFFER）。 */
  const handshakeGenerationRef = useRef(0)
  const handshakeBufferingRef = useRef(false)
  const handshakeBufferRef = useRef<Map<string, UsageLogRow>>(new Map())
  const handshakeAcksRef = useRef<PendingAckEntry[]>([])
  const handshakeRetryTimerRef = useRef<ReturnType<typeof setTimeout> | null>(
    null
  )
  const deferredHandshakeRef = useRef<{
    gen: number
    page: UsageLogsBatchResult
  } | null>(null)

  const staleRef = useRef(false)
  const overflowCountRef = useRef(0)
  const burstingRef = useRef(false)
  const calmWindowsRef = useRef(0)
  const lastFlushAtRef = useRef(-Infinity)

  const rafIdRef = useRef<number | null>(null)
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
    return state?.fetchStatus === 'fetching'
  }, [qc])

  const clearScheduledFlush = useCallback(() => {
    if (rafIdRef.current !== null) {
      cancelAnimationFrame(rafIdRef.current)
      rafIdRef.current = null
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

  const clearHandshakeState = useCallback((invalidateGeneration: boolean) => {
    if (invalidateGeneration) {
      handshakeGenerationRef.current += 1
    }
    if (handshakeRetryTimerRef.current !== null) {
      clearTimeout(handshakeRetryTimerRef.current)
      handshakeRetryTimerRef.current = null
    }
    handshakeBufferingRef.current = false
    handshakeBufferRef.current.clear()
    handshakeAcksRef.current = []
    deferredHandshakeRef.current = null
    setHandshakePending(false)
  }, [])

  const acknowledgeEntries = useCallback((entries: PendingAckEntry[]) => {
    let latestCursor: string | undefined
    for (const entry of entries) {
      if (entry.cursor) latestCursor = entry.cursor
      entry.ack?.()
    }
    if (latestCursor) {
      cursorRef.current = latestCursor
    }
  }, [])

  const commitRowsToCache = useCallback(
    (
      rows: readonly UsageLogRow[],
      allowTrim: boolean,
      acks: PendingAckEntry[]
    ): boolean => {
      if (rows.length === 0) return true
      if (isQueryFetching()) return false

      let applied = false
      let needsSnapshotReset = false
      let meta: LiveMergeMeta | null = null

      qc.setQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(queryKeyRef.current, (prev) => {
        if (!prev || prev.pages.length === 0) {
          return prev
        }
        applied = true
        const result = applyLiveLogBatchWithMeta(prev, rows, { allowTrim })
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
    [acknowledgeEntries, isQueryFetching, qc]
  )

  const resetBuffersAndCounts = useCallback(() => {
    clearScheduledFlush()
    bufferedRowsRef.current.clear()
    bufferedAcksRef.current = []
    windowArrivalsRef.current.clear()
    staleRef.current = false
    overflowCountRef.current = 0
    burstingRef.current = false
    calmWindowsRef.current = 0
    setStale(false)
    setBursting(false)
    setPendingCount(0)
  }, [clearScheduledFlush])

  const commitBufferedOrReload = useCallback(() => {
    // 分页/列表请求进行中时暂存批次，等请求 settle 后再合并与 ACK，避免响应回写覆盖 SSE。
    if (isQueryFetching()) {
      return
    }
    if (staleRef.current) {
      staleRef.current = false
      overflowCountRef.current = 0
      bufferedRowsRef.current.clear()
      bufferedAcksRef.current = []
      windowArrivalsRef.current.clear()
      setStale(false)
      setPendingCount(0)
      void refreshUsageLogsQueries(qc)
      return
    }
    if (bufferedRowsRef.current.size === 0) {
      bufferedAcksRef.current = []
      setPendingCount(0)
      return
    }
    const batch = Array.from(bufferedRowsRef.current.values())
    const acks = bufferedAcksRef.current.slice()
    const committed = commitRowsToCache(batch, true, acks)
    if (committed) {
      bufferedRowsRef.current.clear()
      bufferedAcksRef.current = []
      windowArrivalsRef.current.clear()
      setPendingCount(0)
    }
  }, [commitRowsToCache, isQueryFetching, qc])

  const scheduleFlushRef = useRef<() => void>(() => {})

  const scheduleBurstCheck = useCallback((windowMs: number) => {
    if (burstCheckTimerRef.current !== null) return
    burstCheckTimerRef.current = setTimeout(() => {
      burstCheckTimerRef.current = null
      scheduleFlushRef.current()
    }, windowMs)
  }, [])

  const runFlushWindow = useCallback(() => {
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
    if (rafIdRef.current !== null || batchTimerRef.current !== null) return
    rafIdRef.current = requestAnimationFrame(() => {
      rafIdRef.current = null
      runFlushWindow()
    })
  }, [runFlushWindow])
  scheduleFlushRef.current = scheduleFlush

  const enqueueIncomingRows = useCallback(
    (rows: readonly UsageLogRow[], ackEntries?: PendingAckEntry[]) => {
      if (rows.length === 0) return

      if (staleRef.current) {
        overflowCountRef.current += rows.length
        if (pausedRef.current || burstingRef.current) {
          setPendingCount(overflowCountRef.current)
        }
        return
      }

      for (const row of rows) {
        const key = upsertRowPreservingTerminal(bufferedRowsRef.current, row)
        if (key) {
          windowArrivalsRef.current.add(key)
        }
      }

      if (ackEntries && ackEntries.length > 0) {
        bufferedAcksRef.current.push(...ackEntries)
      }

      // 无论暂停、高频还是后台隐藏，缓冲区都受 MAX_PAUSED_BUFFER 上限约束，超限标 stale 重拉首页。
      if (bufferedRowsRef.current.size > MAX_PAUSED_BUFFER) {
        staleRef.current = true
        overflowCountRef.current = bufferedRowsRef.current.size
        bufferedRowsRef.current.clear()
        bufferedAcksRef.current = []
        windowArrivalsRef.current.clear()
        setStale(true)
        if (pausedRef.current || burstingRef.current) {
          setPendingCount(overflowCountRef.current)
        }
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
    [scheduleFlush]
  )

  const finishHandshake = useCallback(
    (handshakeGen: number, freshFirstPage: UsageLogsBatchResult) => {
      if (handshakeGenerationRef.current !== handshakeGen) return
      deferredHandshakeRef.current = null
      qc.setQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(queryKeyRef.current, (prev) =>
        mergeFirstUsageLogsPage(prev, freshFirstPage)
      )
      handshakeBufferingRef.current = false
      setHandshakePending(false)
      const buffered = Array.from(handshakeBufferRef.current.values())
      const acks = handshakeAcksRef.current.splice(0)
      handshakeBufferRef.current.clear()
      if (buffered.length > 0) {
        enqueueIncomingRows(buffered, acks)
      }
    },
    [enqueueIncomingRows, qc]
  )

  const drainAfterQueryIdle = useCallback(() => {
    if (isQueryFetching()) return
    if (deferredHandshakeRef.current) {
      const { gen, page } = deferredHandshakeRef.current
      finishHandshake(gen, page)
      return
    }
    if (
      !handshakeBufferingRef.current &&
      !pausedRef.current &&
      !burstingRef.current &&
      (bufferedRowsRef.current.size > 0 || staleRef.current)
    ) {
      if (
        typeof document === 'undefined' ||
        document.visibilityState !== 'hidden'
      ) {
        scheduleFlush()
      }
    }
  }, [finishHandshake, isQueryFetching, scheduleFlush])

  // 订阅 QueryCache 变化与外部 isFetching 状态：翻页请求完成后立即合并暂存的 SSE 批次并 ACK。
  useEffect(() => {
    const cache = qc.getQueryCache?.()
    if (!cache || typeof cache.subscribe !== 'function') return
    return cache.subscribe(() => {
      drainAfterQueryIdle()
    })
  }, [qc, drainAfterQueryIdle])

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
      if (staleRef.current || bufferedRowsRef.current.size > 0) {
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
          } else if (bufferedRowsRef.current.size > 0 || staleRef.current) {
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

  // 筛选变化时清空游标、握手与缓冲，准备重新握手。
  const lastFiltersKeyRef = useRef(filtersKey)
  useEffect(() => {
    if (lastFiltersKeyRef.current !== filtersKey) {
      lastFiltersKeyRef.current = filtersKey
      cursorRef.current = ''
      clearHandshakeState(true)
      resetBuffersAndCounts()
    }
  }, [filtersKey, clearHandshakeState, resetBuffersAndCounts])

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
  const finishHandshakeRef = useRef(finishHandshake)
  finishHandshakeRef.current = finishHandshake
  const isQueryFetchingRef = useRef(isQueryFetching)
  isQueryFetchingRef.current = isQueryFetching

  // 主 SSE 连接生命周期。
  useEffect(() => {
    if (!enabled || !snapshotReady || hiddenDisconnected) {
      clearHandshakeStateRef.current(true)
      if (!enabled) {
        setStreamStatus('polling')
        resetBuffersAndCountsRef.current()
      }
      return
    }

    const controller = new AbortController()

    const runHandshake = (attempt: number, preserveBuffer: boolean) => {
      if (controller.signal.aborted) return
      if (handshakeRetryTimerRef.current !== null) {
        clearTimeout(handshakeRetryTimerRef.current)
        handshakeRetryTimerRef.current = null
      }
      // 每次握手使用独立代次（generation），同实例断档重试不再受旧 epoch 阻塞。
      const handshakeGen = ++handshakeGenerationRef.current
      handshakeBufferingRef.current = true
      deferredHandshakeRef.current = null
      if (!preserveBuffer) {
        handshakeBufferRef.current.clear()
        handshakeAcksRef.current = []
      }
      setHandshakePending(true)

      const snapshotLoader =
        fetchSnapshotRef.current ??
        ((f: UsageLogFilters) => fetchUsageLogsPage(f, null))

      void snapshotLoader(filtersRef.current)
        .then((freshFirstPage) => {
          if (
            controller.signal.aborted ||
            handshakeGenerationRef.current !== handshakeGen
          ) {
            return
          }
          if (isQueryFetchingRef.current()) {
            deferredHandshakeRef.current = {
              gen: handshakeGen,
              page: freshFirstPage,
            }
            return
          }
          finishHandshakeRef.current(handshakeGen, freshFirstPage)
        })
        .catch(() => {
          if (
            controller.signal.aborted ||
            handshakeGenerationRef.current !== handshakeGen
          ) {
            return
          }
          // 快照失败时保持 reconnecting 与握手缓冲，按退避重试握手，不能直接进入 live。
          const delayMs = computeReconnectBackoffMs(attempt)
          handshakeRetryTimerRef.current = setTimeout(() => {
            handshakeRetryTimerRef.current = null
            if (
              controller.signal.aborted ||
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
        if (controller.signal.aborted) return
        setStreamStatus(nextStatus)
      },
      onConnected: ({ resumed }) => {
        if (controller.signal.aborted || resumed) return
        runHandshake(0, false)
      },
      onRows: (rows, nextCursor, ack) => {
        if (controller.signal.aborted || rows.length === 0) return
        const ackEntries: PendingAckEntry[] =
          nextCursor || ack ? [{ cursor: nextCursor, ack }] : []

        if (handshakeBufferingRef.current) {
          for (const row of rows) {
            upsertRowPreservingTerminal(handshakeBufferRef.current, row)
          }
          if (ackEntries.length > 0) {
            handshakeAcksRef.current.push(...ackEntries)
          }
          // 握手缓冲超上限时触发重拉最新首页快照，不能无限增长或静默丢行。
          if (handshakeBufferRef.current.size > MAX_PAUSED_BUFFER) {
            runHandshake(0, false)
          }
          return
        }

        enqueueIncomingRowsRef.current(rows, ackEntries)
      },
      onSnapshotRequired: () => {
        if (controller.signal.aborted) return
        cursorRef.current = ''
        clearHandshakeStateRef.current(true)
        resetBuffersAndCountsRef.current()
        void refreshUsageLogsQueries(qc)
      },
    })

    return () => {
      controller.abort()
      stop()
      clearHandshakeStateRef.current(true)
      clearScheduledFlushRef.current()
    }
  }, [enabled, snapshotReady, hiddenDisconnected, filtersKey, qc])

  const flush = useCallback(() => {
    // 规格 §1.5：顺序必须是先瞬时置 scrollTop = 0，再在下一帧写入缓存。
    resetScrollTop(activeScrollElRef.current ?? scrollRef.current)
    setScrolledPastHalfRow(false)
    setManualPaused(false)
    burstingRef.current = false
    calmWindowsRef.current = 0
    setBursting(false)
    clearScheduledFlush()
    requestAnimationFrame(() => {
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
  }
}
