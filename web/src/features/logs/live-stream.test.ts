import type { UsageLogRow } from '@/types/panel-usage-logs'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { parseSseFrames } from '@/features/vm/use-pool-seat-stream'
import {
  STREAM_WATCHDOG_MS,
  computeReconnectBackoffMs,
  resetUsageLogsStreamSupport,
  startUsageLogsStream,
  type LiveLogsStatus,
} from './live-stream'

vi.mock('@/lib/session', () => ({
  hasSession: () => true,
  apiBase: () => '',
  sessionToken: () => 'tok',
  expirePanelSession: () => {},
}))

function createChunkStream(chunks: string[], closeAtEnd = true) {
  const encoder = new TextEncoder()
  let controllerRef: ReadableStreamDefaultController<Uint8Array> | null = null
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      controllerRef = controller
      for (const chunk of chunks) {
        controller.enqueue(encoder.encode(chunk))
      }
      if (closeAtEnd) {
        controller.close()
      }
    },
  })
  return {
    stream,
    push(text: string) {
      controllerRef?.enqueue(encoder.encode(text))
    },
    close() {
      controllerRef?.close()
    },
  }
}

async function flushMicrotasks(turns = 8) {
  for (let i = 0; i < turns; i++) {
    await Promise.resolve()
  }
}

beforeEach(() => {
  resetUsageLogsStreamSupport()
})

afterEach(() => {
  resetUsageLogsStreamSupport()
  vi.useRealTimers()
  vi.restoreAllMocks()
})

describe('live-stream SSE parsing and lifecycle', () => {
  it('parses the SSE id field alongside event and data', () => {
    const parsed = parseSseFrames(
      'id: 1734567890:42\nevent: log\ndata: {"id":"log_1"}\n\n'
    )
    expect(parsed.frames).toEqual([
      { event: 'log', data: '{"id":"log_1"}', id: '1734567890:42' },
    ])
    expect(parsed.rest).toBe('')
  })

  it('buffers a half-frame split across chunks until the blank line arrives', () => {
    const first = parseSseFrames('id: 1:7\nevent: log\ndata: {"id":')
    expect(first.frames).toEqual([])
    const second = parseSseFrames(`${first.rest}"log_7"}\n\n`)
    expect(second.frames).toEqual([
      { event: 'log', data: '{"id":"log_7"}', id: '1:7' },
    ])
    expect(second.rest).toBe('')
  })

  it('clears cursor, triggers onSnapshotRequired, and retries after 1s on HTTP 409', async () => {
    vi.useFakeTimers()
    const calls: string[] = []
    const fetcher = vi.fn(async (path: string) => {
      calls.push(path)
      if (calls.length === 1) {
        return new Response(
          JSON.stringify({ ok: false, code: 'snapshot_required' }),
          { status: 409 }
        )
      }
      const { stream } = createChunkStream([': connected\n\n'], false)
      return new Response(stream, { status: 200 })
    })

    const onSnapshotRequired = vi.fn()
    const onStatus = vi.fn()
    const ac = new AbortController()

    const stop = startUsageLogsStream({
      filters: { model: 'gpt-5' },
      initialCursor: '1:99',
      signal: ac.signal,
      fetcher,
      random: () => 0.5,
      onRows: () => {},
      onStatus,
      onSnapshotRequired,
    })

    await flushMicrotasks()
    expect(calls[0]).toContain('after=1%3A99')
    expect(calls[0]).toContain('model=gpt-5')
    expect(onSnapshotRequired).toHaveBeenCalledTimes(1)

    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()
    expect(calls).toHaveLength(2)
    expect(calls[1]).not.toContain('after=')
    expect(onStatus).toHaveBeenCalledWith('live')

    ac.abort()
    stop()
  })

  it('falls back to polling on HTTP 404 and continues probing with exponential backoff until recovery', async () => {
    vi.useFakeTimers()
    let attempt = 0
    const fetcher = vi.fn(async () => {
      attempt++
      if (attempt <= 2) {
        return new Response('not found', { status: 404 })
      }
      const { stream } = createChunkStream([': connected\n\n'], false)
      return new Response(stream, { status: 200 })
    })
    const statuses: LiveLogsStatus[] = []
    const ac = new AbortController()

    const stop = startUsageLogsStream({
      filters: {},
      signal: ac.signal,
      fetcher,
      random: () => 0.5,
      onRows: () => {},
      onStatus: (status) => statuses.push(status),
      onSnapshotRequired: () => {},
    })

    await flushMicrotasks()
    expect(statuses[statuses.length - 1]).toBe('polling')
    expect(fetcher).toHaveBeenCalledTimes(1)

    // 1st retry after 1s -> still 404, stays in polling without flickering to reconnecting
    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()
    expect(fetcher).toHaveBeenCalledTimes(2)
    expect(statuses[statuses.length - 1]).toBe('polling')

    // 2nd retry after 2s -> 200 + : connected -> recovers to live
    await vi.advanceTimersByTimeAsync(2000)
    await flushMicrotasks()
    expect(fetcher).toHaveBeenCalledTimes(3)
    expect(statuses[statuses.length - 1]).toBe('live')

    ac.abort()
    stop()
  })

  it('falls back to polling without reconnecting on HTTP 401', async () => {
    vi.useFakeTimers()
    const fetcher = vi.fn(
      async () => new Response('unauthorized', { status: 401 })
    )
    const statuses: LiveLogsStatus[] = []
    const ac = new AbortController()

    const stop = startUsageLogsStream({
      filters: {},
      signal: ac.signal,
      fetcher,
      onRows: () => {},
      onStatus: (status) => statuses.push(status),
      onSnapshotRequired: () => {},
    })

    await flushMicrotasks()
    expect(statuses).toContain('polling')
    expect(fetcher).toHaveBeenCalledTimes(1)

    await vi.advanceTimersByTimeAsync(60_000)
    expect(fetcher).toHaveBeenCalledTimes(1)

    ac.abort()
    stop()
  })

  it('uses 1/2/4/8/15s capped exponential backoff and resets to 1s after a successful frame', async () => {
    expect(computeReconnectBackoffMs(0, () => 0.5)).toBe(1000)
    expect(computeReconnectBackoffMs(1, () => 0.5)).toBe(2000)
    expect(computeReconnectBackoffMs(2, () => 0.5)).toBe(4000)
    expect(computeReconnectBackoffMs(3, () => 0.5)).toBe(8000)
    expect(computeReconnectBackoffMs(4, () => 0.5)).toBe(15000)
    expect(computeReconnectBackoffMs(8, () => 0.5)).toBe(15000)

    vi.useFakeTimers()
    let attempt = 0
    const timestamps: number[] = []
    const statuses: LiveLogsStatus[] = []
    const fetcher = vi.fn(async () => {
      attempt++
      timestamps.push(Date.now())
      if (attempt <= 5) {
        return new Response('boom', { status: 502 })
      }
      if (attempt === 6) {
        // Succeeds with a frame, then closes -> next retry should reset back to 1s
        const { stream } = createChunkStream(
          [
            ': connected\n\nid: 2:1\nevent: log\ndata: {"id":"log_1","requestId":"req_1","createdAt":"2026-12-19T10:00:00Z"}\n\n',
          ],
          true
        )
        return new Response(stream, { status: 200 })
      }
      const { stream } = createChunkStream([': connected\n\n'], false)
      return new Response(stream, { status: 200 })
    })

    const ac = new AbortController()
    const stop = startUsageLogsStream({
      filters: {},
      signal: ac.signal,
      fetcher,
      random: () => 0.5,
      onRows: () => {},
      onStatus: (status) => statuses.push(status),
      onSnapshotRequired: () => {},
    })

    await flushMicrotasks()
    expect(attempt).toBe(1)

    // 1st failure -> 1s
    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()
    expect(attempt).toBe(2)

    // 2nd failure -> switches to polling while continuing background retry at 2s
    expect(statuses).toContain('polling')
    await vi.advanceTimersByTimeAsync(2000)
    await flushMicrotasks()
    expect(attempt).toBe(3)

    // 3rd failure -> 4s
    await vi.advanceTimersByTimeAsync(4000)
    await flushMicrotasks()
    expect(attempt).toBe(4)

    // 4th failure -> 8s
    await vi.advanceTimersByTimeAsync(8000)
    await flushMicrotasks()
    expect(attempt).toBe(5)

    // 5th failure -> 15s (capped)
    await vi.advanceTimersByTimeAsync(15000)
    await flushMicrotasks()
    expect(attempt).toBe(6)

    // Attempt 6 succeeded with frame then closed -> backoff reset to 1s
    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()
    expect(attempt).toBe(7)

    ac.abort()
    stop()
  })

  it('aborts and reconnects when no bytes arrive for 40s (heartbeat watchdog)', async () => {
    vi.useFakeTimers()
    expect(STREAM_WATCHDOG_MS).toBe(40_000)
    let attempt = 0
    let firstAborted = false

    const fetcher = vi.fn(async (_path: string, init?: RequestInit) => {
      attempt++
      if (attempt === 1) {
        init?.signal?.addEventListener('abort', () => {
          firstAborted = true
        })
        const { stream } = createChunkStream([': connected\n\n'], false)
        return new Response(stream, { status: 200 })
      }
      const { stream } = createChunkStream([': connected\n\n'], false)
      return new Response(stream, { status: 200 })
    })

    const ac = new AbortController()
    const stop = startUsageLogsStream({
      filters: {},
      signal: ac.signal,
      fetcher,
      random: () => 0.5,
      onRows: () => {},
      onStatus: () => {},
      onSnapshotRequired: () => {},
    })

    await flushMicrotasks()
    expect(attempt).toBe(1)

    await vi.advanceTimersByTimeAsync(39_999)
    expect(firstAborted).toBe(false)

    await vi.advanceTimersByTimeAsync(1)
    await flushMicrotasks()
    expect(firstAborted).toBe(true)

    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()
    expect(attempt).toBe(2)

    ac.abort()
    stop()
  })

  it('ignores heartbeat and ping frames without emitting rows', async () => {
    vi.useFakeTimers()
    const received: UsageLogRow[] = []
    const onConnected = vi.fn()

    const { stream } = createChunkStream(
      [
        ': connected\n\n',
        ': ping\n\n',
        'event: heartbeat\ndata: {}\n\n',
        'event: ping\ndata: 1\n\n',
        'id: 3:10\nevent: log\ndata: {"id":"log_10","requestId":"req_10","createdAt":"2026-12-19T10:00:00Z"}\n\n',
      ],
      false
    )

    const fetcher = vi.fn(async () => new Response(stream, { status: 200 }))
    const ac = new AbortController()
    const stop = startUsageLogsStream({
      filters: {},
      signal: ac.signal,
      fetcher,
      onConnected,
      onRows: (rows) => received.push(...rows),
      onStatus: () => {},
      onSnapshotRequired: () => {},
    })

    await flushMicrotasks()
    expect(onConnected).toHaveBeenCalledWith({ resumed: false })
    expect(received).toHaveLength(1)
    expect(received[0].id).toBe('log_10')

    ac.abort()
    stop()
  })

  it('handles mid-stream event: snapshot_required by clearing cursor and reconnecting cleanly', async () => {
    vi.useFakeTimers()
    const calls: string[] = []
    const onSnapshotRequired = vi.fn()

    const fetcher = vi.fn(async (path: string) => {
      calls.push(path)
      if (calls.length === 1) {
        const { stream } = createChunkStream(
          [
            ': connected\n\n',
            'id: 5:1\nevent: log\ndata: {"id":"log_1","requestId":"req_1","createdAt":"2026-12-19T10:00:00Z"}\n\n',
            'event: snapshot_required\ndata: {"code":"snapshot_required"}\n\n',
          ],
          true
        )
        return new Response(stream, { status: 200 })
      }
      const { stream } = createChunkStream([': connected\n\n'], false)
      return new Response(stream, { status: 200 })
    })

    const ac = new AbortController()
    const stop = startUsageLogsStream({
      filters: {},
      signal: ac.signal,
      fetcher,
      random: () => 0.5,
      onRows: () => {},
      onStatus: () => {},
      onSnapshotRequired,
    })

    await flushMicrotasks()
    expect(onSnapshotRequired).toHaveBeenCalledTimes(1)

    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()
    expect(calls).toHaveLength(2)
    expect(calls[1]).not.toContain('after=')

    ac.abort()
    stop()
  })

  it('does not advance reconnect cursor until consumer calls ack()', async () => {
    vi.useFakeTimers()
    const calls: string[] = []
    const pendingAcks: Array<(() => void) | undefined> = []

    const fetcher = vi.fn(async (path: string) => {
      calls.push(path)
      if (calls.length === 1) {
        const { stream } = createChunkStream(
          [
            ': connected\n\n',
            'id: 9:1\nevent: log\ndata: {"id":"log_1","requestId":"req_1","createdAt":"2026-12-19T10:00:00Z"}\n\n',
          ],
          true
        )
        return new Response(stream, { status: 200 })
      }
      if (calls.length === 2) {
        const { stream } = createChunkStream(
          [
            ': connected\n\n',
            'id: 9:2\nevent: log\ndata: {"id":"log_2","requestId":"req_2","createdAt":"2026-12-19T10:00:01Z"}\n\n',
          ],
          true
        )
        return new Response(stream, { status: 200 })
      }
      const { stream } = createChunkStream([': connected\n\n'], false)
      return new Response(stream, { status: 200 })
    })

    const ac = new AbortController()
    const stop = startUsageLogsStream({
      filters: {},
      signal: ac.signal,
      fetcher,
      random: () => 0.5,
      onRows: (_rows, _cursor, ack?: () => void) => {
        pendingAcks.push(ack)
      },
      onStatus: () => {},
      onSnapshotRequired: () => {},
    })

    // Attempt 1 received id 9:1 but did NOT ack -> reconnect must NOT send after=9:1
    await flushMicrotasks()
    expect(pendingAcks).toHaveLength(1)
    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()
    expect(calls).toHaveLength(2)
    expect(calls[1]).not.toContain('after=')

    // Attempt 2 received id 9:2 and DOES ack -> reconnect MUST send after=9:2
    expect(pendingAcks).toHaveLength(2)
    expect(typeof pendingAcks[1]).toBe('function')
    pendingAcks[1]?.()
    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()
    expect(calls).toHaveLength(3)
    expect(calls[2]).toContain('after=9%3A2')

    ac.abort()
    stop()
  })

  it('discards pre-gap rows and cursor when snapshot_required arrives in the same chunk', async () => {
    vi.useFakeTimers()
    const calls: string[] = []
    const onRows = vi.fn()
    const onSnapshotRequired = vi.fn()

    const fetcher = vi.fn(async (path: string) => {
      calls.push(path)
      if (calls.length === 1) {
        const { stream } = createChunkStream(
          [
            ': connected\n\n' +
              'id: 5:1\nevent: log\ndata: {"id":"log_stale","requestId":"req_stale","createdAt":"2026-12-19T10:00:00Z"}\n\n' +
              'event: snapshot_required\ndata: {"code":"snapshot_required"}\n\n',
          ],
          true
        )
        return new Response(stream, { status: 200 })
      }
      const { stream } = createChunkStream([': connected\n\n'], false)
      return new Response(stream, { status: 200 })
    })

    const ac = new AbortController()
    const stop = startUsageLogsStream({
      filters: {},
      signal: ac.signal,
      fetcher,
      random: () => 0.5,
      onRows,
      onStatus: () => {},
      onSnapshotRequired,
    })

    await flushMicrotasks()
    expect(onSnapshotRequired).toHaveBeenCalledTimes(1)
    expect(onRows).not.toHaveBeenCalled()

    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()
    expect(calls).toHaveLength(2)
    expect(calls[1]).not.toContain('after=')

    ac.abort()
    stop()
  })

  it('delivers event: log_remove frames with requestId/request_id to onRemove and advances cursor on ack (#4671 P1-5)', async () => {
    vi.useFakeTimers()
    const calls: string[] = []
    const removed: Array<{ keys: string[]; cursor?: string }> = []
    let ackFn: (() => void) | undefined

    const fetcher = vi.fn(async (path: string) => {
      calls.push(path)
      if (calls.length === 1) {
        const { stream } = createChunkStream(
          [
            ': connected\n\n',
            'id: 8:10\nevent: log_remove\ndata: {"requestId":"req_muted_1","request_id":"req_muted_1"}\n\n',
          ],
          true
        )
        return new Response(stream, { status: 200 })
      }
      const { stream } = createChunkStream([': connected\n\n'], false)
      return new Response(stream, { status: 200 })
    })

    const ac = new AbortController()
    const stop = startUsageLogsStream({
      filters: {},
      signal: ac.signal,
      fetcher,
      random: () => 0.5,
      onRows: () => {},
      onRemove: (keys, cursor, ack) => {
        removed.push({ keys, cursor })
        ackFn = ack
      },
      onStatus: () => {},
      onSnapshotRequired: () => {},
    })

    await flushMicrotasks()
    expect(removed).toEqual([{ keys: ['req:req_muted_1'], cursor: '8:10' }])
    expect(typeof ackFn).toBe('function')
    ackFn?.()

    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()
    expect(calls).toHaveLength(2)
    expect(calls[1]).toContain('after=8%3A10')

    ac.abort()
    stop()
  })

  it('aborts ping-only streams that never send : connected after 40s watchdog', async () => {
    vi.useFakeTimers()
    let attempt = 0
    let firstAborted = false
    const onConnected = vi.fn()

    const fetcher = vi.fn(async (_path: string, init?: RequestInit) => {
      attempt++
      if (attempt === 1) {
        init?.signal?.addEventListener('abort', () => {
          firstAborted = true
        })
        const s = createChunkStream([], false)
        const timer = setInterval(() => s.push(': ping\n\n'), 15_000)
        init?.signal?.addEventListener('abort', () => clearInterval(timer), {
          once: true,
        })
        return new Response(s.stream, { status: 200 })
      }
      const { stream } = createChunkStream([': connected\n\n'], false)
      return new Response(stream, { status: 200 })
    })

    const ac = new AbortController()
    const stop = startUsageLogsStream({
      filters: {},
      signal: ac.signal,
      fetcher,
      random: () => 0.5,
      onConnected,
      onRows: () => {},
      onStatus: () => {},
      onSnapshotRequired: () => {},
    })

    await flushMicrotasks()
    expect(attempt).toBe(1)

    // Two : ping comments at 15s and 30s must NOT keep an unestablished stream alive past 40s
    await vi.advanceTimersByTimeAsync(39_999)
    expect(firstAborted).toBe(false)
    expect(onConnected).not.toHaveBeenCalled()

    await vi.advanceTimersByTimeAsync(1)
    await flushMicrotasks()
    expect(firstAborted).toBe(true)

    await vi.advanceTimersByTimeAsync(1000)
    await flushMicrotasks()
    expect(attempt).toBe(2)
    expect(onConnected).toHaveBeenCalledTimes(1)

    ac.abort()
    stop()
  })

  it('preserves exponential backoff across unconfirmed : connected EOFs and resets after post-connected heartbeat', async () => {
    vi.useFakeTimers()
    let attempt = 0
    const statusCalls: Array<[string, string | undefined]> = []

    const fetcher = vi.fn(async () => {
      attempt++
      if (attempt <= 3) {
        const s = createChunkStream([': connected\n\n'], false)
        setTimeout(() => s.close(), 1600)
        return new Response(s.stream, { status: 200 })
      }
      if (attempt === 4) {
        const s = createChunkStream([': connected\n\n'], false)
        setTimeout(() => s.push(': ping\n\n'), 15_000)
        setTimeout(() => s.close(), 16_000)
        return new Response(s.stream, { status: 200 })
      }
      const { stream } = createChunkStream([': connected\n\n'], false)
      return new Response(stream, { status: 200 })
    })

    const ac = new AbortController()
    const stop = startUsageLogsStream({
      filters: {},
      signal: ac.signal,
      fetcher,
      random: () => 0.5,
      onRows: () => {},
      onStatus: (status, detail) => statusCalls.push([status, detail]),
      onSnapshotRequired: () => {},
    })

    await flushMicrotasks()
    expect(attempt).toBe(1)

    // Attempt 1 closes at 1.6s without data/heartbeat -> backoff 1s
    await vi.advanceTimersByTimeAsync(1600 + 1000)
    await flushMicrotasks()
    expect(attempt).toBe(2)

    // Attempt 2 closes at +1.6s -> backoff MUST escalate to 2s (not reset to 1s)
    await vi.advanceTimersByTimeAsync(1600 + 1999)
    expect(attempt).toBe(2)
    await vi.advanceTimersByTimeAsync(1)
    await flushMicrotasks()
    expect(attempt).toBe(3)

    // Attempt 3 closes at +1.6s -> backoff MUST escalate to 4s
    await vi.advanceTimersByTimeAsync(1600 + 3999)
    expect(attempt).toBe(3)
    await vi.advanceTimersByTimeAsync(1)
    await flushMicrotasks()
    expect(attempt).toBe(4)

    // Attempt 4 receives post-connected : ping at 15s -> emits ('live', 'heartbeat') and resets backoff to 1s
    await vi.advanceTimersByTimeAsync(15_000)
    await flushMicrotasks()
    expect(statusCalls).toContainEqual(['live', 'heartbeat'])

    await vi.advanceTimersByTimeAsync(1000 + 1000)
    await flushMicrotasks()
    expect(attempt).toBe(5)

    ac.abort()
    stop()
  })

  it('recognizes fragmented : ping comments across chunks and keeps backoff across invalid JSON / empty array frames', async () => {
    vi.useFakeTimers()
    let attempt = 0
    const statusCalls: Array<[string, string | undefined]> = []

    const fetcher = vi.fn(async () => {
      attempt++
      if (attempt <= 3) {
        const s = createChunkStream(
          [
            ': connected\n\n',
            attempt === 1
              ? 'event: log\ndata: {broken\n\n'
              : attempt === 2
                ? 'event: log\ndata: []\n\n'
                : 'event: log_remove\ndata: []\n\n',
          ],
          false
        )
        setTimeout(() => s.close(), 100)
        return new Response(s.stream, { status: 200 })
      }
      const s = createChunkStream([': connected\n\n'], false)
      // Fragment ': ping\n\n' across two chunks
      setTimeout(() => s.push(': pi'), 15_000)
      setTimeout(() => s.push('ng\n\n'), 15_010)
      return new Response(s.stream, { status: 200 })
    })

    const ac = new AbortController()
    const stop = startUsageLogsStream({
      filters: {},
      signal: ac.signal,
      fetcher,
      random: () => 0.5,
      onRows: () => {},
      onStatus: (status, detail) => statusCalls.push([status, detail]),
      onSnapshotRequired: () => {},
    })

    await flushMicrotasks()
    expect(attempt).toBe(1)

    // Attempt 1 invalid JSON -> closes at 100ms, backoff 1s
    await vi.advanceTimersByTimeAsync(100 + 1000)
    await flushMicrotasks()
    expect(attempt).toBe(2)

    // Attempt 2 empty log array -> backoff MUST escalate to 2s
    await vi.advanceTimersByTimeAsync(100 + 1999)
    expect(attempt).toBe(2)
    await vi.advanceTimersByTimeAsync(1)
    await flushMicrotasks()
    expect(attempt).toBe(3)

    // Attempt 3 empty log_remove -> backoff MUST escalate to 4s
    await vi.advanceTimersByTimeAsync(100 + 3999)
    expect(attempt).toBe(3)
    await vi.advanceTimersByTimeAsync(1)
    await flushMicrotasks()
    expect(attempt).toBe(4)

    // Attempt 4 receives fragmented ': pi' + 'ng\n\n' -> emits ('live', 'heartbeat')
    await vi.advanceTimersByTimeAsync(15_020)
    await flushMicrotasks()
    expect(statusCalls).toContainEqual(['live', 'heartbeat'])

    ac.abort()
    stop()
  })
})
