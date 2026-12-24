import type { InfiniteData } from '@tanstack/react-query'
import type {
  UsageLogCursor,
  UsageLogRow,
  UsageLogsBatchResult,
} from '@/types/panel-usage-logs'
import { describe, expect, it } from 'vitest'
import {
  MAX_LIVE_ROWS,
  applyLiveLogBatchWithMeta,
  removeInFlightLogRows,
} from './live-merge'

function applyLiveLogBatch(
  ...args: Parameters<typeof applyLiveLogBatchWithMeta>
) {
  return applyLiveLogBatchWithMeta(...args).data
}

function makeRow(overrides: Partial<UsageLogRow> = {}): UsageLogRow {
  return {
    id: 'log_001',
    requestId: 'req_001',
    createdAt: '2026-12-19T10:00:00.000Z',
    userId: 'u-1',
    userName: 'alice',
    keyId: 'k-1',
    keyName: 'key-main',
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
    durationMs: 800,
    firstByteMs: 120,
    ttftMs: 200,
    generationMs: 600,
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

function makeCache(
  pages: UsageLogsBatchResult[],
  pageParams?: Array<UsageLogCursor | null>
): InfiniteData<UsageLogsBatchResult, UsageLogCursor | null> {
  return {
    pages,
    pageParams:
      pageParams ??
      pages.map((_, idx) =>
        idx === 0
          ? null
          : {
              createdAt: `2026-12-19T09:${50 - idx}:00.000Z`,
              id: `cursor_${idx}`,
            }
      ),
  }
}

describe('applyLiveLogBatch', () => {
  it('replaces an existing row with the same requestId in-place without moving it (in-flight -> completed)', () => {
    const inFlight = makeRow({
      id: 'live_1',
      requestId: 'req_inflight',
      createdAt: '2026-12-19T10:00:05.000Z',
      statusCode: null,
      inFlight: true,
      _live: { phase: 'streaming' },
    })
    const older = makeRow({
      id: 'log_2',
      requestId: 'req_2',
      createdAt: '2026-12-19T10:00:02.000Z',
    })
    const prev = makeCache([
      { logs: [inFlight, older], nextCursor: null, hasMore: false },
    ])

    const completed = makeRow({
      id: 'log_final_1',
      requestId: 'req_inflight',
      createdAt: '2026-12-19T10:00:09.000Z',
      statusCode: 200,
      inFlight: false,
      _live: null,
    })

    const result = applyLiveLogBatchWithMeta(prev, [completed])
    expect(result.data?.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_inflight',
      'req_2',
    ])
    expect(result.data?.pages[0].logs[0].statusCode).toBe(200)
    expect(result.data?.pages[0].logs[0].inFlight).toBe(false)
    expect(result.enteredKeys).toEqual([])
    expect(result.settledKeys).toEqual([
      { key: 'req:req_inflight', kind: 'settle' },
    ])
  })

  it('prepends newer settled rows at the top of page 0 after any leading in-flight rows', () => {
    const inFlight = makeRow({
      id: 'live_1',
      requestId: 'req_live',
      createdAt: '2026-12-19T10:00:01.000Z',
      statusCode: null,
      inFlight: true,
    })
    const settled = makeRow({
      id: 'log_1',
      requestId: 'req_1',
      createdAt: '2026-12-19T10:00:05.000Z',
    })
    const prev = makeCache([
      { logs: [inFlight, settled], nextCursor: null, hasMore: false },
    ])

    const newerSettled = makeRow({
      id: 'log_2',
      requestId: 'req_2',
      createdAt: '2026-12-19T10:00:10.000Z',
    })

    const result = applyLiveLogBatchWithMeta(prev, [newerSettled])
    expect(result.data?.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_live',
      'req_2',
      'req_1',
    ])
    expect(result.enteredKeys).toEqual(['req:req_2'])
  })

  it('binary-inserts an out-of-order row in descending createdAt order within page 0 and leaves multi-page cache untouched', () => {
    const r3 = makeRow({
      id: 'log_3',
      requestId: 'req_3',
      createdAt: '2026-12-19T10:00:30.000Z',
    })
    const r2 = makeRow({
      id: 'log_2',
      requestId: 'req_2',
      createdAt: '2026-12-19T10:00:20.000Z',
    })
    const r1 = makeRow({
      id: 'log_1',
      requestId: 'req_1',
      createdAt: '2026-12-19T10:00:10.000Z',
    })
    const singlePage = makeCache([
      {
        logs: [r3, r1],
        nextCursor: null,
        hasMore: false,
      },
    ])
    const nextSingle = applyLiveLogBatch(singlePage, [r2])!
    expect(nextSingle.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_3',
      'req_2',
      'req_1',
    ])
    expect(nextSingle.pages[0].logs[0]).toBe(r3)
    expect(nextSingle.pages[0].logs[2]).toBe(r1)

    const multiPage = makeCache([
      {
        logs: [r3, r2],
        nextCursor: { createdAt: r2.createdAt, id: r2.id },
        hasMore: true,
      },
      { logs: [r1], nextCursor: null, hasMore: false },
    ])
    expect(applyLiveLogBatch(multiPage, [r2])).toBe(multiPage)
  })

  it('discards incoming rows older than the last loaded row', () => {
    const r2 = makeRow({
      id: 'log_2',
      requestId: 'req_2',
      createdAt: '2026-12-19T10:00:20.000Z',
    })
    const r1 = makeRow({
      id: 'log_1',
      requestId: 'req_1',
      createdAt: '2026-12-19T10:00:10.000Z',
    })
    const prev = makeCache([
      {
        logs: [r2, r1],
        nextCursor: { createdAt: r1.createdAt, id: r1.id },
        hasMore: true,
      },
    ])

    const tooOld = makeRow({
      id: 'log_0',
      requestId: 'req_0',
      createdAt: '2026-12-19T10:00:05.000Z',
    })

    const next = applyLiveLogBatch(prev, [tooOld])
    expect(next).toBe(prev)
  })

  it('returns the exact same prev reference when the batch causes no changes', () => {
    const r1 = makeRow({
      id: 'log_1',
      requestId: 'req_1',
      createdAt: '2026-12-19T10:00:10.000Z',
    })
    const prev = makeCache([{ logs: [r1], nextCursor: null, hasMore: false }])

    const duplicate = makeRow({
      id: 'log_1',
      requestId: 'req_1',
      createdAt: '2026-12-19T10:00:10.000Z',
    })
    const result = applyLiveLogBatchWithMeta(prev, [duplicate])
    expect(result.data).toBe(prev)
    expect(result.enteredKeys).toEqual([])
    expect(result.settledKeys).toEqual([])
  })

  it('returns undefined untouched when prev is undefined', () => {
    const fresh = makeRow({ id: 'log_1', requestId: 'req_1' })
    expect(applyLiveLogBatch(undefined, [fresh])).toBeUndefined()
  })

  it('deduplicates rows without requestId via the id: fallback key', () => {
    const existing = makeRow({
      id: 'log_no_req',
      requestId: null,
      createdAt: '2026-12-19T10:00:10.000Z',
      statusCode: null,
      inFlight: true,
    })
    const prev = makeCache([
      { logs: [existing], nextCursor: null, hasMore: false },
    ])

    const updated = makeRow({
      id: 'log_no_req',
      requestId: null,
      createdAt: '2026-12-19T10:00:12.000Z',
      statusCode: 502,
      inFlight: false,
    })

    const result = applyLiveLogBatchWithMeta(prev, [updated])
    expect(result.data?.pages[0].logs).toHaveLength(1)
    expect(result.data?.pages[0].logs[0].statusCode).toBe(502)
    expect(result.enteredKeys).toEqual([])
    expect(result.settledKeys).toEqual([{ key: 'id:log_no_req', kind: 'fail' }])
  })

  it('does not regress a settled row back to in-flight (same batch or existing cache)', () => {
    const settled = makeRow({
      id: 'log_done_1',
      requestId: 'req_done_1',
      createdAt: '2026-12-19T10:00:10.000Z',
      statusCode: 200,
      inFlight: false,
      _live: null,
    })
    const staleStart = makeRow({
      id: 'live_done_1',
      requestId: 'req_done_1',
      createdAt: '2026-12-19T10:00:08.000Z',
      statusCode: null,
      inFlight: true,
      _live: { phase: 'streaming' },
    })

    // Existing settled row in cache must not be overwritten by late in-flight frame
    const prev = makeCache([
      { logs: [settled], nextCursor: null, hasMore: false },
    ])
    const afterLateStart = applyLiveLogBatchWithMeta(prev, [staleStart])
    expect(afterLateStart.data).toBe(prev)
    expect(afterLateStart.data?.pages[0].logs[0].inFlight).toBe(false)
    expect(afterLateStart.data?.pages[0].logs[0].statusCode).toBe(200)

    // Same batch containing settled frame followed by stale start frame keeps settled
    const empty = makeCache([{ logs: [], nextCursor: null, hasMore: false }])
    const sameBatch = applyLiveLogBatchWithMeta(empty, [settled, staleStart])
    expect(sameBatch.data?.pages[0].logs).toHaveLength(1)
    expect(sameBatch.data?.pages[0].logs[0].inFlight).toBe(false)
    expect(sameBatch.data?.pages[0].logs[0].statusCode).toBe(200)
  })

  it('keeps remaining in-flight rows ahead of settled rows and repositions a settled row by (createdAt DESC, id DESC)', () => {
    const inFlightA = makeRow({
      id: 'live_a',
      requestId: 'req_a',
      createdAt: '2026-12-19T10:00:05.000Z',
      statusCode: null,
      inFlight: true,
      _live: { phase: 'streaming' },
    })
    const inFlightB = makeRow({
      id: 'live_b',
      requestId: 'req_b',
      createdAt: '2026-12-19T10:00:01.000Z',
      statusCode: null,
      inFlight: true,
      _live: { phase: 'routing' },
    })
    const settled1 = makeRow({
      id: 'log_s1',
      requestId: 'req_s1',
      createdAt: '2026-12-19T10:00:04.000Z',
    })
    const prev = makeCache([
      {
        logs: [inFlightA, inFlightB, settled1],
        nextCursor: null,
        hasMore: false,
      },
    ])

    // First in-flight row completes -> remaining inFlightB MUST stay at index 0 ahead of completedA
    const completedA = makeRow({
      id: 'log_a',
      requestId: 'req_a',
      createdAt: '2026-12-19T10:00:09.000Z',
      statusCode: 200,
      inFlight: false,
      _live: null,
    })
    const step1 = applyLiveLogBatchWithMeta(prev, [completedA])
    expect(step1.data?.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_b',
      'req_a',
      'req_s1',
    ])
    expect(step1.enteredKeys).toEqual([])
    expect(step1.settledKeys).toEqual([{ key: 'req:req_a', kind: 'settle' }])

    // Binary insert after settling still respects descending settled order
    const mid = makeRow({
      id: 'log_mid',
      requestId: 'req_mid',
      createdAt: '2026-12-19T10:00:06.000Z',
    })
    const step2 = applyLiveLogBatch(step1.data, [mid])!
    expect(step2.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_b',
      'req_a',
      'req_mid',
      'req_s1',
    ])
  })

  it('keeps older settled rows when no nextCursor is available (hasMore=false or empty-page batch)', () => {
    const rNew = makeRow({
      id: 'log_new',
      requestId: 'req_new',
      createdAt: '2026-12-19T10:00:20.000Z',
    })
    const rOld = makeRow({
      id: 'log_old',
      requestId: 'req_old',
      createdAt: '2026-12-19T10:00:10.000Z',
    })

    // Non-empty single page with hasMore=false must keep older row
    const noMorePrev = makeCache([
      { logs: [rNew], nextCursor: null, hasMore: false },
    ])
    const noMoreNext = applyLiveLogBatch(noMorePrev, [rOld])!
    expect(noMoreNext.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_new',
      'req_old',
    ])

    // Empty page receiving [newer, older] in one batch must keep both rows
    const emptyPrev = makeCache([
      { logs: [], nextCursor: null, hasMore: false },
    ])
    const emptyNext = applyLiveLogBatch(emptyPrev, [rNew, rOld])!
    expect(emptyNext.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_new',
      'req_old',
    ])

    // Row between lastSettled and nextCursor (not fetchable via nextCursor) is kept;
    // row strictly older than nextCursor is still discarded.
    const rBetween = makeRow({
      id: 'log_between',
      requestId: 'req_between',
      createdAt: '2026-12-19T10:00:09.000Z',
    })
    const rBeyondCursor = makeRow({
      id: 'log_beyond',
      requestId: 'req_beyond',
      createdAt: '2026-12-19T10:00:05.000Z',
    })
    const cursorPrev = makeCache([
      {
        logs: [rNew],
        nextCursor: { createdAt: '2026-12-19T10:00:08.000Z', id: 'log_cut' },
        hasMore: true,
      },
    ])
    const cursorNext = applyLiveLogBatch(cursorPrev, [rBetween, rBeyondCursor])!
    expect(cursorNext.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_new',
      'req_between',
    ])
  })

  it('caps a single page at maxRows by trimming trailing settled rows and anchoring nextCursor + hasMore=true', () => {
    const initialLogs = Array.from({ length: 500 }, (_, i) => {
      const seq = 1000 - i
      return makeRow({
        id: `log_${String(seq).padStart(4, '0')}`,
        requestId: `req_${seq}`,
        createdAt: new Date(Date.UTC(2026, 11, 19, 10, 0, seq)).toISOString(),
      })
    })
    const prev = makeCache([
      { logs: initialLogs, nextCursor: null, hasMore: false },
    ])

    const incoming = Array.from({ length: 10 }, (_, i) => {
      const seq = 1010 - i
      return makeRow({
        id: `log_${String(seq).padStart(4, '0')}`,
        requestId: `req_${seq}`,
        createdAt: new Date(Date.UTC(2026, 11, 19, 10, 0, seq)).toISOString(),
      })
    })

    const next = applyLiveLogBatch(prev, incoming, { allowTrim: true })!
    expect(next.pages).toHaveLength(1)
    expect(next.pages[0].logs).toHaveLength(MAX_LIVE_ROWS)
    expect(next.pages[0].hasMore).toBe(true)
    const lastKept = next.pages[0].logs[next.pages[0].logs.length - 1]
    expect(next.pages[0].nextCursor).toEqual({
      createdAt: lastKept.createdAt,
      id: lastKept.id,
    })
  })

  it('partitions a time-first page 0 snapshot into in-flight DESC then settled DESC when SSE rows interleave (P1-1)', () => {
    // Backend returns page 0 sorted time-first: settled and in-flight interleaved
    const settledT10 = makeRow({
      id: 'log_10',
      requestId: 'req_10',
      createdAt: '2026-12-19T10:00:10.000Z',
      statusCode: 200,
      inFlight: false,
    })
    const inFlightT08 = makeRow({
      id: 'live_08',
      requestId: 'req_08',
      createdAt: '2026-12-19T10:00:08.000Z',
      statusCode: null,
      inFlight: true,
      _live: { phase: 'streaming' },
    })
    const settledT06 = makeRow({
      id: 'log_06',
      requestId: 'req_06',
      createdAt: '2026-12-19T10:00:06.000Z',
      statusCode: 200,
      inFlight: false,
    })
    const inFlightT04 = makeRow({
      id: 'live_04',
      requestId: 'req_04',
      createdAt: '2026-12-19T10:00:04.000Z',
      statusCode: null,
      inFlight: true,
      _live: { phase: 'routing' },
    })
    const settledT02 = makeRow({
      id: 'log_02',
      requestId: 'req_02',
      createdAt: '2026-12-19T10:00:02.000Z',
      statusCode: 200,
      inFlight: false,
    })

    const prev = makeCache([
      {
        logs: [settledT10, inFlightT08, settledT06, inFlightT04, settledT02],
        nextCursor: { createdAt: settledT02.createdAt, id: settledT02.id },
        hasMore: true,
      },
    ])

    // SSE delivers a new in-flight at T09, a new settled at T07, and an update to inFlightT04
    const inFlightT09 = makeRow({
      id: 'live_09',
      requestId: 'req_09',
      createdAt: '2026-12-19T10:00:09.000Z',
      statusCode: null,
      inFlight: true,
      _live: { phase: 'streaming' },
    })
    const settledT07 = makeRow({
      id: 'log_07',
      requestId: 'req_07',
      createdAt: '2026-12-19T10:00:07.000Z',
      statusCode: 200,
      inFlight: false,
    })
    const inFlightT04Updated = makeRow({
      id: 'live_04',
      requestId: 'req_04',
      createdAt: '2026-12-19T10:00:04.000Z',
      statusCode: null,
      inFlight: true,
      _live: { phase: 'streaming', ttft_ms: 120 },
    })

    const step1 = applyLiveLogBatch(prev, [
      inFlightT09,
      settledT07,
      inFlightT04Updated,
    ])!
    expect(step1.pages[0].logs.map((r) => r.requestId)).toEqual([
      'req_09',
      'req_08',
      'req_04',
      'req_10',
      'req_07',
      'req_06',
      'req_02',
    ])
    // All in-flight rows strictly precede all settled rows
    expect(step1.pages[0].logs.map((r) => Boolean(r.inFlight))).toEqual([
      true,
      true,
      true,
      false,
      false,
      false,
      false,
    ])
  })

  it('removes rows matching removeKeys and clears in-flight rows on single-page cache (#4671 P1-5)', () => {
    const inFlight = makeRow({
      id: 'live_muted',
      requestId: 'req_muted',
      createdAt: '2026-12-19T10:00:10.000Z',
      statusCode: null,
      inFlight: true,
      _live: { phase: 'streaming' },
    })
    const settled = makeRow({
      id: 'log_keep',
      requestId: 'req_keep',
      createdAt: '2026-12-19T10:00:05.000Z',
    })
    const prev = makeCache([
      {
        logs: [inFlight, settled],
        nextCursor: { createdAt: settled.createdAt, id: settled.id },
        hasMore: true,
      },
    ])

    const next = applyLiveLogBatch(prev, [], { removeKeys: ['req_muted'] })!
    expect(next.pages[0].logs.map((r) => r.requestId)).toEqual(['req_keep'])

    // Removing a non-existent key returns the exact same reference
    expect(applyLiveLogBatch(next, [], { removeKeys: ['req_missing'] })).toBe(
      next
    )

    // removeInFlightLogRows clears all in-flight rows on page 0 while keeping settled rows intact
    const cleared = removeInFlightLogRows(prev)!
    expect(cleared.pages[0].logs.map((r) => r.requestId)).toEqual(['req_keep'])
    expect(removeInFlightLogRows(cleared)).toBe(cleared)
  })
})
