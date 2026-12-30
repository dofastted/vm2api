import type {
  Vm,
  VmDetailPayload,
  VmUsageStats,
  VmUsageStatsDay,
} from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import { buildCycleComparisonView } from './detail-cycle-model'
import {
  projectionView,
  shanghaiDay,
  summarizeUsageStats,
} from './vm-stats-model'

// 2026-09-29 20:00 UTC 已是上海 09-30 04:00：日界必须按 +8h 算。
const NOW = Date.parse('2026-09-29T20:00:00Z')

function day(d: string, over: Partial<VmUsageStatsDay> = {}): VmUsageStatsDay {
  return {
    day: d,
    requests: 0,
    errors: 0,
    input_tokens: 0,
    output_tokens: 0,
    cache_read_tokens: 0,
    cache_creation_tokens: 0,
    total_cost: 0,
    duration_ms_sum: 0,
    duration_n: 0,
    ...over,
  }
}

const stats = (history: VmUsageStatsDay[], days = 5): VmUsageStats => ({
  days,
  since: null,
  history,
  models: [],
  endpoints: [],
})

describe('summarizeUsageStats', () => {
  it('uses the Shanghai calendar day as the last bucket', () => {
    expect(shanghaiDay(NOW)).toBe('2026-09-30')
    const out = summarizeUsageStats(stats([]), NOW)
    expect(out?.points.map((p) => p.day)).toEqual([
      '2026-09-26',
      '2026-09-27',
      '2026-09-28',
      '2026-09-29',
      '2026-09-30',
    ])
  })

  it('averages over active days only, not idle ones', () => {
    const out = summarizeUsageStats(
      stats([
        day('2026-09-28', { requests: 10, total_cost: 4, input_tokens: 100 }),
        day('2026-09-30', { requests: 30, total_cost: 8, output_tokens: 300 }),
      ]),
      NOW
    )
    expect(out?.summary.activeDays).toBe(2)
    expect(out?.summary.avgDailyCost).toBe(6)
    expect(out?.summary.avgDailyRequests).toBe(20)
    expect(out?.summary.today.requests).toBe(30)
    expect(out?.summary.highestCost?.day).toBe('2026-09-30')
    expect(out?.summary.highestRequests?.day).toBe('2026-09-30')
  })

  it('weights response time by request count and reports null without timings', () => {
    const out = summarizeUsageStats(
      stats([
        day('2026-09-29', { requests: 1, duration_ms_sum: 100, duration_n: 1 }),
        day('2026-09-30', { requests: 3, duration_ms_sum: 900, duration_n: 3 }),
      ]),
      NOW
    )
    expect(out?.summary.avgMs).toBe(250)
    const none = summarizeUsageStats(
      stats([day('2026-09-30', { requests: 2 })]),
      NOW
    )
    expect(none?.summary.avgMs).toBeNull()
  })

  it('returns no highest day and zero averages for an idle slot', () => {
    const out = summarizeUsageStats(stats([]), NOW)
    expect(out?.summary.highestCost).toBeNull()
    expect(out?.summary.avgDailyRequests).toBe(0)
    expect(summarizeUsageStats(null, NOW)).toBeNull()
  })
})

describe('projectionView', () => {
  it('names the window the capacity came from', () => {
    expect(
      projectionView(
        { source: 'current', total_usd: 30, remaining_usd: 18 },
        null,
        false
      )
    ).toEqual({ remaining: 18, total: 30, basis: '按本窗口用量推算' })
    expect(
      projectionView(
        { source: 'previous', total_usd: 50, remaining_usd: 49 },
        null,
        true
      ).basis
    ).toBe('本窗口用量太少，按上个窗口容量推算')
  })

  it('explains both paths when there is no number', () => {
    const live = {
      status: 'low_usage' as const,
      spent_usd: 1,
      total_usd: null,
      remaining_usd: null,
      total_tokens: null,
      used_ratio: 0.02,
    }
    const none = { source: null, total_usd: null, remaining_usd: null }
    expect(projectionView(none, live, false)).toEqual({
      remaining: null,
      total: null,
      basis: '用量<5%；上个窗口暂无记录',
    })
    expect(projectionView(null, null, true).basis).toBe(
      '本窗口暂无估算；上个窗口数据不足以推算'
    )
  })
})

describe('buildCycleComparisonView', () => {
  const CYCLE_NOW = Date.parse('2026-12-30T10:00:00Z')

  it('builds single-credential 5H and 7D cycle comparisons from summary-only backend payload', () => {
    const slot: Vm = {
      id: 'vm-01',
      platform: 'anthropic',
      email: 'alice@example.com',
      has_token: true,
      utilization_5h: 0.4,
      utilization_7d: 0.5,
      reset_5h: '2026-12-30T13:00:00Z',
      reset_7d: '2027-01-03T10:00:00Z',
    }
    const billing: VmDetailPayload['billing'] = {
      cycle_comparison: {
        credential_key: 'anthropic:acct-uuid-1234',
        storage: 'summary_only',
        window_5h: {
          current: {
            start: '2026-12-30T08:00:00Z',
            end: '2026-12-30T13:00:00Z',
            used_ratio: 0.4,
            requests: 20,
            input_tokens: 1000,
            output_tokens: 500,
            cache_read_tokens: 200,
            cache_creation_tokens: 100,
            tokens: 1800,
            total_cost: 8,
            unpriced: 0,
            estimated_total_usd: 20,
            remaining_usd: 12,
            coverage_complete: true,
          },
          previous: {
            start: '2026-12-30T03:00:00Z',
            end: '2026-12-30T08:00:00Z',
            used_ratio: 0.8,
            requests: 40,
            input_tokens: 2000,
            output_tokens: 1000,
            cache_read_tokens: 400,
            cache_creation_tokens: 200,
            tokens: 3600,
            total_cost: 16,
            unpriced: 0,
            coverage_complete: true,
            estimated_total_usd: 20,
            source: 'persisted',
          },
          projection: {
            source: 'current',
            total_usd: 20,
            remaining_usd: 12,
          },
          delta: {
            cost_diff_usd: -8,
            cost_diff_pct: -50,
            tokens_diff: -1800,
            requests_diff: -20,
            used_ratio_diff: -0.4,
            estimated_total_diff_usd: 0,
          },
        },
        window_7d: {
          current: {
            start: '2026-12-27T10:00:00Z',
            end: '2027-01-03T10:00:00Z',
            used_ratio: 0.5,
            requests: 120,
            input_tokens: 10000,
            output_tokens: 5000,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            tokens: 15000,
            total_cost: 80,
            unpriced: 0,
            estimated_total_usd: 160,
            remaining_usd: 80,
            coverage_complete: true,
          },
          previous: {
            start: '2026-12-20T10:00:00Z',
            end: '2026-12-27T10:00:00Z',
            used_ratio: 0.6,
            requests: 140,
            input_tokens: 12000,
            output_tokens: 6000,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            tokens: 18000,
            total_cost: 90,
            unpriced: 0,
            coverage_complete: true,
            estimated_total_usd: 150,
            source: 'persisted',
          },
          projection: {
            source: 'previous',
            total_usd: 150,
            remaining_usd: 70,
          },
          delta: {
            cost_diff_usd: -10,
            cost_diff_pct: -11.1,
            tokens_diff: -3000,
            requests_diff: -20,
            used_ratio_diff: -0.1,
            estimated_total_diff_usd: 10,
          },
        },
      },
    }

    const view = buildCycleComparisonView(slot, billing, CYCLE_NOW)
    expect(view.applicable).toBe(true)
    expect(view.weeklyOnly).toBe(false)
    expect(view.storageSummaryOnly).toBe(true)
    expect(view.credentialTag).toBe('alice@example.com')
    expect(view.cycles.map((c) => c.kind)).toEqual(['5h', '7d'])

    const [c5, c7] = view.cycles
    expect(c5.previous.hasRecord).toBe(true)
    expect(c5.previous.usedPct).toBe(80)
    expect(c5.previous.sourceLabel).toBe('持久化摘要')
    expect(c5.current.usedPct).toBe(40)
    expect(c5.projection.remaining).toBe(12)
    expect(c5.delta?.costDiffUsd).toBe(-8)
    expect(c5.delta?.ratioDiffPct).toBeCloseTo(-40, 4)

    expect(c7.previous.estimatedTotalUsd).toBe(150)
    expect(c7.current.resetCountdown).toBeTruthy()
    expect(c7.projection.remaining).toBe(70)
    expect(c7.delta?.estimatedTotalDiffUsd).toBe(10)
  })

  it('omits the 5h cycle completely for weekly-only Codex plans and disables API key / SIWC slots', () => {
    const weeklyCodex: Vm = {
      id: 'vm-cx',
      platform: 'openai',
      plan_type: 'prolite',
      has_token: true,
      utilization_7d: 0.3,
    }
    const weeklyView = buildCycleComparisonView(weeklyCodex, {}, CYCLE_NOW)
    expect(weeklyView.applicable).toBe(true)
    expect(weeklyView.weeklyOnly).toBe(true)
    expect(weeklyView.cycles.map((c) => c.kind)).toEqual(['7d'])

    const apiKeyVm: Vm = {
      id: 'vm-key',
      platform: 'anthropic',
      credential_mode: 'apikey',
      has_token: true,
    }
    expect(buildCycleComparisonView(apiKeyVm, {}, CYCLE_NOW).applicable).toBe(
      false
    )

    const siwcVm: Vm = {
      id: 'vm-siwc',
      platform: 'openai',
      siwc: { email: 'siwc@example.com' },
    }
    expect(buildCycleComparisonView(siwcVm, {}, CYCLE_NOW).applicable).toBe(
      false
    )

    // Unbound empty slot without credential or archived cycle summary must not render empty cards
    const unboundVm: Vm = {
      id: 'vm-empty',
      platform: 'anthropic',
      has_token: false,
    }
    expect(buildCycleComparisonView(unboundVm, {}, CYCLE_NOW).applicable).toBe(
      false
    )
  })

  it('never fabricates a previous-cycle capacity estimate when coverage_complete is false', () => {
    const slot: Vm = {
      id: 'vm-partial',
      platform: 'anthropic',
      has_token: true,
      email: 'partial@example.com',
      utilization_5h: 0.4,
      reset_5h: '2026-12-30T13:00:00Z',
    }
    const billing: VmDetailPayload['billing'] = {
      prev_window_5h: {
        start: '2026-12-30T03:00:00Z',
        end: '2026-12-30T08:00:00Z',
        used_ratio: 0.8,
        requests: 5,
        input_tokens: 100,
        output_tokens: 100,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        tokens: 200,
        total_cost: 2.0,
        unpriced: 0,
        coverage_complete: false,
        estimated_total_usd: null,
        source: 'logs',
      },
    }
    const view = buildCycleComparisonView(slot, billing, CYCLE_NOW)
    const c5 = view.cycles.find((c) => c.kind === '5h')!
    expect(c5.previous.hasRecord).toBe(true)
    expect(c5.previous.coverageComplete).toBe(false)
    expect(c5.previous.estimatedTotalUsd).toBeNull()
    expect(c5.delta?.estimatedTotalDiffUsd).toBeNull()
  })

  it('maps persisted recent_cycles_5h and recent_cycles_7d and guards unpriced/incomplete capacity estimates', () => {
    const slot: Vm = {
      id: 'vm-cc-hist',
      platform: 'anthropic',
      has_token: true,
      utilization_5h: 0.3,
      utilization_7d: 0.5,
      reset_5h: '2026-12-30T15:00:00Z',
      reset_7d: '2027-01-03T10:00:00Z',
    }
    const billing: VmDetailPayload['billing'] = {
      cycle_comparison: {
        credential_key: 'anthropic:acct-hist',
        storage: 'summary_only',
        window_5h: {
          current: {
            start: '2026-12-30T10:00:00Z',
            end: '2026-12-30T15:00:00Z',
            used_ratio: 0.3,
            requests: 12,
            input_tokens: 1000,
            output_tokens: 500,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            tokens: 1500,
            total_cost: 6.0,
            unpriced: 0,
          },
          previous: null,
          projection: null,
          delta: null,
        },
        window_7d: {
          current: {
            start: '2026-12-27T10:00:00Z',
            end: '2027-01-03T10:00:00Z',
            used_ratio: 0.5,
            requests: 80,
            input_tokens: 5000,
            output_tokens: 2000,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            tokens: 7000,
            total_cost: 90.0,
            unpriced: 0,
          },
          previous: null,
          projection: null,
          delta: null,
        },
        recent_cycles_5h: [
          {
            start: '2026-12-30T05:00:00Z',
            end: '2026-12-30T10:00:00Z',
            used_ratio: 0.8,
            requests: 20,
            tokens: 3000,
            total_cost: 16.0,
            unpriced: 0,
            estimated_total_usd: 20.0,
            coverage_complete: true,
          },
          {
            start: '2026-12-30T00:00:00Z',
            end: '2026-12-30T05:00:00Z',
            used_ratio: 0.5,
            requests: 10,
            tokens: 1200,
            total_cost: 9.0,
            unpriced: 1,
            estimated_total_usd: 18.0,
            coverage_complete: true,
          },
        ],
        recent_cycles_7d: [
          {
            start: '2026-12-20T10:00:00Z',
            end: '2026-12-27T10:00:00Z',
            used_ratio: 0.6,
            requests: 140,
            tokens: 20000,
            total_cost: 120.0,
            unpriced: 0,
            coverage_complete: true,
          },
        ],
      },
    }
    const view = buildCycleComparisonView(slot, billing, CYCLE_NOW)
    const c5 = view.cycles.find((c) => c.kind === '5h')!
    const c7 = view.cycles.find((c) => c.kind === '7d')!
    expect(c5.recentCycles).toHaveLength(2)
    expect(c5.recentCycles[0].estimatedTotalUsd).toBe(20)
    // unpriced > 0 MUST clear estimatedTotalUsd
    expect(c5.recentCycles[1].estimatedTotalUsd).toBeNull()
    expect(c7.recentCycles).toHaveLength(1)
    expect(c7.recentCycles[0].estimatedTotalUsd).toBe(200)
  })

  it('never renders cycle comparison for an explicitly unbound slot even if stale billing is present', () => {
    const unbound: Vm = {
      id: 'vm-empty',
      platform: 'anthropic',
      has_token: false,
    }
    const staleBilling: VmDetailPayload['billing'] = {
      prev_window_5h: {
        start: '2026-12-30T05:00:00Z',
        end: '2026-12-30T10:00:00Z',
        used_ratio: 0.8,
        requests: 20,
        input_tokens: 1000,
        output_tokens: 500,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        tokens: 1500,
        total_cost: 16,
        unpriced: 0,
      },
    }
    expect(
      buildCycleComparisonView(unbound, staleBilling, CYCLE_NOW).applicable
    ).toBe(false)
  })
})
