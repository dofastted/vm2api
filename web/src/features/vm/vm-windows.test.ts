import type { Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import { codexWindowMode, summaryWindows, vmWindows } from './vm-windows'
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

  it.each([0, 1])(
    'expires the same Fable snapshot at reset (usage %s)',
    (usage) => {
      const reset = '2026-12-21T12:00:00Z'
      const slot = vm({
        usage_has_fable: true,
        utilization_7d_oi: usage,
        reset_7d_oi: reset,
      })
      expect(vmWindows(slot, Date.parse(reset) - 1)[2]).toMatchObject({
        key: 'fable',
        pct: usage * 100,
        reset,
      })
      expect(vmWindows(slot, Date.parse(reset))[2]).toMatchObject({
        key: 'fable',
        pct: null,
        reset: null,
        note: '待刷新',
      })
    }
  )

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
