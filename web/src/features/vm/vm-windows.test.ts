import type { Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import {
  degradationSaysItAll,
  fleetSummary,
  groupSlots,
  quotaLevel,
  shortWait,
  slotAction,
  slotQuota,
  slotReason,
  windowLeft,
} from './vm-brief-model'
import {
  codexWindowMode,
  matchesZone,
  needsAttention,
  vmListState,
  vmWindows,
  zoneOf,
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

describe('状态口径', () => {
  const restricted = vm({
    id: 'res',
    availability_state: 'available',
    restricted: true,
    restrict_reasons: ['rate_limited_429'],
    restriction_text: '429 冷却中',
  })
  const slots = [
    vm(),
    restricted,
    bad({ id: 'b' }),
    revoked({ id: 'r' }),
    off({ id: 'o' }),
  ]

  it('受限仍算可用，只在可用里再分一档', () => {
    expect(slots.map(zoneOf)).toEqual([
      'available',
      'available',
      'unavailable',
      'unavailable',
      'unavailable',
    ])
    expect(slots.map(vmListState)).toEqual([
      'normal',
      'restricted',
      'unavailable',
      'unavailable',
      'unavailable',
    ])
  })

  it('手动关闭的不算要人处理', () => {
    expect(slots.map(needsAttention)).toEqual([false, true, true, true, false])
    expect(fleetSummary(slots)).toMatchObject({
      total: 5,
      counts: { normal: 1, restricted: 1, unavailable: 3 },
      broken: 2,
    })
  })
})

describe('整队汇总', () => {
  it('占位合计用各自的口径，没有上报的标成未知而不是 0', () => {
    const claude = vm({ id: 'a', seats_used: 2, seats_max: 4 })
    const gpt = vm({
      id: 'b',
      platform: 'openai',
      session_active: 5,
      session_max: 9,
      inflight: 1,
      max_concurrency: 2,
    })
    expect(fleetSummary([claude, gpt])).toMatchObject({
      seats: { used: 7, max: 13, unlimited: false, unknown: false },
      requesting: 1,
    })
    const environment = {
      id: 'g',
      seats_max: 6,
      seats_used: null,
      gemini: { auth_method: 'oauth', auth_state: 'authorized', models: [] },
    } as unknown as Vm
    expect(fleetSummary([claude, environment]).seats).toMatchObject({
      used: 2,
      max: 10,
      unknown: true,
    })
  })

  it('一台都没有数据时请求和费用是空，不画成 0', () => {
    expect(fleetSummary([vm()])).toMatchObject({ health: null, cost: null })
    const measured = fleetSummary([
      vm({ id: 'a', today_cost: 1.5, health_24h: [[3, 1]] }),
      vm({ id: 'b', today_cost: 0, health_24h: [[2, 0]] }),
      vm({ id: 'c' }),
    ])
    expect(measured.cost).toBe(1.5)
    expect(measured.health?.reduce((sum, [ok, err]) => sum + ok + err, 0)).toBe(
      6
    )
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

  it('Fable 的重置时间过了就待刷新，不再给旧读数', () => {
    const at = Date.parse('2026-12-20T12:00:00Z')
    const slot = vm({
      subscription_type: 'max',
      utilization_7d_oi: 0.3,
      reset_7d_oi: new Date(at).toISOString(),
    })
    const fable = (now: number) =>
      vmWindows(slot, now).find((w) => w.key === 'fable')
    expect(fable(at - 60_000)).toMatchObject({ pct: 30, note: null })
    expect(fable(at)).toMatchObject({ pct: null, note: '待刷新', reset: null })
    expect(windowLeft(slot, 'fable', at - 60_000)).toBe(70)
    expect(windowLeft(slot, 'fable', at)).toBeNull()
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
    expect(vmWindows(slot, now).map((w) => w.key)).toEqual(['24h'])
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
    expect(vmWindows(clean, now).map((w) => [w.key, w.label])).toEqual([
      ['7d', '7D'],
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
    expect(vmWindows(team, now).map((w) => w.key)).toEqual(['5h', '7d'])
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
    expect(vmWindows(unprobed, now).map((w) => w.key)).toEqual(['5h', '7d'])
    expect(slotReason(unprobed, now)).toBe('等待首次额度探测')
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

describe('简明巡检的额度、原因与主按钮', () => {
  const now = Date.parse('2026-12-20T12:00:00Z')
  const restricted = (reasons: string[], over: Partial<Vm> = {}) =>
    vm({
      availability_state: 'available',
      restricted: true,
      restrict_reasons: reasons,
      schedule_state: 'restricted',
      ...over,
    })
  const gemini = (over: Partial<NonNullable<Vm['gemini']>> = {}): Vm =>
    vm({
      id: 'gemini:g-1',
      gemini: {
        id: 'g-1',
        name: 'g-1',
        proxy_id: 'px-1',
        proxy_ready: true,
        auth_state: 'authorized',
        auth_method: 'oauth',
        runtime_ready: true,
        billing_ready: true,
        models_discovered: true,
        models: ['gemini-3-pro'],
        kernel_version: '1',
        created_at: '2026-12-01T00:00:00Z',
        updated_at: '2026-12-20T00:00:00Z',
        account: null,
        ...over,
      },
    })
  const readings = (slot: Vm) => {
    const quota = slotQuota(slot, now)
    return quota.kind === 'readings' ? quota.items : quota.reason
  }

  it('把已用换算成剩余，没有读数时只给文案', () => {
    expect(readings(vm())).toMatchObject([
      { key: '5h', left: 80, note: null },
      { key: '7d', left: 60, note: null },
      { key: 'fable', left: null, note: '未探测' },
    ])
    expect(
      readings(vm({ utilization_5h: undefined, utilization_7d: undefined }))
    ).toMatchObject([
      { key: '5h', left: null, note: '未探测' },
      { key: '7d', left: null, note: '未探测' },
      { key: 'fable', left: null },
    ])
    expect(
      readings(vm({ reset_5h: new Date(now - 60_000).toISOString() }))
    ).toMatchObject([
      { key: '5h', left: null, note: '待刷新' },
      { key: '7d', left: 60 },
      { key: 'fable', left: null },
    ])
    // 超额用量（1.04 即 104%）就是用完了，不出现负的剩余。
    expect(
      readings(vm({ utilization_5h: 1.04, utilization_7d_oi: 1.04 }))
    ).toMatchObject([
      { key: '5h', left: 0, note: null },
      { key: '7d', left: 60 },
      { key: 'fable', left: 0, note: null },
    ])
    expect([50, 20, 5].map(quotaLevel)).toEqual([undefined, 'low', 'out'])
  })

  it('凭证失效、无凭证、按量计费和额度未知都不给百分比', () => {
    expect(readings(bad())).toBe('dead')
    expect(readings(vm({ has_token: false }))).toBe('vacant')
    expect(readings(vm({ credential_mode: 'apikey' }))).toBe('metered')
    expect(readings(gemini({ auth_method: 'api_key' }))).toBe('metered')
    expect(readings(gemini({ auth_state: 'reauth_required' }))).toBe('dead')
    const stale = gemini({
      quota_status: {
        state: 'available',
        snapshot_state: 'stale',
        exhausted_models: [],
        model_count: 1,
      } as unknown as NonNullable<Vm['gemini']>['quota_status'],
    })
    expect(slotQuota(stale, now)).toMatchObject({
      reason: 'unknown',
      title: '额度未知 · 以实际请求为准',
      detail: '暂无成功的业务请求',
    })
  })

  it('只有周额度的 OpenAI 账号不出现 5H', () => {
    const weekly = vm({
      platform: 'openai',
      utilization_5h: undefined,
      utilization_7d: undefined,
      codex_usage: { windows: [{ id: '7d', used_percent: 30 }] },
    } as Partial<Vm>)
    expect(slotQuota(weekly, now)).toMatchObject({
      kind: 'readings',
      weeklyOnly: true,
      items: [{ key: '7d', left: 70 }],
    })
  })

  it('只有清冷却有用的受限才给「解除受限」', () => {
    const cooling = restricted(['rate_limited_429'], {
      restriction_until: now + 6 * 60_000,
    })
    expect(slotAction(cooling)).toEqual({ kind: 'recover', label: '解除受限' })
    expect(slotReason(cooling, now)).toMatch(/^429 限流 · .+后恢复$/)
    const full = restricted(['seats_full'], {
      seats_used: 4,
      seats_max: 4,
      queue_depth: 3,
    })
    expect(slotAction(full).kind).toBe('occupancy')
    expect(slotReason(full, now)).toBe('会话占位已满 4/4 · 排队 3')
    expect(slotAction(restricted(['concurrency_full'])).kind).toBe('occupancy')
    expect(slotAction(restricted(['active_hours_rest'])).kind).toBe('switch')
    expect(
      slotAction(
        restricted([], {
          restriction_reason: 'kernel_faulted',
          restriction_text: '内核故障',
        })
      ).kind
    ).toBe('recover')
  })

  it('预热进度在受限和不可用时也写出来', () => {
    const warmup = {
      phase: 'paused' as const,
      started_at: '2026-12-19T00:00:00Z',
      accumulated_minutes: 10,
      target_rpm: 12,
      last_fatal_at: null,
    }
    expect(slotReason(vm({ warmup }), now)).toBe('预热暂停')
    expect(
      slotReason(
        restricted(['rate_limited_429'], {
          restriction_until: now + 6 * 60_000,
          warmup,
        }),
        now
      )
    ).toMatch(/^429 限流 · .+后恢复 · 预热暂停$/)
    expect(slotReason(off({ warmup }), now)).toBe('已手动暂停调度 · 预热暂停')
  })

  it('Google 环境还能接单时，资格提示和最近推理失败也要写出来', () => {
    const failed = {
      state: 'failed',
      model: 'gemini-3-pro',
      started_at: '2026-12-01T00:00:00Z',
      finished_at: '2026-12-01T00:01:00Z',
      error_code: 'gemini_proxy_error',
    } as NonNullable<Vm['gemini']>['last_inference']
    const account = (eligibility: string | null, validation_url?: string) =>
      ({
        state: 'ok',
        checked_at: '2026-12-01T00:00:00Z',
        quotas: [],
        eligibility,
        validation_url,
      }) as unknown as NonNullable<Vm['gemini']>['account']
    const reason = (over: Partial<NonNullable<Vm['gemini']>>) => {
      const vm = gemini(over)
      expect(vmListState(vm)).toBe('normal')
      return slotReason(vm, now)
    }
    expect(reason({ last_inference: failed })).toBe('代理连接错误')
    expect(
      reason({
        last_inference: failed,
        account: account('client_unsupported'),
      })
    ).toContain('UNSUPPORTED_CLIENT')
    // 只有核验链接的提示不代表账号有问题。
    expect(
      reason({
        account: account(null, 'https://accounts.google.com/v3/signin/x'),
      })
    ).not.toContain('核验')
  })

  it('状态只由模型降级造成时，不重复写原因', () => {
    const degraded = {
      status: 'degraded',
      restricted: true,
    } as unknown as Vm['openai_degradation']
    const slot = restricted(['openai_degraded'], {
      platform: 'openai',
      openai_degradation: degraded,
    })
    expect(degradationSaysItAll(slot)).toBe(true)
    expect(
      degradationSaysItAll({
        ...slot,
        restrict_reasons: ['openai_degraded', 'rate_limited_429'],
      })
    ).toBe(false)
    expect(degradationSaysItAll(vm())).toBe(false)
  })

  it('等待时间满一天就不写分钟', () => {
    const wait = (minutes: number) => shortWait(now + minutes * 60_000, now)
    expect(wait(90)).toBe('1h30m')
    expect(wait(26 * 60 + 5)).toBe('1d2h')
    expect(shortWait(null, now)).toBeNull()
  })

  it('不可用时按原因给对应的修复入口', () => {
    expect(slotAction(vm())).toEqual({ kind: 'switch' })
    expect(slotAction(off())).toEqual({ kind: 'switch' })
    expect(slotReason(off(), now)).toBe('已手动暂停调度')
    expect(slotAction(revoked()).kind).toBe('reauth')
    expect(
      slotAction(vm({ has_token: false, availability_state: 'unavailable' }))
    ).toEqual({ kind: 'reauth', label: '绑定凭证' })
    const broken = (reason: string) =>
      slotAction(
        vm({
          availability_state: 'unavailable',
          unavailable_reasons: [reason],
        })
      ).kind
    expect(broken('license_invalid')).toBe('service')
    expect(broken('proxy_not_ready')).toBe('service')
    expect(broken('auth_dead')).toBe('reauth')
    expect(slotAction(gemini({ auth_state: 'reauth_required' })).kind).toBe(
      'reauth'
    )
    expect(
      slotAction(
        gemini({ auth_state: 'reauth_required', auth_method: 'api_key' })
      ).kind
    ).toBe('detail')
    expect(slotAction(gemini({ auth_state: 'disabled' })).kind).toBe('enable')
  })

  it('需关注不含手动关闭；置顶时受限和不可用排到正常前面', () => {
    const slots = [
      vm({ id: 'ok' }),
      off({ id: 'off' }),
      restricted(['rate_limited_429'], { id: 'cool' }),
      bad({ id: 'dead' }),
    ]
    expect(
      slots.filter((slot) => matchesZone(slot, 'focus')).map((s) => s.id)
    ).toEqual(['cool', 'dead'])
    const order = (pin: boolean) =>
      groupSlots(slots, pin).map((g) => [g.state, g.vms.map((s) => s.id)])
    expect(order(false)).toEqual([
      ['normal', ['ok']],
      ['restricted', ['cool']],
      ['unavailable', ['dead', 'off']],
    ])
    expect(order(true).map(([state]) => state)).toEqual([
      'restricted',
      'unavailable',
      'normal',
    ])
  })
})
