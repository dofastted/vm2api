import type { Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import {
  bladeState,
  buildRacks,
  codexWindowMode,
  rackTotals,
  summaryWindows,
  vmWindows,
  zoneCounts,
} from './vm-rack-model'
import { windowTiming } from './window-timing'

function vm(over: Partial<Vm> = {}): Vm {
  return {
    id: 'vm-01',
    has_token: true,
    has_refresh: true,
    schedulable: true,
    schedule_state: 'on',
    availability: { key: 'ok', usable: true, text: '可用' },
    utilization_5h: 0.2,
    utilization_7d: 0.4,
    ...over,
  }
}

const bad = (over: Partial<Vm> = {}) =>
  vm({
    availability: {
      key: 'bad',
      usable: false,
      text: '无效凭证',
      reason: 'credential_refresh_failed',
    },
    refresh_error: 'invalid_grant',
    ...over,
  })

const revoked = (over: Partial<Vm> = {}) =>
  vm({
    schedulable: false,
    schedule_disabled_reason: 'oauth_revoked',
    refresh_error: 'oauth_revoked',
    availability: {
      key: 'off',
      usable: false,
      text: '调度关',
      reason: 'oauth_revoked',
    },
    ...over,
  })

const off = (over: Partial<Vm> = {}) =>
  vm({
    schedulable: false,
    schedule_state: 'off',
    schedule_manual: true,
    availability: {
      key: 'off',
      usable: false,
      text: '调度关',
      reason: 'disabled',
    },
    ...over,
  })

describe('zones', () => {
  it('collapses all statuses into two top-level states (available / unavailable) while keeping restricted in available', () => {
    const restricted = vm({
      id: 'res',
      availability_state: 'available',
      restricted: true,
      restrict_reasons: ['rate_limited_429'],
      restriction_text: '429 冷却中',
    })
    expect(
      zoneCounts([
        vm(),
        restricted,
        bad({ id: 'b' }),
        revoked({ id: 'r' }),
        off({ id: 'o' }),
      ])
    ).toEqual({
      available: 2,
      unavailable: 3,
    })
  })
})

describe('buildRacks', () => {
  const rows = [
    vm({ id: 'a', node_id: 'n-2', node_name: 'netcup-02' }),
    vm({ id: 'b' }),
    bad({ id: 'c', node_id: 'n-2', node_name: 'netcup-02' }),
    vm({ id: 'd', node_id: 'n-1' }),
    off({ id: 'e' }),
  ]

  it('puts the control plane first, then nodes by label, falling back to node_id', () => {
    expect(buildRacks(rows).map((r) => [r.nodeId, r.label])).toEqual([
      [null, '本机'],
      ['n-1', 'n-1'],
      ['n-2', 'netcup-02'],
    ])
  })

  it('segments each rack into available (with restricted sunk to bottom) and unavailable', () => {
    const restricted = vm({
      id: 'b-restricted',
      restricted: true,
      restrict_reasons: ['quota_gate_reached'],
    })
    const local = buildRacks([
      off({ id: 'e' }),
      restricted,
      vm({ id: 'b2' }),
      vm({ id: 'b1' }),
    ])[0]
    expect(
      local.zones.map((z) => [z.zone.key, z.vms.map((v) => v.id)])
    ).toEqual([
      ['available', ['b2', 'b1', 'b-restricted']],
      ['unavailable', ['e']],
    ])
  })

  it('drops racks with nothing left after a zone filter', () => {
    const unavailable = buildRacks(rows, 'unavailable')
    expect(unavailable.map((r) => r.nodeId)).toEqual([null, 'n-2'])
    expect(unavailable[0].vms.map((v) => v.id)).toEqual(['e'])
    expect(unavailable[1].vms.map((v) => v.id)).toEqual(['c'])
  })
})

describe('rackTotals', () => {
  it('combines execution seats with GPT concurrency, not retained sessions', () => {
    const t = rackTotals([
      vm({
        id: 'a',
        seats_used: 2,
        seats_max: 4,
        window_5h_cost: 1.5,
        window_5h_tokens: 100,
        window_7d_cost: 10,
        window_7d_tokens: 900,
        total_cost: 40,
        total_tokens: 5000,
      }),
      vm({
        id: 'b',
        platform: 'openai',
        seats_max: null,
        seats_used: null,
        session_active: 5,
        session_max: 9,
        inflight: 1,
        max_concurrency: 2,
        window_7d_cost: 2,
        total_cost: 3,
      }),
    ])
    expect(t).toMatchObject({ seatsUsed: 3, seatsMax: 6, seatsUnknown: 0 })
    expect(t.ledger.map((r) => [r.key, r.cost, r.tokens])).toEqual([
      ['5h', 1.5, 100],
      ['7d', 12, 900],
      ['total', 43, 5000],
    ])
    expect(t.groups.available).toBe(2)
    expect(t.groups.unavailable).toBe(0)
  })

  it('counts missing GPT readings as unknown and skips slots without a cap', () => {
    const t = rackTotals([
      vm({ id: 'a', platform: 'openai', max_concurrency: 4 }),
      vm({ id: 'b', platform: 'openai', inflight: 2 }),
    ])
    expect(t).toMatchObject({ seatsUsed: 0, seatsMax: 4, seatsUnknown: 1 })
  })

  it('prefers the usage account row over the slot snapshot', () => {
    const row = vm({ id: 'a', account_uuid: 'u-1', window_5h_tokens: 5 })
    const t = rackTotals(
      [row],
      [{ account_id: 'u-1', vm_id: 'a', window_5h_tokens: 70 }]
    )
    expect(t.ledger[0].tokens).toBe(70)
  })

  it('keeps the mixed total label and amount stable across row order', () => {
    const archived = vm({
      id: 'archived',
      account_uuid: 'acct-1',
      lifetime_usage: { cost: 30, tokens: 300 },
      total_cost: 8,
      total_tokens: 80,
    })
    const retained = vm({
      id: 'retained',
      account_uuid: 'acct-2',
      total_cost: 12,
      total_tokens: 120,
    })
    const forward = rackTotals([archived, retained])
    const reverse = rackTotals([retained, archived])
    expect(forward.ledger[2]).toMatchObject({
      key: 'total',
      label: '总费用',
      cost: 42,
      tokens: 420,
    })
    expect(reverse.ledger[2]).toEqual(forward.ledger[2])
  })
})

describe('vmWindows', () => {
  it('keeps each Rust window paired with its own reset and distinguishes missing from zero', () => {
    const reset = '2026-12-17T11:00:00Z'
    const slot = vm({
      platform: 'openai',
      codex_usage: {
        quota: { utilization_5h: 0.99, utilization_7d: 0 },
        windows: [{ id: '5h', used_percent: 1, reset_at: reset }],
      },
    })
    expect(vmWindows(slot, Date.parse(reset) - 1)[0]).toMatchObject({
      pct: 1,
      reset,
    })
    const [five, seven] = vmWindows(slot, Date.parse(reset))
    expect(five).toMatchObject({ pct: null, note: '待刷新', reset: null })
    expect(seven.pct).toBe(0)
    expect(vmWindows(vm({ utilization_5h: null }))[0].pct).toBeNull()
  })

  it('shows measured Fable usage for Pro and Max after 5H and 7D', () => {
    const max = vmWindows(
      vm({
        subscription_type: 'max',
        usage_has_fable: true,
        utilization_7d_oi: 0.3,
        reset_7d_oi: '2099-01-01T00:00:00Z',
      })
    )
    expect(max.map((w) => w.key)).toEqual(['5h', '7d', 'fable'])
    expect(max[2].pct).toBe(30)
    const pro = vmWindows(
      vm({ subscription_type: 'pro', utilization_7d_oi: 0.2 })
    )
    expect(pro.map((w) => w.key)).toEqual(['5h', '7d', 'fable'])
    expect(pro[2].pct).toBe(20)
  })

  it('shows an unknown Fable window as unprobed instead of zero', () => {
    const windows = vmWindows(vm({ subscription_type: 'pro' }))
    expect(windows[2]).toMatchObject({
      key: 'fable',
      pct: null,
      note: '未探测',
    })
    expect(vmWindows(vm({ platform: 'openai' })).map((w) => w.key)).toEqual([
      '5h',
      '7d',
    ])
  })

  it('reports an unprobed or tokenless window as null, not 0%', () => {
    const r = vmWindows(vm({ utilization_5h: undefined }))
    expect(r[0].pct).toBeNull()
    expect(r[1].pct).toBe(40)
    expect(vmWindows(vm({ has_token: false })).map((w) => w.pct)).toEqual([
      null,
      null,
    ])
  })
})

describe('bladeState', () => {
  it('separates dead, vacant, unprobed and live slots', () => {
    expect(bladeState(bad())).toBe('dead')
    expect(bladeState(revoked())).toBe('dead')
    expect(bladeState(vm({ has_token: false, availability: undefined }))).toBe(
      'vacant'
    )
    expect(
      bladeState(vm({ utilization_5h: undefined, utilization_7d: undefined }))
    ).toBe('unprobed')
    expect(bladeState(vm({ utilization_5h: undefined }))).toBe('live')
  })
})

describe('Codex custom 24h window (#1744)', () => {
  it('renders 24H window as live with 24h timing instead of 5H/7D', () => {
    const now = Date.parse('2026-11-24T12:00:00Z')
    const resetAt = new Date(now + 12 * 3600_000).toISOString()
    const slot = vm({
      platform: 'openai',
      family: 'codex',
      utilization_5h: null,
      utilization_7d: null,
      codex_usage: {
        windows: [
          {
            id: '24h',
            label: '24h',
            used_percent: 1,
            window_minutes: 1440,
            reset_at: resetAt,
          },
        ],
      },
    })
    const rows = vmWindows(slot)
    expect(rows).toEqual([
      {
        key: '24h',
        label: '24H',
        pct: 1,
        note: null,
        reset: resetAt,
        windowMinutes: 1440,
      },
    ])
    expect(bladeState(slot)).toBe('live')
    const timing = windowTiming(rows[0], now)
    expect(timing.elapsedPct).toBeCloseTo(50, 5)
    expect(codexWindowMode(slot)).toBe('custom')
    expect(summaryWindows(slot, now).map((w) => w.key)).toEqual(['24h'])
  })
})

describe('codexWindowMode & weekly-only Codex accounts', () => {
  const now = Date.parse('2026-12-20T12:00:00Z')
  const reset5h = '2026-12-20T15:00:00Z'
  const reset7d = '2026-12-25T12:00:00Z'

  it('shows only 7D for weekly-only pro/prolite accounts (clean and legacy 5h-null payloads)', () => {
    const clean = vm({
      platform: 'openai',
      family: 'codex',
      utilization_5h: null,
      utilization_7d: 0.24,
      reset_5h: undefined,
      reset_7d: reset7d,
      codex_usage: {
        windows: [
          {
            id: '7d',
            label: '7d',
            used_percent: 24,
            window_minutes: 10080,
            reset_at: reset7d,
          },
        ],
      },
    })
    expect(codexWindowMode(clean)).toBe('weekly_only')
    expect(vmWindows(clean, now)).toEqual([
      {
        key: '7d',
        label: '7D',
        pct: 24,
        note: null,
        reset: reset7d,
        windowMinutes: 10080,
      },
    ])
    expect(summaryWindows(clean, now).map((w) => [w.key, w.label])).toEqual([
      ['7d', '7 天已用'],
    ])
    expect(bladeState(clean)).toBe('live')

    // Legacy / polluted backend payload with empty 5h placeholder (including phantom 300m).
    const legacy = vm({
      platform: 'openai',
      family: 'codex',
      utilization_5h: null,
      utilization_7d: 0,
      reset_5h: undefined,
      reset_7d: reset7d,
      codex_usage: {
        windows: [
          {
            id: '5h',
            label: '5h',
            used_percent: null,
            window_minutes: 300,
            reset_at: null,
          },
          {
            id: '7d',
            label: '7d',
            used_percent: 0,
            window_minutes: 10080,
            reset_at: reset7d,
          },
        ],
      },
    })
    expect(codexWindowMode(legacy)).toBe('weekly_only')
    expect(vmWindows(legacy, now).map((w) => [w.key, w.pct])).toEqual([
      ['7d', 0],
    ])

    // Expired weekly-only 7d stays single-window (pending refresh), never re-adds 5h.
    const expired = vm({
      platform: 'openai',
      family: 'codex',
      utilization_5h: null,
      utilization_7d: null,
      reset_5h: undefined,
      reset_7d: undefined,
      codex_usage: {
        windows: [
          {
            id: '7d',
            label: '7d',
            used_percent: 24,
            window_minutes: 10080,
            reset_at: '2026-12-20T11:00:00Z',
          },
        ],
      },
    })
    expect(codexWindowMode(expired)).toBe('weekly_only')
    expect(vmWindows(expired, now)).toEqual([
      {
        key: '7d',
        label: '7D',
        pct: null,
        note: '待刷新',
        reset: null,
        windowMinutes: 10080,
      },
    ])
  })

  it('keeps both 5H and 7D for dual-window team accounts', () => {
    const team = vm({
      platform: 'openai',
      family: 'codex',
      utilization_5h: 0.12,
      utilization_7d: 0.45,
      reset_5h: reset5h,
      reset_7d: reset7d,
      codex_usage: {
        windows: [
          {
            id: '5h',
            used_percent: 12,
            window_minutes: 300,
            reset_at: reset5h,
          },
          {
            id: '7d',
            used_percent: 45,
            window_minutes: 10080,
            reset_at: reset7d,
          },
        ],
      },
    })
    expect(codexWindowMode(team)).toBe('standard')
    expect(vmWindows(team, now).map((w) => [w.key, w.pct])).toEqual([
      ['5h', 12],
      ['7d', 45],
    ])
    expect(summaryWindows(team, now).map((w) => w.key)).toEqual(['5h', '7d'])
  })

  it('keeps both 5H and 7D placeholders for unprobed new accounts', () => {
    const unprobed = vm({
      platform: 'openai',
      family: 'codex',
      utilization_5h: null,
      utilization_7d: null,
      reset_5h: undefined,
      reset_7d: undefined,
      codex_usage: {
        windows: [
          { id: '5h', used_percent: null, reset_at: null },
          { id: '7d', used_percent: null, reset_at: null },
        ],
      },
    })
    expect(codexWindowMode(unprobed)).toBe('standard')
    expect(vmWindows(unprobed, now).map((w) => [w.key, w.pct])).toEqual([
      ['5h', null],
      ['7d', null],
    ])
    expect(summaryWindows(unprobed, now).map((w) => w.key)).toEqual([
      '5h',
      '7d',
    ])
    expect(bladeState(unprobed)).toBe('unprobed')
  })

  it('keeps custom 24h windows on actual window rows', () => {
    const custom = vm({
      platform: 'openai',
      family: 'codex',
      utilization_5h: null,
      utilization_7d: null,
      codex_usage: {
        windows: [
          {
            id: '24h',
            label: '24h',
            used_percent: 15,
            window_minutes: 1440,
            reset_at: reset5h,
          },
        ],
      },
    })
    expect(codexWindowMode(custom)).toBe('custom')
    expect(vmWindows(custom, now).map((w) => [w.key, w.pct])).toEqual([
      ['24h', 15],
    ])
  })
})
