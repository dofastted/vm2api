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

/** 端点返回 404 时本次会话内不再探测，避免反复切回 /logs 刷 404。 */
let streamUnsupportedInSession = false

export function isUsageLogsStreamUnsupportedInSession(): boolean {
  return streamUnsupportedInSession
}

export function resetUsageLogsStreamSupport(): void {
  streamUnsupportedInSession = false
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
  onRows: (rows: UsageLogRow[], nextCursor?: string) => void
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
 * - 续传用 `after=<上次已应用的 id>`；
 * - 409 或流中 `event: snapshot_required` 清游标并通知重拉首页；
 * - 404 本次会话永久降级为轮询；401/403 直接降级不重连；503 降级并在 60s 后再探；
 * - 连续 2 次失败先切 `polling` 保障可见数据，同时后台按指数退避重连；
 * - 40s 没收到任何字节由心跳看门狗主动 abort 并重连。
 */
export function startUsageLogsStream(
  options: StartUsageLogsStreamOptions
): () => void {
  let cursor = options.initialCursor || ''
  let retryTimer: ReturnType<typeof setTimeout> | undefined
  let watchdogTimer: ReturnType<typeof setTimeout> | undefined
  let activeAttemptController: AbortController | null = null
  let consecutiveFailures = 0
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

  if (streamUnsupportedInSession) {
    options.onStatus('polling', '日志流端点尚未启用 (404)')
    return () => {
      options.signal.removeEventListener('abort', onOuterAbort)
      cleanup()
    }
  }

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
    if (streamUnsupportedInSession) {
      options.onStatus('polling', '日志流端点尚未启用 (404)')
      return
    }

    const resumed = Boolean(cursor)
    const path = usageLogsStreamQuery(options.filters, cursor || undefined)
    const attemptController = new AbortController()
    activeAttemptController = attemptController

    if (consecutiveFailures < 2) {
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
        fatal = true
        streamUnsupportedInSession = true
        options.onStatus('polling', '日志流端点尚未启用 (404)')
        return
      }
      if (res.status === 503) {
        options.onStatus('polling', '日志流暂不可用 (503)')
        retryOverrideMs = RETRY_503_MS
        return
      }
      if (!res.ok || !res.body) {
        consecutiveFailures++
        options.onStatus(
          consecutiveFailures >= 2 ? 'polling' : 'reconnecting',
          `HTTP ${res.status}`
        )
        return
      }

      options.onStatus('live')
      const reader = res.body.getReader()
      localReader = reader
      attemptReader = reader
      resetWatchdog()
      const decoder = new TextDecoder()
      let buffer = ''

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
            connectedNotified = true
            receivedFrame = true
            consecutiveFailures = 0
            options.onConnected?.({ resumed })
          }

          const parsed = parseSseFrames(buffer)
          buffer = parsed.rest

          if (parsed.frames.length > 0) {
            receivedFrame = true
            consecutiveFailures = 0
            if (!connectedNotified) {
              connectedNotified = true
              options.onConnected?.({ resumed })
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
              cursor = ''
              snapshotRequired = true
              options.onSnapshotRequired()
              break
            }
            if (frame.event === 'log' || frame.event === 'message') {
              try {
                const { rows, fallbackCursor } = extractRowsFromFrameData(
                  frame.data
                )
                const nextCursor = frame.id || fallbackCursor
                if (nextCursor) {
                  cursor = nextCursor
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

          if (batchRows.length > 0) {
            options.onRows(batchRows, batchCursor)
          }

          if (snapshotRequired) {
            retryOverrideMs = RETRY_409_MS
            void reader.cancel().catch(() => {})
            break
          }
        }
      }

      // 正常流意外 EOF（非 snapshot_required / 非主动取消）
      if (retryOverrideMs === null && !stopped && !options.signal.aborted) {
        if (receivedFrame) {
          consecutiveFailures = 0
        } else {
          consecutiveFailures++
        }
        options.onStatus(consecutiveFailures >= 2 ? 'polling' : 'reconnecting')
      }
    } catch {
      if (!stopped && !options.signal.aborted) {
        if (receivedFrame) {
          consecutiveFailures = 0
        } else {
          consecutiveFailures++
        }
        options.onStatus(consecutiveFailures >= 2 ? 'polling' : 'reconnecting')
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
