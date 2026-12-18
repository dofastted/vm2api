import type { ProviderChainItem, UsageLogRow } from '@/types/panel-usage-logs'
import { describe, expect, it } from 'vitest'
import { ERROR_CLASS_TONE, errorClassTone } from '@/lib/log-tone'
import {
  queueWaitMs,
  chainTimings,
  cacheCostSplit,
  cacheReadTokenClass,
  cacheReadTokenStyle,
  cacheReadTokenTier,
  cacheWriteSplit,
  type CacheReadTokenTier,
  chainItemName,
  chainItemStatus,
  clientSessionLabel,
  dedupeUsageLogs,
  displayInputTokens,
  displayTotalTokens,
  finalChainItem,
  finalProviderName,
  formatShortDistance,
  hasFastMode,
  isGeminiTierEquivalentModel,
  isInFlightLog,
  isStickySelectionReason,
  latencySegments,
  livePhaseBadgeClass,
  livePhaseLabel,
  liveProviderName,
  logRowKey,
  providerDotClass,
  resolveLiveMeta,
  resolveModelAuditDisplay,
  resolveThinkingEffortDisplay,
  segmentWidth,
  selectionReasonLabel,
  slotCodeFromLog,
  statusBadgeClass,
  statusBadgeTooltip,
  stopReasonLabel,
  terminalStateLabel,
  thinkingEffortBadgeClass,
  unitPricePerMillion,
  viaLabel,
} from './log-display'
import {
  activeFilterCount,
  filtersToApi,
  filtersToSearch,
  searchToFilters,
  usageLogFiltersQuery,
  validateLogsSearch,
} from './search'

function attempt(over: Partial<ProviderChainItem>): ProviderChainItem {
  return {
    attemptNumber: 1,
    vmId: 'vm-1',
    vmName: 'slot-a',
    accountId: null,
    providerName: null,
    model: null,
    selectionReason: null,
    upstreamStatus: null,
    errorScope: null,
    terminalState: null,
    action: null,
    downstreamCommitted: false,
    waitMs: null,
    queueWaitMs: null,
    schedulingMs: null,
    ttftMs: null,
    latencyMs: null,
    startedAt: null,
    completedAt: null,
    ...over,
  }
}

describe('cache TTL split', () => {
  it('prefers explicit 5m/1h counts', () => {
    expect(
      cacheWriteSplit({ total: 300, fiveM: 100, oneH: 200, ttl: 'mixed' })
    ).toEqual({ fiveM: 100, oneH: 200 })
  })

  it('attributes an aggregate to the applied TTL', () => {
    expect(
      cacheWriteSplit({ total: 300, fiveM: 0, oneH: 0, ttl: '1h' })
    ).toEqual({ fiveM: 0, oneH: 300 })
    expect(
      cacheWriteSplit({ total: 300, fiveM: 0, oneH: 0, ttl: null })
    ).toEqual({ fiveM: 300, oneH: 0 })
  })

  it('splits cache-write cost proportionally for mixed TTL', () => {
    expect(cacheCostSplit(3, { fiveM: 100, oneH: 200 }, 'mixed')).toEqual({
      fiveM: 1,
      oneH: 2,
    })
    expect(cacheCostSplit(3, { fiveM: 0, oneH: 10 }, '1h')).toEqual({
      fiveM: 0,
      oneH: 3,
    })
    expect(cacheCostSplit(null, { fiveM: 1, oneH: 1 }, 'mixed')).toEqual({
      fiveM: 0,
      oneH: 0,
    })
  })

  it('derives the per-million unit price', () => {
    expect(unitPricePerMillion(0.003, 1000)).toBe('3.00')
    expect(unitPricePerMillion(0.003, 0)).toBeNull()
  })
})

describe('latency segments', () => {
  it('splits queue / prefill / visible-wait / output / finalization', () => {
    const segments = latencySegments({
      waitMs: 10,
      firstByteMs: 200,
      ttftMs: 15565,
      generationMs: 15488,
      durationMs: 15688,
    })
    expect(segments?.map((s) => [s.key, s.ms])).toEqual([
      ['scheduling', 0],
      ['wait', 10],
      ['prefill', 190],
      ['tokenWait', 15365],
      ['generation', 123],
      ['finalization', 0],
    ])
    expect(
      segmentWidth(segments!.find((segment) => segment.key === 'wait')!)
    ).toBe(3)
  })

  it('keeps trailing time as finalization instead of generation', () => {
    const segments = latencySegments({
      waitMs: 0,
      firstByteMs: 200,
      ttftMs: 500,
      generationMs: 1000,
      durationMs: 1500,
    })
    expect(segments?.map((s) => [s.key, s.ms])).toEqual([
      ['scheduling', 0],
      ['wait', 0],
      ['prefill', 200],
      ['tokenWait', 300],
      ['generation', 700],
      ['finalization', 300],
    ])
  })

  it('does not estimate generation from duration minus TTFT', () => {
    const segments = latencySegments({
      waitMs: 10,
      firstByteMs: null,
      ttftMs: 1000,
      generationMs: null,
      durationMs: 5000,
    })
    expect(segments?.find((s) => s.key === 'generation')?.ms).toBe(0)
    expect(segments?.find((s) => s.key === 'tokenWait')?.ms).toBe(990)
    expect(segments?.find((s) => s.key === 'finalization')?.ms).toBe(0)
  })

  it('drops an out-of-range wait and rejects impossible ttft', () => {
    expect(
      latencySegments({
        waitMs: 2000,
        firstByteMs: 200,
        ttftMs: 1000,
        generationMs: 800,
        durationMs: 5000,
      })?.[0].ms
    ).toBe(0)
    expect(
      latencySegments({
        waitMs: 0,
        firstByteMs: null,
        ttftMs: 6000,
        generationMs: null,
        durationMs: 5000,
      })
    ).toBeNull()
  })

  it('ignores a zero generation window', () => {
    const segments = latencySegments({
      waitMs: 0,
      firstByteMs: 200,
      ttftMs: 500,
      generationMs: 0,
      durationMs: 1000,
    })
    expect(segments?.find((s) => s.key === 'generation')?.ms).toBe(0)
    expect(segments?.find((s) => s.key === 'finalization')?.ms).toBe(0)
  })
})

describe('provider chain', () => {
  it('classifies attempts by commit / upstream status / terminal state', () => {
    expect(chainItemStatus(attempt({ downstreamCommitted: true }))).toBe(
      'success'
    )
    expect(chainItemStatus(attempt({ upstreamStatus: 529 }))).toBe('failure')
    expect(chainItemStatus(attempt({ terminalState: 'exhausted' }))).toBe(
      'failure'
    )
    expect(chainItemStatus(attempt({}))).toBe('pending')
  })

  it('picks the committed attempt as the final provider', () => {
    const chain = [
      attempt({ attemptNumber: 1, vmName: 'a', upstreamStatus: 529 }),
      attempt({ attemptNumber: 2, vmName: 'b', downstreamCommitted: true }),
      attempt({ attemptNumber: 3, vmName: 'c' }),
    ]
    expect(finalChainItem(chain)?.vmName).toBe('b')
    expect(finalChainItem([])).toBeNull()
  })
})

describe('display helpers', () => {
  it('maps status codes to hub badge colours', () => {
    expect(statusBadgeClass(200)).toContain('bg-green-100')
    expect(statusBadgeClass(429)).toContain('bg-yellow-100')
    expect(statusBadgeClass(503)).toContain('bg-red-100')
    expect(statusBadgeClass(null)).toContain('bg-gray-100')
  })

  it('does not treat committed incomplete 200 as a green success', () => {
    expect(statusBadgeClass(200, 'incomplete')).toContain('bg-orange-100')
    expect(statusBadgeClass(200, 'verified')).toContain('bg-green-100')
    expect(statusBadgeClass(500, 'incomplete')).toContain('bg-red-100')
    expect(statusBadgeTooltip(200, 'incomplete', 'worker_timeout')).toBe(
      '响应未完整结束（worker_timeout）'
    )
    expect(statusBadgeTooltip(200, 'incomplete', null)).toBe('响应未完整结束')
    expect(statusBadgeTooltip(200, 'verified', 'worker_timeout')).toBeNull()
  })

  it('does not treat a committed 2xx with a failed terminal as success (#1213)', () => {
    // A CRAG queue timeout is rejected inside an already-committed stream.
    expect(statusBadgeClass(200, 'rejected')).not.toContain('bg-green-100')
    expect(statusBadgeClass(200, 'rejected')).toContain('bg-orange-100')
    expect(statusBadgeTooltip(200, 'rejected', 'pool_overloaded')).toBe(
      '被拒绝（pool_overloaded）'
    )
    expect(statusBadgeTooltip(200, 'rejected', null)).toBe('被拒绝')
    for (const state of ['exhausted', 'transport_error', 'error']) {
      expect(statusBadgeClass(200, state)).not.toContain('bg-green-100')
      expect(statusBadgeTooltip(200, state, null)).not.toBeNull()
    }
  })

  it('keeps successful and unrecorded terminals green (#1213)', () => {
    // Older rows carry no terminal state; they must not be reclassified.
    expect(statusBadgeClass(200, null)).toContain('bg-green-100')
    expect(statusBadgeClass(200, undefined)).toContain('bg-green-100')
    expect(statusBadgeClass(200)).toContain('bg-green-100')
    expect(statusBadgeClass(200, 'verified')).toContain('bg-green-100')
    expect(statusBadgeTooltip(200, null, 'x')).toBeNull()
    expect(statusBadgeTooltip(200, 'verified', 'x')).toBeNull()
    // Historical local 200 short-circuit rows wrote their `via` tag into `final_state`.
    for (const state of [
      'health-cache',
      'warmup-intercept',
      'desktop-connection-probe',
    ]) {
      expect(statusBadgeClass(200, state)).toContain('bg-green-100')
      expect(statusBadgeTooltip(200, state, null)).toBeNull()
      expect(
        chainItemStatus(attempt({ attemptNumber: 1, terminalState: state }))
      ).toBe('success')
    }
    // A non-2xx status keeps its own colour regardless of the terminal.
    expect(statusBadgeClass(503, 'rejected')).toContain('bg-red-100')
    expect(statusBadgeClass(429, 'rejected')).toContain('bg-yellow-100')
  })

  it('agrees with chainItemStatus on what counts as a failure (#1213)', () => {
    for (const state of ['rejected', 'exhausted', 'transport_error', 'error']) {
      expect(
        chainItemStatus(attempt({ attemptNumber: 1, terminalState: state }))
      ).toBe('failure')
      expect(statusBadgeClass(200, state)).not.toContain('bg-green-100')
    }
    expect(
      chainItemStatus(attempt({ attemptNumber: 1, terminalState: 'verified' }))
    ).toBe('success')
    expect(statusBadgeClass(200, 'verified')).toContain('bg-green-100')
  })

  it('styles known and unknown effort levels', () => {
    expect(thinkingEffortBadgeClass('XHigh')).toContain('bg-red-50')
    expect(thinkingEffortBadgeClass('weird')).toContain('bg-muted/40')
  })

  it('formats short relative time like hub', () => {
    const now = new Date('2026-01-10T00:00:00Z')
    const ago = (ms: number) => new Date(now.getTime() - ms)
    expect(formatShortDistance(ago(0), now)).toBe('刚刚')
    expect(formatShortDistance(ago(5_000), now)).toBe('5秒前')
    expect(formatShortDistance(ago(3 * 3600_000), now)).toBe('3时前')
    expect(formatShortDistance(ago(8 * 86400_000), now)).toBe('1周前')
  })

  it('resolves redirect and actual-model mismatch', () => {
    const audit = resolveModelAuditDisplay({
      originalModel: 'claude-x',
      model: 'claude-y',
      actualResponseModel: 'claude-z',
    })
    expect(audit.primaryBillingModel).toBe('claude-y')
    expect(audit.hasRedirect).toBe(true)
    expect(audit.secondaryActualModel).toBe('claude-z')
  })

  it('treats Gemini thinking-tier suffix vs bare upstream modelVersion as matching', () => {
    const bareEcho = resolveModelAuditDisplay({
      originalModel: 'gemini-4-neon-high',
      model: 'gemini-4-neon-high',
      actualResponseModel: 'gemini-4-neon',
    })
    expect(bareEcho.primaryBillingModel).toBe('gemini-4-neon-high')
    expect(bareEcho.hasRedirect).toBe(false)
    expect(bareEcho.hasActualMismatch).toBe(false)
    expect(bareEcho.secondaryActualModel).toBeNull()

    const parenEcho = resolveModelAuditDisplay({
      originalModel: 'gemini-4-neon(high)[1m]',
      model: 'gemini-4-neon-high',
      actualResponseModel: 'gemini-4-neon',
    })
    expect(parenEcho.hasRedirect).toBe(false)
    expect(parenEcho.hasActualMismatch).toBe(false)

    expect(
      isGeminiTierEquivalentModel('gemini-2.5-pro-thinking', 'gemini-2.5-pro')
    ).toBe(true)
    expect(
      isGeminiTierEquivalentModel(
        'models/gemini-4-neon-medium',
        'gemini-4-neon'
      )
    ).toBe(true)

    const tierDowngrade = resolveModelAuditDisplay({
      originalModel: 'gemini-4-neon-high',
      model: 'gemini-4-neon-high',
      actualResponseModel: 'gemini-4-neon-low',
    })
    expect(tierDowngrade.hasActualMismatch).toBe(true)
    expect(tierDowngrade.secondaryActualModel).toBe('gemini-4-neon-low')

    const crossModel = resolveModelAuditDisplay({
      originalModel: 'gemini-4-hydrogen-high',
      model: 'gemini-4-hydrogen-high',
      actualResponseModel: 'gemini-4-neon',
    })
    expect(crossModel.hasActualMismatch).toBe(true)
    expect(crossModel.secondaryActualModel).toBe('gemini-4-neon')

    expect(
      isGeminiTierEquivalentModel('gemini-3.1-pro-preview', 'gemini-3.1-pro')
    ).toBe(false)

    // ultra tier alias matches xhigh and bare modelVersion, but flags explicit lower tier downgrade.
    expect(
      isGeminiTierEquivalentModel('gemini-4-neon-ultra', 'gemini-4-neon-xhigh')
    ).toBe(true)
    expect(
      isGeminiTierEquivalentModel('gemini-4-neon(ultra)', 'gemini-4-neon')
    ).toBe(true)
    expect(
      isGeminiTierEquivalentModel('gemini-4-neon(ultra)', 'gemini-4-neon-xhigh')
    ).toBe(true)
    expect(
      isGeminiTierEquivalentModel('gemini-4-neon-ultra', 'gemini-4-neon-high')
    ).toBe(false)

    // gemini-4-helium alias matches canonical gemini-helium across tiers and casing.
    expect(
      isGeminiTierEquivalentModel('gemini-4-helium', 'gemini-helium')
    ).toBe(true)
    expect(
      isGeminiTierEquivalentModel('gemini-4-Helium-high', 'gemini-helium')
    ).toBe(true)
    expect(
      isGeminiTierEquivalentModel('gemini-4-helium-high', 'gemini-helium-low')
    ).toBe(false)
  })

  it('resolves requested/actual thinking effort mapping, legacy fallback, and badge styling', () => {
    // Explicit backend actualReasoningEffort: ultra -> xhigh and clamped ultra -> high.
    expect(
      resolveThinkingEffortDisplay({
        reasoningEffort: 'ultra',
        actualReasoningEffort: 'xhigh',
        actualResponseModel: 'gemini-4-hydrogen',
      })
    ).toEqual({
      requested: 'ultra',
      actual: 'xhigh',
      label: 'ultra/xhigh',
      badgeEffort: 'xhigh',
      isMapped: true,
    })

    expect(
      resolveThinkingEffortDisplay({
        reasoningEffort: 'ultra',
        actualReasoningEffort: 'high',
        actualResponseModel: 'gemini-4-carbon',
      })
    ).toEqual({
      requested: 'ultra',
      actual: 'high',
      label: 'ultra/high',
      badgeEffort: 'high',
      isMapped: true,
    })

    expect(
      resolveThinkingEffortDisplay({
        reasoningEffort: 'max',
        actualReasoningEffort: 'xhigh',
        actualResponseModel: 'gemini-4-neon',
      })
    ).toEqual({
      requested: 'max',
      actual: 'xhigh',
      label: 'max/xhigh',
      badgeEffort: 'xhigh',
      isMapped: true,
    })

    // Legacy rows (actualReasoningEffort=null) recover actual tier from suffixed Gemini upstream_model.
    expect(
      resolveThinkingEffortDisplay({
        reasoningEffort: 'ultra',
        actualReasoningEffort: null,
        actualResponseModel: 'gemini-4-hydrogen-xhigh',
      })
    ).toEqual({
      requested: 'ultra',
      actual: 'xhigh',
      label: 'ultra/xhigh',
      badgeEffort: 'xhigh',
      isMapped: true,
    })

    expect(
      resolveThinkingEffortDisplay({
        reasoningEffort: 'ultra',
        actualReasoningEffort: null,
        actualResponseModel: 'gemini-4-carbon-high',
      })
    ).toEqual({
      requested: 'ultra',
      actual: 'high',
      label: 'ultra/high',
      badgeEffort: 'high',
      isMapped: true,
    })

    // Disabled thinking on legacy tiered Gemini slug must stay single 'none', not 'none/low'.
    expect(
      resolveThinkingEffortDisplay({
        reasoningEffort: 'none',
        actualReasoningEffort: null,
        actualResponseModel: 'gemini-4-carbon-low',
      })
    ).toEqual({
      requested: 'none',
      actual: 'none',
      label: 'none',
      badgeEffort: 'none',
      isMapped: false,
    })

    // Equal requested & actual (and native Codex ultra) show single label with proper non-gray styling.
    expect(
      resolveThinkingEffortDisplay({
        reasoningEffort: 'ultra',
        actualReasoningEffort: 'ultra',
        actualResponseModel: 'gpt-6.2-sol',
      })
    ).toEqual({
      requested: 'ultra',
      actual: 'ultra',
      label: 'ultra',
      badgeEffort: 'ultra',
      isMapped: false,
    })

    expect(
      resolveThinkingEffortDisplay({
        reasoningEffort: 'high',
        actualReasoningEffort: 'high',
        actualResponseModel: 'gemini-4-carbon-high',
      })
    ).toEqual({
      requested: 'high',
      actual: 'high',
      label: 'high',
      badgeEffort: 'high',
      isMapped: false,
    })

    expect(
      resolveThinkingEffortDisplay({
        reasoningEffort: null,
        actualReasoningEffort: null,
      })
    ).toBeNull()

    expect(thinkingEffortBadgeClass('ultra')).toContain('text-purple-800')
    expect(thinkingEffortBadgeClass('xhigh')).toContain('text-red-700')
  })
})

describe('logs search', () => {
  it('keeps legacy kind=error / error_class deep links working', () => {
    const search = validateLogsSearch({ kind: 'error', error_class: 'auth' })
    const filters = searchToFilters(search)
    expect(filters.excludeStatus200).toBe(true)
    expect(filters.errorClass).toBe('auth')
    expect(filtersToSearch(filters)).toEqual({
      statusCode: '!200',
      error_class: 'auth',
    })
  })

  it('accepts a search with only sessionId', () => {
    expect(validateLogsSearch({ sessionId: ' abc ' }).sessionId).toBe('abc')
  })

  it('maps filters onto the backend query string', () => {
    const api = filtersToApi(
      { minRetry: 1, excludeStatus200: true, startTime: 0, debugOnly: true },
      ['auth']
    )
    expect(api.minAttemptCount).toBe(2)
    expect(usageLogFiltersQuery(api).toString()).toBe(
      'exclude_status_200=1&min_attempt_count=2&exclude_error_class=auth&log_mode=debug&start_time=1970-01-01T00%3A00%3A00.000Z'
    )
    expect(
      filtersToApi({ errorClass: 'quota' }, ['auth']).excludeErrorClass
    ).toBeUndefined()
  })

  it('counts a time range as one active filter', () => {
    expect(activeFilterCount({ startTime: 1, endTime: 2, model: 'm' })).toBe(2)
  })
})

describe('scheduler versus capacity queue timings', () => {
  it('does not relabel historical selection elapsed time as actual queue residence', () => {
    expect(queueWaitMs([attempt({ waitMs: 5500 })])).toBeNull()
    expect(
      queueWaitMs([attempt({ waitMs: 250, queueWaitMs: 0, schedulingMs: 250 })])
    ).toBe(0)
    const parts = latencySegments({
      waitMs: 5500,
      firstByteMs: 6000,
      ttftMs: 6200,
      generationMs: 2000,
      durationMs: 8500,
    })
    expect(parts?.find((part) => part.key === 'wait')?.label).toBe(
      '调度与排队（未拆分）'
    )
  })
  it('shows measured scheduling and queue time as separate non-overlapping segments', () => {
    const parts = latencySegments({
      waitMs: 500,
      queueWaitMs: 300,
      schedulingMs: 200,
      firstByteMs: 1000,
      ttftMs: 1100,
      generationMs: 500,
      durationMs: 1600,
    })
    expect(parts?.map((part) => [part.key, part.ms])).toEqual([
      ['scheduling', 200],
      ['wait', 300],
      ['prefill', 500],
      ['tokenWait', 100],
      ['generation', 400],
      ['finalization', 100],
    ])
  })
})

describe('failedOnly filter search & query serialization (#1213)', () => {
  it('round-trips failedOnly through URL search and serializes failed_only=1', () => {
    const search = validateLogsSearch({ failedOnly: '1', statusCode: '200' })
    expect(search.failedOnly).toBe(true)
    expect(search.statusCode).toBe(200)
    const filters = searchToFilters(search)
    expect(filters.failedOnly).toBe(true)
    expect(filtersToSearch(filters)).toEqual({
      failedOnly: true,
      statusCode: 200,
    })
    expect(activeFilterCount(filters)).toBe(2)
    const qs = usageLogFiltersQuery(filtersToApi(filters, []))
    expect(qs.get('failed_only')).toBe('1')
    expect(qs.get('status_code')).toBe('200')
  })
})

describe('in-flight log helpers and stable row key', () => {
  it('keeps the same row key when transitioning from Redis temp id to PG id', () => {
    const inFlightKey = logRowKey({ id: '0', requestId: 'req_abc123' })
    const livePrefixKey = logRowKey({
      id: 'live_req_abc123',
      requestId: 'req_abc123',
    })
    const persistedKey = logRowKey({
      id: 'log_9f8e7d6c5b4a',
      requestId: 'req_abc123',
    })
    expect(inFlightKey).toBe('req:req_abc123')
    expect(livePrefixKey).toBe(inFlightKey)
    expect(persistedKey).toBe(inFlightKey)
    expect(logRowKey({ id: 'log_legacy_1', requestId: null })).toBe(
      'id:log_legacy_1'
    )
  })

  it('detects in-flight rows via in_flight flag or statusCode==null with _live', () => {
    expect(
      isInFlightLog({ in_flight: true, statusCode: null, _live: null })
    ).toBe(true)
    expect(
      isInFlightLog({ statusCode: null, _live: { phase: 'routing' } })
    ).toBe(true)
    expect(
      isInFlightLog({
        in_flight: false,
        statusCode: 200,
        _live: { phase: 'finalizing' },
      })
    ).toBe(false)
    expect(isInFlightLog({ statusCode: null, _live: null })).toBe(false)
    expect(isInFlightLog({ statusCode: 200, _live: null })).toBe(false)
  })

  it('maps live phases to Chinese labels and distinct styles', () => {
    expect(livePhaseLabel('routing')).toBe('路由中')
    expect(livePhaseLabel('retrying')).toBe('重试中')
    expect(livePhaseLabel('streaming')).toBe('输出中')
    expect(livePhaseLabel('finalizing')).toBe('收尾中')
    expect(livePhaseLabel(null)).toBe('进行中')
    expect(livePhaseBadgeClass('retrying')).toContain('amber')
    expect(livePhaseBadgeClass('streaming')).toContain('sky')
  })

  it('resolves live node name, metadata, and deduplicates rows by stable key', () => {
    const row = {
      id: '0',
      requestId: 'req_1',
      createdAt: '2026-11-28T10:00:00.000Z',
      vmId: null,
      vmName: null,
      accountId: null,
      providerName: null,
      attemptCount: null,
      ttftMs: null,
      providerChain: [],
      in_flight: true,
      _live: {
        phase: 'streaming',
        attempt_count: 2,
        started_at: 1795860000000,
        ttft_ms: 350,
        vm_id: 'vm-2',
        active_provider: 'slot-02',
      },
    } as unknown as UsageLogRow
    expect(liveProviderName(row)).toBe('slot-02')
    expect(resolveLiveMeta(row)).toMatchObject({
      phase: 'streaming',
      attemptCount: 2,
      startedAtMs: 1795860000000,
      ttftMs: 350,
      vmId: 'vm-2',
      activeProvider: 'slot-02',
    })
    const deduped = dedupeUsageLogs([
      { ...row, id: 'log_final', in_flight: false, statusCode: 200 },
      row,
    ])
    expect(deduped).toHaveLength(1)
    expect(deduped[0].id).toBe('log_final')
  })

  it('maps gateway_protocol error class to caution tone instead of bad fallback', () => {
    expect(ERROR_CLASS_TONE.gateway_protocol).toBe('caution')
    expect(
      errorClassTone({
        error_class: 'gateway_protocol',
        error_label: '协议不兼容',
      })
    ).toMatchObject({
      key: 'gateway_protocol',
      cls: 'caution',
      label: '协议不兼容',
    })
  })

  it('prefers vmCode in log display helpers, strips double gemini prefix, and classifies provider dots', () => {
    expect(
      slotCodeFromLog({
        vmCode: 'g-01',
        vmId: 'gemini:gemini-abc123',
        vmName: 'Gemini One',
        providerName: 'alice@gmail.com',
      })
    ).toBe('g-01')
    expect(
      slotCodeFromLog({
        vmId: 'gemini:gemini-abc123',
      })
    ).toBe('gemini-abc123')
    expect(providerDotClass('vm-a-01')).toContain('--tier-pro-solid')
    expect(providerDotClass('vm-c-02')).toContain('--tier-codex-solid')
    expect(providerDotClass('g-03')).toContain('--tier-gemini-solid')
    expect(providerDotClass('custom')).toBeNull()

    const chainAttempt = attempt({
      attemptNumber: 1,
      vmCode: 'vm-a-05',
      vmId: 'vm-05',
      vmName: 'Slot 5',
      downstreamCommitted: true,
    })
    expect(chainItemName(chainAttempt)).toBe('vm-a-05')
    expect(
      finalProviderName({
        vmCode: 'vm-a-05',
        vmId: 'vm-05',
        vmName: 'Slot 5',
        providerName: 'a@b.com',
        providerChain: [chainAttempt],
      } as unknown as UsageLogRow)
    ).toBe('vm-a-05')
    expect(
      liveProviderName({
        createdAt: '2026-11-28T00:00:00Z',
        attemptCount: 1,
        ttftMs: null,
        vmId: 'gemini:gemini-1',
        vmCode: 'g-02',
        accountId: null,
        _live: {
          phase: 'streaming',
          vm_code: 'g-02',
          vm_id: 'gemini:gemini-1',
        },
      } as unknown as UsageLogRow)
    ).toBe('g-02')
  })

  it('provides non-2xx error badge tooltips, zh-CN labels, and full-text q filter roundtrip', () => {
    expect(
      statusBadgeTooltip(429, 'upstream_error', 'rate_limit', '触发限流')
    ).toBe('触发限流（rate_limit）')
    expect(statusBadgeTooltip(503, null, null, null)).toBe('HTTP 503')
    expect(selectionReasonLabel('failover')).toBe('故障切换')
    expect(selectionReasonLabel('rust-scheduler')).toBe('Rust 调度器')
    expect(selectionReasonLabel('session_hit')).toBe('粘性会话')
    expect(selectionReasonLabel('session_hit_after_wait')).toBe(
      '粘性会话（排队后命中）'
    )
    expect(selectionReasonLabel('session_stand_in_hit')).toBe(
      '粘性会话（替代节点）'
    )
    expect(terminalStateLabel('failed_retryable')).toBe('可重试失败')
    expect(stopReasonLabel('end_turn')).toContain('正常结束')
    expect(livePhaseLabel('upstream')).toBe('请求中')
    expect(livePhaseBadgeClass('upstream')).toContain('bg-cyan-100')
    expect(viaLabel('crag-uds')).toBe('CRAG 内核 (crag-uds)')
    expect(viaLabel('codex-uds')).toBe('Codex 内核 (codex-uds)')
    expect(viaLabel('api-direct')).toBe('API 直连 (api-direct)')
    expect(viaLabel('craggemini')).toBe('CRAGGemini (craggemini)')
    expect(viaLabel('gemini_api_key')).toBe('Gemini API Key (gemini_api_key)')
    expect(viaLabel('codex-search')).toBe('Codex 搜索 (codex-search)')
    expect(viaLabel('codex-images')).toBe('Codex 图像 (codex-images)')
    expect(viaLabel('crag-gemini')).toContain('CRAGGemini')

    const validated = validateLogsSearch({ q: '  rate_limit  ' })
    expect(validated.q).toBe('rate_limit')
    const filters = searchToFilters(validated)
    expect(activeFilterCount(filters)).toBe(1)
    expect(filtersToSearch(filters)).toEqual({ q: 'rate_limit' })
    const apiFilters = filtersToApi(filters, [])
    expect(apiFilters.q).toBe('rate_limit')
    expect(usageLogFiltersQuery(apiFilters).get('q')).toBe('rate_limit')
  })

  it('labels Gemini requests without a client session as 第三方', () => {
    const row = {
      clientSessionId: null,
      vmId: 'gemini:gemini-1',
      model: 'gemini-3-flash',
      originalModel: null,
    }
    expect(clientSessionLabel(row)).toBe('第三方')
    // Rejected before an account was picked.
    expect(clientSessionLabel({ ...row, vmId: null })).toBe('第三方')
    expect(clientSessionLabel({ ...row, clientSessionId: 'abc' })).toBe('abc')
    expect(
      clientSessionLabel({ ...row, vmId: 'vm-a-01', model: 'claude-opus-5' })
    ).toBeNull()
  })

  it.each([
    ['sticky', true],
    ['session_hit', true],
    ['session_hit_after_wait', true],
    ['session_stand_in_hit', true],
    ['tier_ranked', false],
    ['machine_home_hit', false],
    ['subagent_follow_parent', false],
    [null, false],
    [undefined, false],
    ['', false],
  ])('classifies sticky selection reason %s as %s', (reason, expected) => {
    expect(isStickySelectionReason(reason)).toBe(expected)
  })

  it('computes displayInputTokens and displayTotalTokens including cached and hidden injected prompt tokens', () => {
    expect(
      displayInputTokens({
        inputTokens: 13,
        cacheCreationInputTokens: 12400,
        cacheReadInputTokens: 0,
      })
    ).toBe(12413)
    expect(
      displayInputTokens({
        inputTokens: 13,
        cacheCreationInputTokens: 0,
        cacheReadInputTokens: 0,
        actualInputTokens: 11813,
      })
    ).toBe(11813)
    expect(
      displayTotalTokens({
        totalTokens: 33,
        inputTokens: 13,
        outputTokens: 20,
        cacheCreationInputTokens: 0,
        cacheReadInputTokens: 0,
        actualInputTokens: 11813,
      })
    ).toBe(11833)
  })
})

describe('progressive cache-read token color scale', () => {
  it.each<[number | null | undefined, CacheReadTokenTier, string]>([
    [null, 'none', '0'],
    [undefined, 'none', '0'],
    [Number.NaN, 'none', '0'],
    [Number.POSITIVE_INFINITY, 'none', '0'],
    [Number.NEGATIVE_INFINITY, 'none', '0'],
    [-1, 'none', '0'],
    [0, 'none', '0'],
    [1, 'low', '<100K'],
    [99_999, 'low', '<100K'],
    [100_000, 't100k', '100K+'],
    [199_999, 't100k', '100K+'],
    [200_000, 't200k', '200K+'],
    [299_999, 't200k', '200K+'],
    [300_000, 't300k', '300K+'],
    [399_999, 't300k', '300K+'],
    [400_000, 't400k', '400K+'],
    [499_999, 't400k', '400K+'],
    [500_000, 't500k', '500K+'],
    [749_999, 't500k', '500K+'],
    [750_000, 't750k', '750K+'],
    [999_999, 't750k', '750K+'],
    [1_000_000, 't1m', '1M+'],
    [1_999_999, 't1m', '1M+'],
    [2_000_000, 't2m', '2M+'],
    [5_000_000, 't2m', '2M+'],
  ])(
    'maps %s cache-read tokens to tier %s (%s)',
    (tokens, expectedTier, expectedLabel) => {
      expect(cacheReadTokenTier(tokens)).toBe(expectedTier)
      const style = cacheReadTokenStyle(tokens)
      expect(style.tier).toBe(expectedTier)
      expect(style.label).toBe(expectedLabel)
      expect(cacheReadTokenClass(tokens)).toBe(style.className)
    }
  )

  it('assigns a distinct color class to every progressive tier above none', () => {
    const representativeTokens = [
      0, 50_000, 100_000, 200_000, 300_000, 400_000, 500_000, 750_000,
      1_000_000, 2_000_000,
    ]
    const styles = representativeTokens.map((n) => cacheReadTokenStyle(n))
    const allClasses = styles.map((s) => s.className)
    expect(new Set(allClasses).size).toBe(10)

    const progressiveStyles = styles.slice(1)
    expect(new Set(progressiveStyles.map((s) => s.tier)).size).toBe(9)
    expect(new Set(progressiveStyles.map((s) => s.className)).size).toBe(9)

    // 100K+ tiers carry explicit dark-mode contrast classes; 1M+ tiers add pill highlight.
    for (const style of styles.slice(2)) {
      expect(style.className).toContain('dark:text-')
    }
    expect(cacheReadTokenClass(400_000)).toContain('text-amber-600')
    expect(cacheReadTokenClass(500_000)).toContain('text-orange-600')
    expect(cacheReadTokenClass(750_000)).toContain('text-rose-600')
    expect(cacheReadTokenClass(1_000_000)).toContain('bg-fuchsia-100/75')
    expect(cacheReadTokenClass(2_000_000)).toContain('bg-purple-100/85')
    expect(cacheReadTokenClass(2_000_000)).toContain('ring-1')
  })
})

describe('hasFastMode', () => {
  it.each(['fast', 'priority'])(
    'recognizes OpenAI %s with standard speed',
    (serviceTier) => {
      const row = {
        speed: 'standard',
        serviceTier,
        upstreamServiceTier: 'default',
      }
      expect(hasFastMode(row as UsageLogRow)).toBe(true)
    }
  )

  it('keeps standard and ultrafast separate and preserves Anthropic fast', () => {
    expect(hasFastMode({ serviceTier: 'standard' } as UsageLogRow)).toBe(false)
    expect(hasFastMode({ serviceTier: 'ultrafast' } as UsageLogRow)).toBe(false)
    expect(hasFastMode({ speed: 'fast' } as UsageLogRow)).toBe(true)
  })
})

describe('retry-chain scheduling timing regression', () => {
  it('separates the observed legacy FIFO wait from upstream response time', () => {
    const timings = chainTimings([
      attempt({ waitMs: null, queueWaitMs: 25987, schedulingMs: 25987 }),
      attempt({ waitMs: null, queueWaitMs: 0, schedulingMs: 3657 }),
    ])
    expect(timings).toEqual({
      waitMs: 29644,
      queueWaitMs: 25987,
      schedulingMs: 3657,
    })
    const parts = latencySegments({
      ...timings,
      firstByteMs: 30728,
      ttftMs: 33527,
      generationMs: 3102,
      durationMs: 33830,
    })!
    expect(parts.find((p) => p.key === 'prefill')?.ms).toBe(1084)
    expect(parts.reduce((total, p) => total + p.ms, 0)).toBe(33830)
  })

  it('sums exclusive timings across retries, preserving measured zero', () => {
    const chain = [
      attempt({ waitMs: 26000, queueWaitMs: 25987, schedulingMs: 13 }),
      attempt({ waitMs: 3657, queueWaitMs: 0, schedulingMs: 3657 }),
    ]
    expect(chainTimings(chain)).toEqual({
      waitMs: 29657,
      queueWaitMs: 25987,
      schedulingMs: 3670,
    })
    expect(queueWaitMs(chain)).toBe(25987)
    expect(
      queueWaitMs([attempt({ queueWaitMs: 10 }), attempt({ queueWaitMs: 20 })])
    ).toBe(30)
    expect(chainTimings([])).toEqual({
      waitMs: null,
      queueWaitMs: null,
      schedulingMs: null,
    })
  })

  it('keeps missing or invalid historical measurements unknown', () => {
    expect(chainTimings([attempt({ waitMs: 5500 })])).toEqual({
      waitMs: 5500,
      queueWaitMs: null,
      schedulingMs: null,
    })
    expect(queueWaitMs([attempt({ queueWaitMs: Number.NaN })])).toBeNull()
    expect(queueWaitMs([attempt({ queueWaitMs: 20 }), attempt({})])).toBeNull()
  })
})

describe('measured retry timing', () => {
  it('includes queue residence across retries', () => {
    expect(
      queueWaitMs([attempt({ queueWaitMs: 10 }), attempt({ queueWaitMs: 20 })])
    ).toBe(30)
  })
  it('uses the recorded split without a legacy wait total', () => {
    const parts = latencySegments({
      waitMs: null,
      queueWaitMs: 25987,
      schedulingMs: 3657,
      firstByteMs: 30728,
      ttftMs: 33527,
      generationMs: 3102,
      durationMs: 33830,
    })!
    expect(parts.find((p) => p.key === 'prefill')?.ms).toBe(1084)
  })
})
