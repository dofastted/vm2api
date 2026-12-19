import type { InfiniteData } from '@tanstack/react-query'
import type {
  UsageLogCursor,
  UsageLogRow,
  UsageLogsBatchResult,
} from '@/types/panel-usage-logs'
import { describe, expect, it } from 'vitest'
import {
  MAX_LIVE_ROWS,
  applyLiveLogBatch,
  applyLiveLogBatchWithMeta,
} from './live-merge'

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

  it('binary-inserts an out-of-order row in descending createdAt order within loaded pages', () => {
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
    const prev = makeCache([
      {
        logs: [r3, r2],
        nextCursor: { createdAt: r2.createdAt, id: r2.id },
        hasMore: true,
      },
      { logs: [r1], nextCursor: null, hasMore: false },
    ])

    const middle = makeRow({
      id: 'log_mid',
      requestId: 'req_mid',
      createdAt: '2026-12-19T10:00:15.000Z',
    })

    const next = applyLiveLogBatch(prev, [middle])
    const flat = next?.pages.flatMap((p) => p.logs) ?? []
    expect(flat.map((r) => r.requestId)).toEqual([
      'req_3',
      'req_2',
      'req_mid',
      'req_1',
    ])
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

  it('preserves object identity for untouched rows and untouched pages', () => {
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
    const page1: UsageLogsBatchResult = {
      logs: [r3, r2],
      nextCursor: { createdAt: r2.createdAt, id: r2.id },
      hasMore: true,
    }
    const page2: UsageLogsBatchResult = {
      logs: [r1],
      nextCursor: null,
      hasMore: false,
    }
    const prev = makeCache([page1, page2])

    const r4 = makeRow({
      id: 'log_4',
      requestId: 'req_4',
      createdAt: '2026-12-19T10:00:40.000Z',
    })
    const next = applyLiveLogBatch(prev, [r4])!
    expect(next.pages[0].logs[0]).toBe(r4)
    expect(next.pages[0].logs[1]).toBe(r3)
    expect(next.pages[0].logs[2]).toBe(r2)
    expect(next.pages[1]).toBe(page2)
  })

  it('drops whole trailing pages when total rows exceed MAX_LIVE_ROWS and sets hasMore=true on the new last page', () => {
    expect(MAX_LIVE_ROWS).toBe(500)
    const pages: UsageLogsBatchResult[] = []
    for (let p = 0; p < 10; p++) {
      const logs: UsageLogRow[] = []
      for (let i = 0; i < 50; i++) {
        const seq = 1000 - (p * 50 + i)
        logs.push(
          makeRow({
            id: `log_${seq}`,
            requestId: `req_${seq}`,
            createdAt: new Date(
              Date.UTC(2026, 11, 19, 10, 0, seq)
            ).toISOString(),
          })
        )
      }
      const last = logs[logs.length - 1]
      pages.push({
        logs,
        nextCursor: { createdAt: last.createdAt, id: last.id },
        hasMore: p < 9,
      })
    }
    const prev = makeCache(pages)

    const fresh = makeRow({
      id: 'log_2000',
      requestId: 'req_2000',
      createdAt: new Date(Date.UTC(2026, 11, 19, 11, 0, 0)).toISOString(),
    })

    const next = applyLiveLogBatch(prev, [fresh], { allowTrim: true })!
    expect(next.pages.length).toBe(9)
    expect(next.pages.length).toBe(next.pageParams.length)
    expect(next.pages[next.pages.length - 1].hasMore).toBe(true)
    const total = next.pages.reduce((sum, p) => sum + p.logs.length, 0)
    expect(total).toBe(451)
  })

  it('does not trim trailing pages when allowTrim is false', () => {
    const page1 = {
      logs: Array.from({ length: 5 }, (_, i) =>
        makeRow({
          id: `log_${20 - i}`,
          requestId: `req_${20 - i}`,
          createdAt: new Date(
            Date.UTC(2026, 11, 19, 10, 0, 20 - i)
          ).toISOString(),
        })
      ),
      nextCursor: { createdAt: '2026-12-19T10:00:16.000Z', id: 'log_16' },
      hasMore: true,
    }
    const page2 = {
      logs: Array.from({ length: 5 }, (_, i) =>
        makeRow({
          id: `log_${10 - i}`,
          requestId: `req_${10 - i}`,
          createdAt: new Date(
            Date.UTC(2026, 11, 19, 10, 0, 10 - i)
          ).toISOString(),
        })
      ),
      nextCursor: null,
      hasMore: false,
    }
    const prev = makeCache([page1, page2])
    const fresh = makeRow({
      id: 'log_99',
      requestId: 'req_99',
      createdAt: '2026-12-19T10:01:00.000Z',
    })

    const next = applyLiveLogBatch(prev, [fresh], {
      maxRows: 8,
      allowTrim: false,
    })!
    expect(next.pages.length).toBe(2)
    expect(next.pages[0].logs.length).toBe(6)
    expect(next.pages[1].logs.length).toBe(5)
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
})
