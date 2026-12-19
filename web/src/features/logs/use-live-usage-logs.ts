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
  type LiveMergeMeta,
} from './live-merge'
import { startUsageLogsStream, type LiveLogsStatus } from './live-stream'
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
  /** 供表格与查询关掉轮询（SSE 健康连接时为 true）。 */
  liveActive: boolean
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

function resetScrollTop(el: HTMLDivElement | null): void {
  if (el) {
    el.scrollTop = 0
  }
}

export function useLiveUsageLogs(
  options: UseLiveUsageLogsOptions
): UseLiveUsageLogsResult {
  const {
    filters,
    enabled,
    snapshotReady,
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
  const fetchSnapshotRef = useRef(fetchSnapshot)
  fetchSnapshotRef.current = fetchSnapshot

  const cursorRef = useRef('')
  const pendingRowsRef = useRef<Map<string, UsageLogRow>>(new Map())
  const pausedBufferRef = useRef<Map<string, UsageLogRow>>(new Map())
  const handshakeBufferingRef = useRef(false)
  const handshakeBufferRef = useRef<UsageLogRow[]>([])
  const handshakeEpochRef = useRef(0)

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

  const pushToPausedBuffer = useCallback((rows: readonly UsageLogRow[]) => {
    if (rows.length === 0) return
    if (staleRef.current) {
      overflowCountRef.current += rows.length
      setPendingCount(overflowCountRef.current)
      return
    }
    for (const row of rows) {
      const key = logRowKey(row)
      if (!key) continue
      pausedBufferRef.current.set(key, row)
    }
    if (pausedBufferRef.current.size > MAX_PAUSED_BUFFER) {
      staleRef.current = true
      overflowCountRef.current = pausedBufferRef.current.size
      pausedBufferRef.current.clear()
      setStale(true)
      setPendingCount(overflowCountRef.current)
      return
    }
    setPendingCount(pausedBufferRef.current.size)
  }, [])

  const commitRowsToCache = useCallback(
    (rows: readonly UsageLogRow[], allowTrim: boolean) => {
      if (rows.length === 0) return
      let meta: LiveMergeMeta | null = null
      qc.setQueryData<
        InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
      >(queryKeyRef.current, (prev) => {
        const result = applyLiveLogBatchWithMeta(prev, rows, { allowTrim })
        if (result.enteredKeys.length > 0 || result.settledKeys.length > 0) {
          meta = {
            enteredKeys: result.enteredKeys,
            settledKeys: result.settledKeys,
          }
        }
        return result.data
      })
      if (meta) {
        onRowsAppliedRef.current?.(meta)
      }
    },
    [qc]
  )

  const resetBuffersAndCounts = useCallback(() => {
    clearScheduledFlush()
    pendingRowsRef.current.clear()
    pausedBufferRef.current.clear()
    handshakeBufferRef.current = []
    handshakeBufferingRef.current = false
    staleRef.current = false
    overflowCountRef.current = 0
    burstingRef.current = false
    calmWindowsRef.current = 0
    setStale(false)
    setBursting(false)
    setPendingCount(0)
  }, [clearScheduledFlush])

  const commitPausedOrReload = useCallback(() => {
    if (staleRef.current) {
      staleRef.current = false
      overflowCountRef.current = 0
      pausedBufferRef.current.clear()
      pendingRowsRef.current.clear()
      setStale(false)
      setPendingCount(0)
      void refreshUsageLogsQueries(qc)
      return
    }
    const merged: UsageLogRow[] = []
    for (const row of pausedBufferRef.current.values()) merged.push(row)
    for (const row of pendingRowsRef.current.values()) merged.push(row)
    pausedBufferRef.current.clear()
    pendingRowsRef.current.clear()
    setPendingCount(0)
    if (merged.length > 0) {
      commitRowsToCache(merged, true)
    }
  }, [commitRowsToCache, qc])

  const scheduleFlushRef = useRef<() => void>(() => {})

  const runFlushWindow = useCallback(() => {
    const windowMs = isMobileRef.current
      ? MOBILE_BATCH_WINDOW_MS
      : BATCH_WINDOW_MS

    if (pausedRef.current) {
      if (pendingRowsRef.current.size > 0) {
        const drained = Array.from(pendingRowsRef.current.values())
        pendingRowsRef.current.clear()
        pushToPausedBuffer(drained)
      }
      return
    }

    if (
      typeof document !== 'undefined' &&
      document.visibilityState === 'hidden'
    ) {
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

    const pendingCountNow = pendingRowsRef.current.size
    if (pendingCountNow === 0 && !burstingRef.current) {
      return
    }

    lastFlushAtRef.current = now

    if (pendingCountNow > BURST_THRESHOLD) {
      const drained = Array.from(pendingRowsRef.current.values())
      pendingRowsRef.current.clear()
      burstingRef.current = true
      calmWindowsRef.current = 0
      setBursting(true)
      pushToPausedBuffer(drained)
      if (burstCheckTimerRef.current === null) {
        burstCheckTimerRef.current = setTimeout(() => {
          burstCheckTimerRef.current = null
          scheduleFlushRef.current()
        }, windowMs)
      }
      return
    }

    if (burstingRef.current) {
      if (pendingCountNow > 0) {
        const drained = Array.from(pendingRowsRef.current.values())
        pendingRowsRef.current.clear()
        pushToPausedBuffer(drained)
      }
      calmWindowsRef.current += 1
      if (calmWindowsRef.current >= 2) {
        burstingRef.current = false
        calmWindowsRef.current = 0
        setBursting(false)
        commitPausedOrReload()
      } else if (burstCheckTimerRef.current === null) {
        burstCheckTimerRef.current = setTimeout(() => {
          burstCheckTimerRef.current = null
          scheduleFlushRef.current()
        }, windowMs)
      }
      return
    }

    const batch = Array.from(pendingRowsRef.current.values())
    pendingRowsRef.current.clear()
    commitRowsToCache(batch, true)
  }, [commitPausedOrReload, commitRowsToCache, pushToPausedBuffer])

  const scheduleFlush = useCallback(() => {
    if (rafIdRef.current !== null || batchTimerRef.current !== null) return
    rafIdRef.current = requestAnimationFrame(() => {
      rafIdRef.current = null
      runFlushWindow()
    })
  }, [runFlushWindow])
  scheduleFlushRef.current = scheduleFlush

  const enqueueIncomingRows = useCallback(
    (rows: readonly UsageLogRow[]) => {
      if (rows.length === 0) return
      if (pausedRef.current) {
        pushToPausedBuffer(rows)
        return
      }
      for (const row of rows) {
        const key = logRowKey(row)
        if (!key) continue
        pendingRowsRef.current.set(key, row)
      }
      if (
        typeof document !== 'undefined' &&
        document.visibilityState === 'hidden'
      ) {
        return
      }
      scheduleFlush()
    },
    [pushToPausedBuffer, scheduleFlush]
  )

  // 暂停条件解除时（且非突发熔断中），若有缓冲则在下一帧自动合入。
  const prevPausedRef = useRef(isPaused)
  useEffect(() => {
    const wasPaused = prevPausedRef.current
    prevPausedRef.current = isPaused
    if (
      wasPaused &&
      !isPaused &&
      !burstingRef.current &&
      (staleRef.current || pausedBufferRef.current.size > 0)
    ) {
      const frame = requestAnimationFrame(() => {
        if (!pausedRef.current) {
          commitPausedOrReload()
        }
      })
      return () => cancelAnimationFrame(frame)
    }
  }, [isPaused, commitPausedOrReload])

  // 绑定滚动、聚焦、悬停、文字选区监听。
  const activeScrollElRef = useRef<HTMLDivElement | null>(null)
  useEffect(() => {
    const el = scrollElement ?? scrollRef.current
    activeScrollElRef.current = el
    if (!el) return

    const halfRow = rowHeight / 2
    const syncScroll = () => {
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

    syncScroll()
    el.addEventListener('scroll', syncScroll, { passive: true })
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
      el.removeEventListener('scroll', syncScroll)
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

  // 页签可见性：隐藏超过 30s 断开连接（保留游标），恢复可见时续传并 flush 累积帧。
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
        if (!pausedRef.current && pendingRowsRef.current.size > 0) {
          scheduleFlush()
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
  }, [scheduleFlush])

  // 筛选变化时清空游标和缓冲，准备重新握手。
  const lastFiltersKeyRef = useRef(filtersKey)
  useEffect(() => {
    if (lastFiltersKeyRef.current !== filtersKey) {
      lastFiltersKeyRef.current = filtersKey
      cursorRef.current = ''
      handshakeEpochRef.current += 1
      resetBuffersAndCounts()
    }
  }, [filtersKey, resetBuffersAndCounts])

  const startStreamRef = useRef(startStream)
  startStreamRef.current = startStream
  const enqueueIncomingRowsRef = useRef(enqueueIncomingRows)
  enqueueIncomingRowsRef.current = enqueueIncomingRows
  const resetBuffersAndCountsRef = useRef(resetBuffersAndCounts)
  resetBuffersAndCountsRef.current = resetBuffersAndCounts
  const clearScheduledFlushRef = useRef(clearScheduledFlush)
  clearScheduledFlushRef.current = clearScheduledFlush

  // 主 SSE 连接生命周期。
  useEffect(() => {
    if (!enabled || !snapshotReady || hiddenDisconnected) {
      if (!enabled) {
        setStreamStatus('polling')
      }
      return
    }

    const controller = new AbortController()
    const streamEpoch = ++handshakeEpochRef.current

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
        const snapshotLoader =
          fetchSnapshotRef.current ??
          ((f: UsageLogFilters) => fetchUsageLogsPage(f, null))
        handshakeBufferingRef.current = true
        handshakeBufferRef.current = []
        void snapshotLoader(filtersRef.current)
          .then((freshFirstPage) => {
            if (
              controller.signal.aborted ||
              handshakeEpochRef.current !== streamEpoch
            ) {
              return
            }
            qc.setQueryData<
              InfiniteData<UsageLogsBatchResult, UsageLogCursor | null>
            >(queryKeyRef.current, (prev) =>
              mergeFirstUsageLogsPage(prev, freshFirstPage)
            )
          })
          .catch(() => {
            // 握手补拉失败时不阻塞后续实时帧
          })
          .finally(() => {
            if (
              controller.signal.aborted ||
              handshakeEpochRef.current !== streamEpoch
            ) {
              return
            }
            handshakeBufferingRef.current = false
            const buffered = handshakeBufferRef.current.splice(0)
            if (buffered.length > 0) {
              enqueueIncomingRowsRef.current(buffered)
            }
          })
      },
      onRows: (rows, nextCursor) => {
        if (controller.signal.aborted) return
        if (nextCursor) {
          cursorRef.current = nextCursor
        }
        if (handshakeBufferingRef.current) {
          handshakeBufferRef.current.push(...rows)
          return
        }
        enqueueIncomingRowsRef.current(rows)
      },
      onSnapshotRequired: () => {
        if (controller.signal.aborted) return
        cursorRef.current = ''
        handshakeEpochRef.current += 1
        resetBuffersAndCountsRef.current()
        void refreshUsageLogsQueries(qc)
      },
    })

    return () => {
      controller.abort()
      stop()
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
      commitPausedOrReload()
    })
  }, [scrollRef, clearScheduledFlush, commitPausedOrReload])

  const setPaused = useCallback((paused: boolean) => {
    setManualPaused(paused)
  }, [])

  const liveActive =
    enabled && snapshotReady && !hiddenDisconnected && streamStatus === 'live'

  let status: LiveLogsStatus
  if (!enabled) {
    status = 'polling'
  } else if (streamStatus === 'polling') {
    status = 'polling'
  } else if (streamStatus === 'reconnecting') {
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
