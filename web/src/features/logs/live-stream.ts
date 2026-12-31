import type { UsageLogFilters, UsageLogRow } from '@/types/panel-usage-logs'
import { panelFetch } from '@/lib/api'
import { hasSession } from '@/lib/session'
import { parseSseFrames } from '@/features/vm/use-pool-seat-stream'
import { logRowKey } from './log-display'
import { usageLogsStreamQuery } from './queries'

export type LiveLogsStatus = 'live' | 'reconnecting' | 'paused' | 'polling'

export type LivePauseReason =
  'manual' | 'multi-page' | 'scrolled' | 'detail' | 'selection' | 'focus'

export const STREAM_WATCHDOG_MS = 40_000

const RETRY_409_MS = 1000
const RETRY_503_MS = 60_000
const BACKOFF_STEPS_MS = [1000, 2000, 4000, 8000, 15000] as const

export function resetUsageLogsStreamSupport(): void {
}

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

export type LiveStreamOp =
  | { kind: 'log'; row: UsageLogRow; id?: string }
  | { kind: 'remove'; key: string; id?: string }

export type StartUsageLogsStreamOptions = {
  filters: UsageLogFilters
  initialCursor?: string
  getCursor?: () => string | undefined
  signal: AbortSignal
  onOps?: (ops: LiveStreamOp[]) => void
  onRows: (rows: UsageLogRow[], nextCursor?: string, ack?: () => void) => void
  onRemove?: (keys: string[], nextCursor?: string, ack?: () => void) => void
  onStatus: (status: LiveLogsStatus, detail?: string) => void
  onSnapshotRequired: () => void
  onConnected?: (info: { resumed: boolean }) => void
  fetcher?: (path: string, init?: RequestInit) => Promise<Response>
  random?: () => number
}

function hasConnectedComment(raw: string): boolean {
  const lines = raw.replace(/\r\n/g, '\n').split('\n')
  for (const line of lines) {
    if (/^:\s*connected(?:\s|$)/.test(line)) return true
  }
  return false
}

function hasHeartbeatComment(raw: string): boolean {
  const lines = raw.replace(/\r\n/g, '\n').split('\n')
  for (const line of lines) {
    if (/^:\s*(?:ping|heartbeat)(?:\s|$)/.test(line)) return true
  }
  return false
}

function extractLogRemoveKey(data: string): string | null {
  const parsed: unknown = JSON.parse(data)
  if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) {
    return null
  }
  const rec = parsed as Record<string, unknown>
  const reqId =
    typeof rec.requestId === 'string' && rec.requestId.trim()
      ? rec.requestId.trim()
      : typeof rec.request_id === 'string' && rec.request_id.trim()
        ? rec.request_id.trim()
        : ''
  if (reqId) {
    return reqId.startsWith('req:') ? reqId : `req:${reqId}`
  }
  return null
}

function extractRowsFromLogFrame(data: string): UsageLogRow[] {
  const parsed: unknown = JSON.parse(data)
  if (Array.isArray(parsed)) {
    return parsed.filter(
      (item): item is UsageLogRow =>
        typeof item === 'object' && item !== null && !Array.isArray(item)
    )
  }
  if (typeof parsed === 'object' && parsed !== null) {
    return [parsed as UsageLogRow]
  }
  return []
}

export function startUsageLogsStream(
  options: StartUsageLogsStreamOptions
): () => void {
  let cursor = options.initialCursor || ''
  let cursorEpoch = 0
  let retryTimer: ReturnType<typeof setTimeout> | undefined
  let watchdogTimer: ReturnType<typeof setTimeout> | undefined
  let activeAttemptController: AbortController | null = null
  let attemptReader: ReadableStreamDefaultReader<Uint8Array> | null = null
  let consecutiveFailures = 0
  let downgradedToPolling = false
  let explicitFallback = false
  let stopped = false

  const fetcher = options.fetcher ?? panelFetch
  const random = options.random ?? Math.random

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

  const onOuterAbort = () => cleanup()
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

    const activeCursor = options.getCursor ? options.getCursor() || '' : cursor
    const resumed = Boolean(activeCursor)
    if (!resumed) {
      cursorEpoch += 1
    }
    const path = usageLogsStreamQuery(
      options.filters,
      activeCursor || undefined
    )
    const attemptController = new AbortController()
    activeAttemptController = attemptController

    if (consecutiveFailures < 2 && !downgradedToPolling) {
      options.onStatus('reconnecting')
    }

    let fatal = false
    let retryOverrideMs: number | null = null
    let streamProven = false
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
      resetWatchdog()
      const res = await fetcher(path, {
        signal: attemptController.signal,
        headers: { Accept: 'text/event-stream' },
      })

      if (stopped || options.signal.aborted) return

      if (res.status === 409) {
        cursor = ''
        cursorEpoch += 1
        downgradedToPolling = false
        explicitFallback = false
        options.onSnapshotRequired()
        options.onStatus('reconnecting')
        retryOverrideMs = RETRY_409_MS
        return
      }
      if (res.status === 401 || res.status === 403) {
        fatal = true
        explicitFallback = true
        options.onStatus('polling', `无权访问日志流 (${res.status})`)
        return
      }
      if (res.status === 404) {
        consecutiveFailures++
        downgradedToPolling = true
        explicitFallback = true
        options.onStatus('polling', '日志流端点尚未启用 (404)')
        return
      }
      if (res.status === 503) {
        downgradedToPolling = true
        explicitFallback = true
        options.onStatus('polling', '日志流暂不可用 (503)')
        retryOverrideMs = RETRY_503_MS
        return
      }
      if (!res.ok || !res.body) {
        consecutiveFailures++
        if (consecutiveFailures >= 2) downgradedToPolling = true
        const status =
          consecutiveFailures >= 2 || downgradedToPolling
            ? 'polling'
            : 'reconnecting'
        options.onStatus(
          status,
          status === 'polling' && !explicitFallback
            ? `transient:HTTP ${res.status}`
            : `HTTP ${res.status}`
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
        downgradedToPolling = false
        explicitFallback = false
        options.onConnected?.({ resumed })
        options.onStatus('live')
      }

      const markStreamProven = (emitHeartbeatStatus: boolean) => {
        streamProven = true
        consecutiveFailures = 0
        downgradedToPolling = false
        explicitFallback = false
        if (emitHeartbeatStatus) {
          options.onStatus('live', 'heartbeat')
        }
      }

      for (;;) {
        const { value, done } = await reader.read()
        if (stopped || options.signal.aborted) {
          void reader.cancel().catch(() => {})
          return
        }
        if (done) break

        if (value && value.byteLength > 0) {
          const rawChunk = decoder.decode(value, { stream: true })
          buffer += rawChunk

          const normalizedBuffer = buffer.replace(/\r\n/g, '\n')
          const lastBlockBoundary = normalizedBuffer.lastIndexOf('\n\n')
          const completeBlocks =
            lastBlockBoundary >= 0
              ? normalizedBuffer.slice(0, lastBlockBoundary + 2)
              : ''

          if (!connectedNotified && hasConnectedComment(completeBlocks)) {
            notifyConnectedAndLive()
          }

          const parsed = parseSseFrames(buffer)
          buffer = parsed.rest

          const hasHeartbeatFrame = parsed.frames.some(
            (frame) => frame.event === 'heartbeat' || frame.event === 'ping'
          )

          let snapshotRequired = false
          const ops: LiveStreamOp[] = []

          for (const frame of parsed.frames) {
            if (frame.event === 'heartbeat' || frame.event === 'ping') {
              continue
            }
            if (frame.event === 'snapshot_required') {
              snapshotRequired = true
              break
            }
            if (frame.event === 'log_remove') {
              try {
                const key = extractLogRemoveKey(frame.data)
                if (key) {
                  ops.push({ kind: 'remove', key, id: frame.id || undefined })
                }
              } catch {
                // ignore
              }
              continue
            }
            if (frame.event === 'log' || frame.event === 'message') {
              try {
                const rows = extractRowsFromLogFrame(frame.data)
                for (const row of rows) {
                  ops.push({ kind: 'log', row, id: frame.id || undefined })
                }
              } catch {
                // ignore
              }
            }
          }

          if (ops.length > 0) {
            if (!connectedNotified) {
              notifyConnectedAndLive()
            }
            markStreamProven(false)
          } else if (
            connectedNotified &&
            (hasHeartbeatFrame || hasHeartbeatComment(completeBlocks))
          ) {
            markStreamProven(true)
          }

          if (connectedNotified) {
            resetWatchdog()
          }

          if (snapshotRequired) {
            cursor = ''
            cursorEpoch += 1
            retryOverrideMs = RETRY_409_MS
            options.onSnapshotRequired()
            options.onStatus('reconnecting')
            void reader.cancel().catch(() => {})
            break
          }

          if (ops.length === 0) continue

          if (options.onOps) {
            options.onOps(ops)
            continue
          }

          const batchRows: UsageLogRow[] = []
          const batchRemoveKeys = new Set<string>()
          let batchCursor: string | undefined
          for (const op of ops) {
            if (op.id) batchCursor = op.id
            if (op.kind === 'remove') {
              batchRemoveKeys.add(op.key)
              for (let i = batchRows.length - 1; i >= 0; i--) {
                if (logRowKey(batchRows[i]) === op.key) {
                  batchRows.splice(i, 1)
                }
              }
            } else {
              const key = logRowKey(op.row)
              if (key) batchRemoveKeys.delete(key)
              batchRows.push(op.row)
            }
          }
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
          if (batchRemoveKeys.size > 0) {
            options.onRemove?.(Array.from(batchRemoveKeys), batchCursor, ack)
          }
          if (batchRows.length > 0) {
            options.onRows(batchRows, batchCursor, ack)
          }
        }
      }

      if (retryOverrideMs === null && !stopped && !options.signal.aborted) {
        if (streamProven) {
          consecutiveFailures = 0
        } else {
          consecutiveFailures++
          if (consecutiveFailures >= 2) downgradedToPolling = true
        }
        const status =
          consecutiveFailures >= 2 || downgradedToPolling
            ? 'polling'
            : 'reconnecting'
        options.onStatus(
          status,
          status === 'polling' && !explicitFallback
            ? 'transient:eof'
            : undefined
        )
      }
    } catch {
      if (!stopped && !options.signal.aborted) {
        if (streamProven) {
          consecutiveFailures = 0
        } else {
          consecutiveFailures++
          if (consecutiveFailures >= 2) downgradedToPolling = true
        }
        const status =
          consecutiveFailures >= 2 || downgradedToPolling
            ? 'polling'
            : 'reconnecting'
        options.onStatus(
          status,
          status === 'polling' && !explicitFallback
            ? 'transient:network'
            : undefined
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
