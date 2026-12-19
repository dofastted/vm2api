import type { UsageLogFilters, UsageLogRow } from '@/types/panel-usage-logs'
import { panelFetch } from '@/lib/api'
import { hasSession } from '@/lib/session'
import { parseSseFrames } from '@/features/vm/use-pool-seat-stream'
import { usageLogsStreamQuery } from './queries'

export type LiveLogsStatus = 'live' | 'reconnecting' | 'paused' | 'polling'

/** 心跳看门狗超时：契约 15s 心跳，40s 没收到任何字节主动中止并重连。 */
export const STREAM_WATCHDOG_MS = 40_000

const RETRY_409_MS = 1000
const RETRY_503_MS = 60_000
const BACKOFF_STEPS_MS = [1000, 2000, 4000, 8000, 15000] as const

/**
 * 保留兼容导出（契约第 6 条规定 404 降级为轮询后按退避继续探测，不再做会话级永久禁用）。
 */
export function resetUsageLogsStreamSupport(): void {
  // no-op
}

/**
 * 重连退避：1s → 2s → 4s → 8s → 15s 封顶，叠加 ±20% 抖动避免网关重启惊群。
 */
export function computeReconnectBackoffMs(
  attemptIndex: number,
  random: () => number = Math.random
): number {
  const clamped = Math.max(
    0,
    Math.min(attemptIndex, BACKOFF_STEPS_MS.length - 1)
  )
  const base = BACKOFF_STEPS_MS[clamped]
  const jitter = 0.8 + random() * 0.4
  return Math.round(base * jitter)
}

export type StartUsageLogsStreamOptions = {
  filters: UsageLogFilters
  initialCursor?: string
  signal: AbortSignal
  /**
   * 投递批次；`ack` 需在消费方成功写入 query 缓存后调用才会推进续传游标，
   * 避免握手缓冲、暂停或并发翻页期间提前推进游标导致漏行。
   */
  onRows: (rows: UsageLogRow[], nextCursor?: string, ack?: () => void) => void
  onStatus: (status: LiveLogsStatus, detail?: string) => void
  onSnapshotRequired: () => void
  /** 服务端写出 `: connected`（或首个有效流块到达）时触发，用于首连缓冲握手。 */
  onConnected?: (info: { resumed: boolean }) => void
  /** 可选自定义 fetch，便于单测注入 fake stream。 */
  fetcher?: (path: string, init?: RequestInit) => Promise<Response>
  /** 可选随机源，便于单测验证确定性退避。 */
  random?: () => number
}

function hasConnectedComment(raw: string): boolean {
  const lines = raw.replace(/\r\n/g, '\n').split('\n')
  for (const line of lines) {
    if (/^:\s*connected(?:\s|$)/.test(line)) return true
  }
  return false
}

function extractRowsFromFrameData(data: string): {
  rows: UsageLogRow[]
  fallbackCursor?: string
} {
  const parsed: unknown = JSON.parse(data)
  if (Array.isArray(parsed)) {
    return {
      rows: parsed.filter(
        (item): item is UsageLogRow =>
          typeof item === 'object' && item !== null && !Array.isArray(item)
      ),
    }
  }
  if (typeof parsed === 'object' && parsed !== null) {
    const record = parsed as Record<string, unknown>
    const fallbackCursor =
      typeof record.cursor === 'string' && record.cursor
        ? record.cursor
        : undefined
    return {
      rows: [parsed as UsageLogRow],
      fallbackCursor,
    }
  }
  return { rows: [] }
}

/**
 * 订阅 `/api/panel/usage-logs/stream` SSE 实时流：
 * - 首连不带 `after`，等待服务端写出 `: connected` 后由调用方执行首屏快照握手；
 * - 续传用 `after=<上次已 ACK 的 id>`，游标只在消费方写入缓存后经 `ack()` 推进；
 * - 409 或流中 `event: snapshot_required` 清游标、丢弃同块断档前批次并通知重拉首页；
 * - 404 降级为轮询并按退避继续探测（契约第 6 条）；401/403 直接降级不重连；503 降级 60s 后再探；
 * - 连续 2 次失败先切 `polling` 保障可见数据，同时后台按指数退避重连；
 * - 40s 没收到任何字节由心跳看门狗主动 abort 并重连。
 */
export function startUsageLogsStream(
  options: StartUsageLogsStreamOptions
): () => void {
  let cursor = options.initialCursor || ''
  let cursorEpoch = 0
  let retryTimer: ReturnType<typeof setTimeout> | undefined
  let watchdogTimer: ReturnType<typeof setTimeout> | undefined
  let activeAttemptController: AbortController | null = null
  let consecutiveFailures = 0
  let downgradedToPolling = false
  let stopped = false

  const fetcher = options.fetcher ?? panelFetch
  const random = options.random ?? Math.random

  let attemptReader: ReadableStreamDefaultReader<Uint8Array> | null = null

  const clearTimers = () => {
    if (retryTimer !== undefined) {
      clearTimeout(retryTimer)
      retryTimer = undefined
    }
    if (watchdogTimer !== undefined) {
      clearTimeout(watchdogTimer)
      watchdogTimer = undefined
    }
  }

  const cleanup = () => {
    stopped = true
    cursorEpoch += 1
    clearTimers()
    activeAttemptController?.abort()
    activeAttemptController = null
    if (attemptReader) {
      void attemptReader.cancel().catch(() => {})
      attemptReader = null
    }
  }

  const onOuterAbort = () => {
    cleanup()
  }
  if (options.signal.aborted) {
    return cleanup
  }
  options.signal.addEventListener('abort', onOuterAbort, { once: true })

  const scheduleReconnect = (delayMs: number) => {
    if (stopped || options.signal.aborted) return
    if (retryTimer !== undefined) clearTimeout(retryTimer)
    retryTimer = setTimeout(() => {
      retryTimer = undefined
      void connect()
    }, delayMs)
  }

  const connect = async () => {
    if (stopped || options.signal.aborted || !hasSession()) return

    const resumed = Boolean(cursor)
    const path = usageLogsStreamQuery(options.filters, cursor || undefined)
    const attemptController = new AbortController()
    activeAttemptController = attemptController

    if (consecutiveFailures < 2 && !downgradedToPolling) {
      options.onStatus('reconnecting')
    }

    let fatal = false
    let retryOverrideMs: number | null = null
    let receivedFrame = false
    let connectedNotified = false
    let localReader: ReadableStreamDefaultReader<Uint8Array> | null = null

    const resetWatchdog = () => {
      if (watchdogTimer !== undefined) clearTimeout(watchdogTimer)
      watchdogTimer = setTimeout(() => {
        watchdogTimer = undefined
        attemptController.abort()
        if (localReader) {
          void localReader.cancel().catch(() => {})
        }
      }, STREAM_WATCHDOG_MS)
    }

    try {
      const res = await fetcher(path, {
        signal: attemptController.signal,
        headers: { Accept: 'text/event-stream' },
      })

      if (stopped || options.signal.aborted) return

      if (res.status === 409) {
        cursor = ''
        cursorEpoch += 1
        downgradedToPolling = false
        options.onSnapshotRequired()
        options.onStatus('reconnecting')
        retryOverrideMs = RETRY_409_MS
        return
      }
      if (res.status === 401 || res.status === 403) {
        fatal = true
        options.onStatus('polling', `无权访问日志流 (${res.status})`)
        return
      }
      if (res.status === 404) {
        consecutiveFailures++
        downgradedToPolling = true
        options.onStatus('polling', '日志流端点尚未启用 (404)')
        return
      }
      if (res.status === 503) {
        downgradedToPolling = true
        options.onStatus('polling', '日志流暂不可用 (503)')
        retryOverrideMs = RETRY_503_MS
        return
      }
      if (!res.ok || !res.body) {
        consecutiveFailures++
        if (consecutiveFailures >= 2) downgradedToPolling = true
        options.onStatus(
          consecutiveFailures >= 2 || downgradedToPolling
            ? 'polling'
            : 'reconnecting',
          `HTTP ${res.status}`
        )
        return
      }

      const reader = res.body.getReader()
      localReader = reader
      attemptReader = reader
      resetWatchdog()
      const decoder = new TextDecoder()
      let buffer = ''

      const notifyConnectedAndLive = () => {
        if (connectedNotified) return
        connectedNotified = true
        receivedFrame = true
        consecutiveFailures = 0
        downgradedToPolling = false
        options.onConnected?.({ resumed })
        options.onStatus('live')
      }

      for (;;) {
        const { value, done } = await reader.read()
        if (stopped || options.signal.aborted) {
          void reader.cancel().catch(() => {})
          return
        }
        if (done) break

        if (value && value.byteLength > 0) {
          resetWatchdog()
          const text = decoder.decode(value, { stream: true })
          buffer += text

          if (!connectedNotified && hasConnectedComment(buffer)) {
            notifyConnectedAndLive()
          }

          const parsed = parseSseFrames(buffer)
          buffer = parsed.rest

          if (parsed.frames.length > 0) {
            receivedFrame = true
            consecutiveFailures = 0
            downgradedToPolling = false
            if (!connectedNotified) {
              notifyConnectedAndLive()
            }
          }

          let snapshotRequired = false
          const batchRows: UsageLogRow[] = []
          let batchCursor: string | undefined

          for (const frame of parsed.frames) {
            if (frame.event === 'heartbeat' || frame.event === 'ping') {
              continue
            }
            if (frame.event === 'snapshot_required') {
              snapshotRequired = true
              break
            }
            if (frame.event === 'log' || frame.event === 'message') {
              try {
                const { rows, fallbackCursor } = extractRowsFromFrameData(
                  frame.data
                )
                const nextCursor = frame.id || fallbackCursor
                if (nextCursor) {
                  batchCursor = nextCursor
                }
                if (rows.length > 0) {
                  batchRows.push(...rows)
                }
              } catch {
                // 忽略单帧 JSON 损坏，维持长连接
              }
            }
          }

          if (snapshotRequired) {
            // 同一块中发生断档重置时丢弃断档前批次与旧游标，禁止再投递旧数据。
            cursor = ''
            cursorEpoch += 1
            retryOverrideMs = RETRY_409_MS
            options.onSnapshotRequired()
            options.onStatus('reconnecting')
            void reader.cancel().catch(() => {})
            break
          }

          if (batchRows.length > 0) {
            const ackEpoch = cursorEpoch
            const ackCursor = batchCursor
            const ack = () => {
              if (
                stopped ||
                options.signal.aborted ||
                ackEpoch !== cursorEpoch ||
                !ackCursor
              ) {
                return
              }
              cursor = ackCursor
            }
            options.onRows(batchRows, batchCursor, ack)
          }
        }
      }

      // 正常流意外 EOF（非 snapshot_required / 非主动取消）
      if (retryOverrideMs === null && !stopped && !options.signal.aborted) {
        if (receivedFrame) {
          consecutiveFailures = 0
        } else {
          consecutiveFailures++
          if (consecutiveFailures >= 2) downgradedToPolling = true
        }
        options.onStatus(
          consecutiveFailures >= 2 || downgradedToPolling
            ? 'polling'
            : 'reconnecting'
        )
      }
    } catch {
      if (!stopped && !options.signal.aborted) {
        if (receivedFrame) {
          consecutiveFailures = 0
        } else {
          consecutiveFailures++
          if (consecutiveFailures >= 2) downgradedToPolling = true
        }
        options.onStatus(
          consecutiveFailures >= 2 || downgradedToPolling
            ? 'polling'
            : 'reconnecting'
        )
      }
    } finally {
      if (watchdogTimer !== undefined) {
        clearTimeout(watchdogTimer)
        watchdogTimer = undefined
      }
      if (activeAttemptController === attemptController) {
        activeAttemptController = null
      }
      if (attemptReader === localReader) {
        attemptReader = null
      }
      if (!stopped && !options.signal.aborted && !fatal) {
        const delayMs =
          retryOverrideMs ??
          computeReconnectBackoffMs(
            Math.max(0, consecutiveFailures - 1),
            random
          )
        scheduleReconnect(delayMs)
      }
    }
  }

  void connect()

  return () => {
    options.signal.removeEventListener('abort', onOuterAbort)
    cleanup()
  }
}
