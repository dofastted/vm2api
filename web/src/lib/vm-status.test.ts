import type { Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import {
  formatRecoveryHint,
  isTrustedActionUrl,
  reasonCodeLabel,
  verdictPrimaryView,
  vmHasHealthEvidence,
  vmScopePills,
} from './health-verdict'
import { tierVisual } from './tier-visual'
import {
  accountStatus,
  accountUsable,
  availabilityStateOf,
  claudeTier,
  openaiPlanLabel,
  credentialStatus,
  fleetCounts,
  fleetGroup,
  isRestrictedSchedule,
  localProxyOptsFromProxy,
  localProxyText,
  mainPoolCounts,
  poolStatus,
  proxyHostLabel,
  proxyNamedLabel,
  restrictionBadgeText,
  restrictionCopy,
  scheduleStateLabel,
  seatTitle,
  sessionBreakdown,
  vmRequestingCount,
  vmSessionOccupancy,
  vmCircuit,
  vmCircuitTitle,
  vmFailedAt,
  vmRunning,
} from './vm-status'

function liveVm(over: Partial<Vm> = {}): Vm {
  return {
    id: 'vm-05',
    has_token: true,
    has_refresh: true,
    availability: {
      key: 'ok',
      usable: true,
      text: '可用',
    },
    ...over,
  }
}

describe('health probe must not paint a live ticket unavailable', () => {
  it('ignores availability.bad from test-chat credential_refresh_failed', () => {
    const vm = liveVm({
      availability: {
        key: 'bad',
        usable: false,
        text: '无效凭证',
        reason: 'credential_refresh_failed',
      },
      last_probe: {
        at: new Date().toISOString(),
        source: 'test-chat',
        error: 'invalid_grant',
      },
      cred_status: { key: 'bad', text: '无效凭证', tone: 'bad' },
    })
    expect(accountStatus(vm).cls).toBe('ok')
    expect(accountUsable(vm)).toBe(true)
    expect(poolStatus(vm).cls).toBe('ok')
  })

  it('ignores leftover invalid_grant when official /usage probe succeeded', () => {
    const vm = liveVm({
      expires_at: new Date(Date.now() - 3600_000).toISOString(),
      availability: {
        key: 'bad',
        usable: false,
        text: '无效凭证',
        reason: 'credential_refresh_failed',
      },
      last_probe: {
        at: new Date().toISOString(),
        ok: true,
        source: 'official-cc-usage',
        error: null as unknown as string,
        transport: false,
      },
      refresh_error: 'invalid_grant',
      cred_status: { key: 'bad', text: '无效凭证', tone: 'bad' },
    })
    expect(accountStatus(vm).cls).toBe('ok')
    expect(accountUsable(vm)).toBe(true)
    expect(poolStatus(vm)).toMatchObject({ cls: 'ok' })
  })

  it('maps transport probe failure to 探测失败, not 无效凭证', () => {
    const vm = liveVm({
      availability: {
        key: 'bad',
        usable: false,
        text: '无效凭证',
        reason: 'credential_refresh_failed',
      },
      last_probe: {
        at: new Date().toISOString(),
        ok: false,
        source: 'official-cc-usage',
        error:
          'OAuth refresh transport: Post "https://platform.claude.com/v1/oauth/token": SOCKS',
        transport: true,
      },
      worker_credential: {
        last_error_class: 'retryable',
        last_error: 'OAuth refresh transport: SOCKS',
      },
      cred_status: { key: 'bad', text: '无效凭证', tone: 'bad' },
    })
    expect(accountStatus(vm)).toMatchObject({
      cls: 'caution',
      text: '探测失败',
    })
    expect(accountUsable(vm)).toBe(true)
    expect(poolStatus(vm)).toMatchObject({ cls: 'caution', text: '探测失败' })
  })

  it('keeps transport probe as 调度关 when the slot is off', () => {
    const vm = liveVm({
      schedulable: false,
      availability: {
        key: 'bad',
        usable: false,
        text: '无效凭证',
        reason: 'credential_refresh_failed',
      },
      last_probe: {
        ok: false,
        source: 'official-cc-usage',
        transport: true,
        error: 'slot proxy is required',
      },
    })
    expect(poolStatus(vm)).toMatchObject({ cls: 'off', text: '调度关' })
  })

  it('still paints real invalid_grant probe as 无效凭证', () => {
    const vm = liveVm({
      availability: {
        key: 'bad',
        usable: false,
        text: '无效凭证',
        reason: 'credential_refresh_failed',
      },
      last_probe: {
        ok: false,
        source: 'official-cc-usage',
        transport: false,
        error: 'OAuth refresh failed (invalid_grant): Refresh token not found',
      },
      refresh_error: 'invalid_grant',
    })
    expect(poolStatus(vm).cls).toBe('bad')
    expect(accountUsable(vm)).toBe(false)
  })

  it('maps quota to warn, not bad', () => {
    const vm = liveVm({
      availability: {
        key: 'quota',
        usable: true,
        text: '5h 限制',
        reason: 'quota_5h_safety',
      },
    })
    expect(accountStatus(vm)).toMatchObject({ key: 'quota', cls: 'warn' })
    expect(accountUsable(vm)).toBe(true)
  })

  it('maps off before !usable, not bad', () => {
    const vm = liveVm({
      availability: {
        key: 'off',
        usable: false,
        text: '调度关',
        reason: 'disabled',
      },
      schedulable: false,
    })
    expect(accountStatus(vm).cls).toBe('off')
    expect(accountUsable(vm)).toBe(true)
  })

  it('paints parked oauth_invalid_grant as 无效凭证, not 调度关', () => {
    const vm = liveVm({
      schedulable: false,
      schedule_disabled_reason: 'oauth_invalid_grant',
      refresh_error: 'invalid_grant',
      availability: {
        key: 'bad',
        usable: false,
        text: '无效凭证',
        reason: 'credential_refresh_failed',
      },
      last_probe: {
        at: '2026-09-02T17:22:30.178Z',
        ok: true,
        source: 'official-cc-usage',
        error: null as unknown as string,
        transport: false,
      },
      cred_status: { key: 'bad', text: '无效凭证', tone: 'bad' },
    })
    expect(accountStatus(vm)).toMatchObject({
      cls: 'bad',
      text: '无效凭证',
    })
    expect(credentialStatus(vm)).toMatchObject({
      cls: 'bad',
      text: '无效凭证',
    })
    expect(poolStatus(vm)).toMatchObject({ cls: 'bad', text: '无效凭证' })
    expect(accountUsable(vm)).toBe(false)
  })

  it('shows 无效凭证 not English revoke for oauth_revoked', () => {
    const vm = liveVm({
      schedulable: false,
      schedule_disabled_reason: 'oauth_revoked',
      refresh_error: 'oauth_revoked',
      availability: {
        key: 'off',
        usable: false,
        text: '调度关',
        reason: 'oauth_revoked',
      },
    })
    expect(accountStatus(vm)).toMatchObject({
      key: 'revoke',
      text: '已吊销',
    })
    expect(poolStatus(vm).text).toBe('已吊销')
  })
})

describe('claudeTier follows OAuth subscription metadata', () => {
  it('keeps Pro despite Fable usage and probe results', () => {
    expect(
      claudeTier(
        liveVm({
          account_tier: 'pro',
          subscription_type: 'pro',
          usage_has_fable: true,
          fable: { plan_denied: true, ok: false, status: 403 },
        })
      ).key
    ).toBe('pro')
  })

  it('does not infer Max from a 7d_oi window', () => {
    expect(
      claudeTier(
        liveVm({
          account_tier: 'pro',
          subscription_type: 'pro',
          utilization_7d_oi: 0.21,
          reset_7d_oi: '2026-08-24T00:00:00Z',
        })
      ).key
    ).toBe('pro')
  })

  it('keeps Pro when usage has no Fable evidence', () => {
    expect(
      claudeTier(
        liveVm({
          account_tier: 'pro',
          subscription_type: 'pro',
          fable: { plan_denied: true, status: 403 },
        })
      ).key
    ).toBe('pro')
  })

  it('shows unknown rather than trusting legacy usage-derived tiers', () => {
    expect(claudeTier(liveVm({ account_tier: 'unknown' })).key).toBe('unknown')
    expect(claudeTier(liveVm({})).key).toBe('unknown')
    expect(
      claudeTier(liveVm({ account_tier: 'max', usage_has_fable: true })).key
    ).toBe('unknown')
  })

  it('corrects imported default Pro using the Max rate-limit tier', () => {
    expect(
      claudeTier(
        liveVm({
          subscription_type: 'pro',
          rate_limit_tier: 'default_claude_max_5x',
        })
      )
    ).toMatchObject({ key: 'max', label: 'Max 5x' })
    expect(
      claudeTier(
        liveVm({
          subscription_type: 'pro',
          rate_limit_tier: 'default_claude_ai',
        })
      ).key
    ).toBe('pro')
  })

  it('trusts verified profile ahead of conflicting subscription and rate metadata', () => {
    expect(
      claudeTier(
        liveVm({
          account_tier: 'pro',
          account_tier_source: 'profile',
          subscription_type: 'max',
          rate_limit_tier: 'default_claude_max_20x',
          usage_has_fable: true,
        })
      )
    ).toMatchObject({ key: 'pro', label: 'Pro' })
    expect(
      claudeTier(
        liveVm({
          account_tier: 'max',
          account_tier_source: 'profile',
          subscription_type: 'pro',
          rate_limit_tier: 'default_claude_ai',
          usage_has_fable: false,
        })
      )
    ).toMatchObject({ key: 'max', label: 'Max' })
  })

  it('keeps Max when Fable is unavailable and exposes the official multiplier', () => {
    expect(
      claudeTier(
        liveVm({
          subscription_type: 'max',
          rate_limit_tier: 'default_claude_max_5x',
          usage_has_fable: false,
          fable: { plan_denied: true, status: 403 },
        })
      )
    ).toMatchObject({ key: 'max', label: 'Max 5x' })
    expect(
      tierVisual(
        liveVm({
          subscription_type: 'max',
          rate_limit_tier: 'default_claude_max_20x',
        })
      )
    ).toMatchObject({ key: 'max', label: 'Max 20x' })
    expect(tierVisual(liveVm({}))).toMatchObject({
      key: 'unknown',
      label: '未识别',
    })
  })

  it.each([
    ['team_program_premium', 'Team Premium'],
    ['team_premium', 'Team Premium'],
    ['team_tier_1', 'Team Premium'],
    ['team_standard', 'Team Standard'],
    ['team_tier_99', 'Team'],
    [null, 'Team'],
  ])('shows the verified seat %s as %s', (seat, label) => {
    expect(
      claudeTier(
        liveVm({
          subscription_type: 'pro',
          account_tier: 'pro',
          account_tier_source: 'profile',
          verified_subscription: {
            subscription_type: 'team',
            rate_limit_tier: 'default_claude_max_5x',
            seat_tier: seat,
          },
        })
      )
    ).toMatchObject({ key: 'team', label })
  })

  describe('Team seat tone', () => {
    const teamVm = (seat: string | null) =>
      liveVm({
        subscription_type: 'team',
        verified_subscription: {
          subscription_type: 'team',
          rate_limit_tier: 'default_raven',
          seat_tier: seat,
        },
      })

    it('colours Team Standard like Pro and Team Premium like Max', () => {
      const pro = tierVisual(liveVm({ subscription_type: 'pro' }))
      const max = tierVisual(liveVm({ subscription_type: 'max' }))
      const standard = tierVisual(teamVm('team_standard'))
      const premium = tierVisual(teamVm('team_premium'))
      expect(standard).toMatchObject({
        key: 'team',
        label: 'Team Standard',
        badge: pro.badge,
        row: pro.row,
      })
      expect(premium).toMatchObject({
        key: 'team',
        label: 'Team Premium',
        badge: max.badge,
        row: max.row,
      })
      expect(tierVisual(teamVm('team_tier_1'))).toEqual(premium)
    })

    it('keeps a Team without a verified seat neutral instead of guessing', () => {
      expect(tierVisual(teamVm(null))).toMatchObject({
        key: 'team',
        label: 'Team',
        badge: 'bg-muted text-muted-foreground',
      })
    })
  })

  it('supports team, enterprise and free without guessing from Fable', () => {
    for (const [subscription_type, label] of [
      ['team', 'Team'],
      ['enterprise', 'Enterprise'],
      ['free', 'Free'],
    ]) {
      expect(
        claudeTier(liveVm({ subscription_type, usage_has_fable: true }))
      ).toMatchObject({ key: subscription_type, label })
    }
  })

  it('does not paint quota restriction as 调度关', () => {
    const vm = liveVm({
      schedulable: true,
      schedule_state: 'restricted',
      restriction_reason: 'quota_5h_header',
      restriction_until: Date.now() + 3600_000,
      availability: {
        key: 'quota',
        usable: true,
        text: '5h 限制',
        reason: 'quota_5h_header',
      },
    })
    expect(poolStatus(vm)).toMatchObject({
      key: 'quota',
      text: '5h 限制',
      cls: 'warn',
    })
    expect(accountStatus(vm)).toMatchObject({ key: 'quota', cls: 'warn' })
  })

  it('paints leftover quota-off as restriction, not 调度关', () => {
    const vm = liveVm({
      schedulable: false,
      schedule_disabled_reason: 'quota_5h_header',
      availability: {
        key: 'off',
        usable: false,
        text: '调度关',
        reason: 'quota_5h_header',
      },
    })
    expect(poolStatus(vm)).toMatchObject({
      key: 'quota',
      text: '5h 限制',
      cls: 'warn',
    })
    expect(poolStatus(vm).text).not.toBe('调度关')
    expect(accountStatus(vm).cls).not.toBe('off')
    expect(accountStatus(vm).text).not.toBe('调度关')
  })
})

describe('fleetGroup two-state model keeps 受限 inside 可用 and collapses 不可用', () => {
  it('keeps cool and quota restrictions inside available with restricted metadata', () => {
    const cool = liveVm({
      schedule_state: 'restricted',
      restriction_reason: 'rate_limited',
      restriction_until: Date.now() + 300_000,
      availability: { key: 'cool', usable: true, text: '冷却中' },
    })
    const quota = liveVm({
      schedulable: true,
      schedule_state: 'restricted',
      restriction_reason: 'quota_5h_header',
      restriction_until: Date.now() + 3600_000,
      availability: {
        key: 'quota',
        usable: true,
        text: '5h 限制',
        reason: 'quota_5h_header',
      },
    })
    expect(fleetGroup(cool)).toBe('available')
    expect(fleetGroup(quota)).toBe('available')
    expect(isRestrictedSchedule(cool)).toBe(true)
    expect(isRestrictedSchedule(quota)).toBe(true)
    expect(scheduleStateLabel(quota)).toBe('可用')
    expect(restrictionCopy(quota)).toBe('5h 限制')
  })

  it('counts restricted inside available in fleetCounts without a third state', () => {
    const pool = liveVm({ schedule_state: 'on', schedulable: true })
    const restricted = liveVm({
      schedulable: true,
      schedule_state: 'restricted',
      restriction_reason: 'quota_7d_safety',
      availability: {
        key: 'quota',
        usable: true,
        text: '7d 限制',
        reason: 'quota_7d_safety',
      },
    })
    const counts = fleetCounts([pool, restricted])
    expect(fleetGroup(pool)).toBe('available')
    expect(counts).toEqual({ all: 2, available: 2, unavailable: 0 })
  })

  it('keeps operator off unavailable while leftover quota-off stays available + restricted', () => {
    const off = liveVm({
      schedulable: false,
      schedule_state: 'off',
      schedule_manual: true,
      availability: {
        key: 'off',
        usable: false,
        text: '调度关',
        reason: 'disabled',
      },
    })
    const leftoverQuota = liveVm({
      schedulable: false,
      schedule_disabled_reason: 'quota_5h_header',
      availability: {
        key: 'off',
        usable: false,
        text: '调度关',
        reason: 'quota_5h_header',
      },
    })
    expect(fleetGroup(off)).toBe('unavailable')
    expect(scheduleStateLabel(off)).toBe('不可用')
    expect(isRestrictedSchedule(off)).toBe(false)
    expect(fleetGroup(leftoverQuota)).toBe('available')
    expect(isRestrictedSchedule(leftoverQuota)).toBe(true)
    expect(scheduleStateLabel(leftoverQuota)).toBe('可用')
    expect(fleetCounts([off, leftoverQuota])).toEqual({
      all: 2,
      available: 1,
      unavailable: 1,
    })
  })

  it('keeps 5h/7d warning in available without restricted flag', () => {
    const withAvailability = liveVm({
      schedulable: true,
      schedule_state: 'on',
      near_limit: true,
      utilization_5h: 0.86,
      status_5h: 'allowed_warning',
    })
    const fallback5h = liveVm({
      schedulable: true,
      schedule_state: 'on',
      near_limit: true,
      utilization_5h: 0.86,
      status_5h: 'allowed_warning',
      availability: undefined,
    })
    const fallback7d = liveVm({
      schedulable: true,
      schedule_state: 'on',
      utilization_7d: 0.9,
      status_7d: 'allowed_warning',
      availability: undefined,
    })
    expect(fleetGroup(withAvailability)).toBe('available')
    expect(isRestrictedSchedule(withAvailability)).toBe(false)
    expect(poolStatus(fallback5h)).toMatchObject({
      key: 'quota',
      text: '5h 警告',
    })
    expect(fleetGroup(fallback5h)).toBe('available')
    expect(poolStatus(fallback7d)).toMatchObject({
      key: 'quota',
      text: '7d 警告',
    })
    expect(fleetGroup(fallback7d)).toBe('available')
  })

  it('paints a spent kernel-recovery budget as a red restriction inside available', () => {
    const vm = liveVm({
      schedulable: true,
      schedule_state: 'restricted',
      restriction_reason: 'kernel_faulted',
      restriction_text: '内核故障',
      availability: { key: 'ok', usable: true, text: '可用' },
    })
    expect(poolStatus(vm)).toMatchObject({
      key: 'kernel_fault',
      text: '内核故障',
      cls: 'bad',
    })
    expect(fleetGroup(vm)).toBe('available')
    expect(isRestrictedSchedule(vm)).toBe(true)
    expect(scheduleStateLabel(vm)).toBe('可用')
    expect(restrictionCopy(vm)).toBe('内核故障')
    // 与额度限制区分：不是让人等窗口，而是叫人去诊断。
    expect(poolStatus(vm).cls).not.toBe('warn')
  })

  it('projects Rust SSOT two-state payloads and auto-recovery across all 3 main pools', () => {
    const anthropicRestricted = liveVm({
      id: 'vm-a',
      main_pool: 'anthropic',
      availability_state: 'available',
      restricted: true,
      restrict_reasons: ['rate_limited_429'],
      schedule_state: 'on',
    })
    const openaiSeatsFull = liveVm({
      id: 'vm-o',
      platform: 'openai',
      main_pool: 'openai',
      availability_state: 'available',
      restricted: true,
      restrict_reasons: ['seats_full'],
      schedule_state: 'on',
    })
    const recovered = liveVm({
      id: 'vm-a-ok',
      main_pool: 'anthropic',
      availability_state: 'available',
      restricted: false,
      restrict_reasons: [],
      schedule_state: 'on',
    })
    const unavailable = liveVm({
      id: 'vm-dead',
      main_pool: 'openai',
      availability_state: 'unavailable',
      restricted: true,
      unavailable_reasons: ['permanent_ban'],
      schedule_state: 'unschedulable',
    })
    expect(fleetGroup(anthropicRestricted)).toBe('available')
    expect(isRestrictedSchedule(anthropicRestricted)).toBe(true)
    expect(restrictionCopy(anthropicRestricted)).toBe('429 限流')
    // #4478: provider overload must not read as a per-account 429 or as a quota limit.
    const overloaded = liveVm({
      id: 'vm-ol',
      main_pool: 'anthropic',
      availability_state: 'available',
      restricted: true,
      restrict_reasons: ['upstream_overloaded'],
      schedule_state: 'on',
    })
    expect(restrictionCopy(overloaded)).toBe('上游过载')
    expect(fleetGroup(openaiSeatsFull)).toBe('available')
    expect(isRestrictedSchedule(openaiSeatsFull)).toBe(true)
    expect(restrictionCopy(openaiSeatsFull)).toBe('窗口已满')
    expect(isRestrictedSchedule(recovered)).toBe(false)
    expect(fleetGroup(unavailable)).toBe('unavailable')
    expect(isRestrictedSchedule(unavailable)).toBe(false)
    expect(
      fleetCounts([
        anthropicRestricted,
        openaiSeatsFull,
        recovered,
        unavailable,
      ])
    ).toEqual({
      all: 4,
      available: 3,
      unavailable: 1,
    })
    expect(
      mainPoolCounts([
        anthropicRestricted,
        openaiSeatsFull,
        recovered,
        unavailable,
      ])
    ).toEqual({
      anthropic: {
        total: 2,
        available: 2,
        unrestricted: 1,
        restricted: 1,
        unavailable: 0,
      },
      openai: {
        total: 2,
        available: 1,
        unrestricted: 0,
        restricted: 1,
        unavailable: 1,
      },
      google: {
        total: 0,
        available: 0,
        unrestricted: 0,
        restricted: 0,
        unavailable: 0,
      },
    })
  })
})

describe('unit circuit', () => {
  const circuit = (over: Partial<NonNullable<Vm['circuit']>> = {}) => ({
    state: 'closed' as const,
    failures: 0,
    threshold: 3,
    open_until: null,
    open_ms: 30000,
    ...over,
  })

  it('closed circuit leaves pool status alone', () => {
    const vm = liveVm({ circuit: circuit() })
    expect(vmCircuit(vm)).toBeNull()
    expect(poolStatus(vm).cls).toBe('ok')
  })

  it('open circuit paints the pool status and counts down', () => {
    const now = 1_000_000
    const vm = liveVm({
      circuit: circuit({
        state: 'open',
        failures: 3,
        open_until: now + 12_000,
      }),
    })
    expect(vmCircuit(vm, now)).toMatchObject({ state: 'open', left: 12_000 })
    expect(vmCircuitTitle(vm, now)).toBe(
      '熔断中 · 连续 3/3 次 400/403/5xx · 12s 后放行探测'
    )
    expect(
      poolStatus({
        ...vm,
        circuit: { ...vm.circuit!, open_until: Date.now() + 5000 },
      })
    ).toMatchObject({
      key: 'circuit',
      text: '熔断中',
      cls: 'bad',
    })
  })

  it('expired open reads as half-open probe', () => {
    const vm = liveVm({
      circuit: circuit({ state: 'open', failures: 3, open_until: 10 }),
    })
    expect(vmCircuit(vm, 20)?.state).toBe('half_open')
    expect(poolStatus(vm)).toMatchObject({ text: '熔断探测', cls: 'caution' })
  })

  it('operator off wins over circuit', () => {
    const vm = liveVm({
      schedule_state: 'off',
      schedulable: false,
      availability: { key: 'off', usable: false, text: '调度关' },
      circuit: circuit({
        state: 'open',
        failures: 3,
        open_until: Date.now() + 5000,
      }),
    })
    expect(poolStatus(vm).key).toBe('off')
  })

  it('quota limit and gate win over an open circuit', () => {
    const open = circuit({
      state: 'open',
      failures: 3,
      open_until: Date.now() + 5000,
    })
    const hard = liveVm({
      schedule_state: 'restricted',
      restriction_reason: 'quota_7d_header',
      availability: {
        key: 'quota',
        usable: true,
        text: '7d 限制',
        reason: 'quota_7d_header',
      },
      circuit: open,
    })
    expect(poolStatus(hard)).toMatchObject({ key: 'quota', text: '7d 限制' })
    const gate = liveVm({
      schedule_state: 'restricted',
      restriction_reason: 'quota_5h_safety',
      availability: {
        key: 'quota',
        usable: true,
        text: '5h 限制',
        reason: 'quota_5h_safety',
      },
      circuit: open,
    })
    expect(poolStatus(gate)).toMatchObject({ key: 'quota', text: '5h 限制' })
  })

  it('open circuit wins over near-gate and seats full', () => {
    const vm = liveVm({
      availability: { key: 'drain', usable: true, text: '7d 临近闸线' },
      seats_used: 4,
      seats_max: 4,
      circuit: circuit({
        state: 'open',
        failures: 3,
        open_until: Date.now() + 5000,
      }),
    })
    expect(poolStatus(vm).key).toBe('circuit')
  })
})

describe('near-gate and seats-full are not restrictions', () => {
  it('paints near-gate as caution, keeps it in the pool group', () => {
    const vm = liveVm({
      schedule_state: 'on',
      availability: { key: 'drain', usable: true, text: '7d 临近闸线' },
    })
    expect(poolStatus(vm)).toMatchObject({
      key: 'drain',
      text: '7d 临近闸线',
      cls: 'caution',
    })
    expect(accountStatus(vm).cls).toBe('caution')
    expect(fleetGroup(vm)).toBe('available')
  })

  it('shows seats full last and keeps the VM in the available group with restricted flag', () => {
    const full = liveVm({
      schedule_state: 'on',
      availability: { key: 'ok', usable: true, text: '可用' },
      seats_used: 4,
      seats_max: 4,
    })
    expect(poolStatus(full)).toMatchObject({
      key: 'seats',
      text: '会话占位已满',
    })
    expect(fleetGroup(full)).toBe('available')
    expect(isRestrictedSchedule(full)).toBe(true)
    expect(poolStatus({ ...full, seats_used: 3 }).key).toBe('pool')
    expect(isRestrictedSchedule({ ...full, seats_used: 3 })).toBe(false)
    const drainFull = {
      ...full,
      availability: {
        key: 'drain' as const,
        usable: true,
        text: '5h 临近闸线',
      },
    }
    expect(poolStatus(drainFull).key).toBe('drain')
  })
})

describe('GPT plan label follows OpenAI plan_type', () => {
  it('distinguishes individual Pro tiers without relabeling business seats', () => {
    expect(openaiPlanLabel('team')).toBe('Business')
    expect(openaiPlanLabel('plus')).toBe('Plus')
    expect(openaiPlanLabel('prolite')).toBe('Pro 100')
    expect(openaiPlanLabel(' Pro ')).toBe('Pro 200')
    expect(openaiPlanLabel('promax')).toBe('Pro 500')
    expect(openaiPlanLabel('self_serve_business_prolite')).toBe(
      'Business Premium'
    )
    expect(openaiPlanLabel(null)).toBe('GPT')
    expect(openaiPlanLabel('future_plan')).toBe('future_plan')
  })
  it('keeps codex tier key and shows the plan label', () => {
    const tone = claudeTier(
      liveVm({
        platform: 'openai',
        family: 'codex',
        codex_kernel: true,
        plan_type: 'prolite',
        chatgpt_plan_type: 'pro',
      })
    )
    expect(tone.key).toBe('codex')
    expect(tone.label).toBe('Pro 100')
  })
})

describe('proxyNamedLabel', () => {
  it('shows the slot proxy name in front of the endpoint', () => {
    expect(
      proxyNamedLabel({ host: '127.0.0.1', port: 20881, label: '台湾彰化' })
    ).toBe('台湾彰化 · 127.0.0.1:20881')
  })

  it('keeps the bare endpoint for unnamed or missing proxies', () => {
    expect(proxyNamedLabel({ host: '127.0.0.1', port: 20881 })).toBe(
      '127.0.0.1:20881'
    )
    expect(proxyNamedLabel(undefined)).toBe('—')
  })
})

describe('localProxyText', () => {
  it('hides node names from tenants', () => {
    expect(localProxyText()).toBe('local代理')
    expect(localProxyText({ revealNode: false, nodeName: '东京-01' })).toBe(
      'local代理'
    )
    expect(
      proxyHostLabel({ id: 'px-local', kind: 'local', host: 'local' })
    ).toBe('local代理')
  })

  it('labels the control plane and extension nodes for admin', () => {
    expect(localProxyText({ revealNode: true })).toBe('当前VPS local代理')
    expect(localProxyText({ revealNode: true, nodeName: null })).toBe(
      '当前VPS local代理'
    )
    expect(localProxyText({ revealNode: true, nodeName: '东京-01' })).toBe(
      '东京-01local代理'
    )
  })

  it('uses node_name on the proxy when the API revealed it', () => {
    expect(
      localProxyOptsFromProxy({
        id: 'px-local',
        kind: 'local',
        node_name: '东京-01',
        node_id: 'node-a',
      })
    ).toEqual({
      nodeName: '东京-01',
      nodeId: 'node-a',
      revealNode: true,
    })
    expect(
      proxyHostLabel({
        id: 'px-local',
        kind: 'local',
        host: 'local',
        node_name: null,
      })
    ).toBe('当前VPS local代理')
    expect(
      proxyHostLabel({
        id: 'px-local',
        kind: 'local',
        host: 'local',
        node_name: '东京-01',
      })
    ).toBe('东京-01local代理')
  })
})

describe('rest period (working window) is scheduling, not cooldown or credential', () => {
  const resting = liveVm({
    schedule_state: 'restricted',
    restriction_reason: 'rest_period',
    availability: {
      key: 'rest',
      usable: true,
      text: '休息时段',
      reason: 'rest_period',
    },
  })

  it('pool status shows rest with the caution tone, not cool', () => {
    expect(poolStatus(resting)).toMatchObject({
      key: 'rest',
      text: '休息时段',
      cls: 'caution',
    })
    expect(accountStatus(resting).cls).toBe('caution')
  })

  it('stays available with restricted flag during rest period', () => {
    expect(fleetGroup(resting)).toBe('available')
    expect(isRestrictedSchedule(resting)).toBe(true)
  })

  it('credential cell still answers the credential question', () => {
    expect(credentialStatus(resting).key).not.toBe('rest')
  })
})

describe('two-state schedule projection (backend resolveSlotState)', () => {
  it('不可调度 shows the backend reason and groups under unavailable', () => {
    const vm = liveVm({
      schedule_state: 'unschedulable',
      schedulable: false,
      unschedulable_reason: 'organization_disabled',
      unschedulable_text: '组织禁用',
    })
    expect(scheduleStateLabel(vm)).toBe('不可用')
    expect(poolStatus(vm)).toMatchObject({
      key: 'unschedulable',
      text: '不可调度 · 组织禁用',
      cls: 'bad',
    })
    expect(accountStatus(vm).text).toBe('不可调度 · 组织禁用')
    expect(fleetGroup(vm)).toBe('unavailable')
    expect(fleetCounts([vm]).unavailable).toBe(1)
    expect(
      restrictionCopy({
        ...vm,
        unschedulable_detail: { status: 403, message: 'OAuth not allowed' },
      })
    ).toBe('不可调度 · 组织禁用：OAuth not allowed')
  })

  it('a slot that never had a ticket groups under unavailable', () => {
    const vm = liveVm({
      has_token: false,
      has_refresh: false,
      schedule_state: 'unschedulable',
      unschedulable_reason: 'no_credential',
      unschedulable_text: '无凭证',
      availability: { key: 'none', usable: false, text: '无凭证' },
    })
    expect(fleetGroup(vm)).toBe('unavailable')
  })

  it('restriction text comes from the backend table while staying available', () => {
    const vm = liveVm({
      schedule_state: 'restricted',
      restriction_reason: 'maintenance',
      restriction_text: '维护中',
      restriction_scope: 'slot',
    })
    expect(poolStatus(vm).text).toBe('维护中')
    expect(restrictionCopy(vm)).toBe('维护中')
    expect(fleetGroup(vm)).toBe('available')
    expect(isRestrictedSchedule(vm)).toBe(true)
  })

  it('seats full stays available with restricted flag and reason', () => {
    const vm = liveVm({
      schedule_state: 'restricted',
      restriction_reason: 'seats_full',
      restriction_text: '会话占位已满',
      restriction_scope: 'new_session',
      seats_used: 4,
      seats_max: 4,
    })
    expect(poolStatus(vm)).toMatchObject({
      key: 'seats',
      text: '会话占位已满',
      cls: 'caution',
    })
    expect(fleetGroup(vm)).toBe('available')
    expect(isRestrictedSchedule(vm)).toBe(true)
    expect(scheduleStateLabel(vm)).toBe('可用')
  })

  it('a circuit restriction keeps the circuit tone', () => {
    const vm = liveVm({
      schedule_state: 'restricted',
      restriction_reason: 'circuit_open',
      restriction_text: '熔断中',
      restriction_scope: 'slot',
    })
    expect(poolStatus(vm)).toMatchObject({
      key: 'circuit',
      text: '熔断中',
      cls: 'bad',
    })
  })
})

describe('vmRequestingCount', () => {
  it('sums inflight on sessions the VM is actually using', () => {
    expect(
      vmRequestingCount({
        inflight: 0,
        seat_sessions: [
          { index: 0, session_id: 'a', state: 'active', inflight: 1 },
          { index: 1, session_id: 'b', state: 'active', inflight: 2 },
          { index: 2, session_id: 'c', state: 'held', inflight: 0 },
          { index: 3, session_id: 'd', state: 'idle', inflight: 0 },
        ],
      })
    ).toBe(3)
  })

  it('counts an active session whose inflight has not been filled in', () => {
    expect(
      vmRequestingCount({
        inflight: 0,
        seat_sessions: [
          { index: 0, session_id: 'a', state: 'active', inflight: 0 },
        ],
      })
    ).toBe(1)
  })

  it('does not let a stale VM inflight counter stand in for an empty seat book', () => {
    expect(vmRequestingCount({ inflight: 1, seat_sessions: [] })).toBe(0)
  })

  it('falls back to VM inflight when the row has no per-session book', () => {
    expect(vmRequestingCount({ inflight: 2 })).toBe(2)
    expect(vmRequestingCount({ inflight: 0, seat_sessions: null })).toBe(0)
  })
})

describe('vmFailedAt', () => {
  it('uses the recorded unschedulable time, not the latest probe', () => {
    const revokedAt = '2026-11-21T16:17:18.882Z'
    const vm = liveVm({
      unschedulable_at: revokedAt,
      last_probe: { at: '2026-11-22T05:10:00.000Z' },
      refreshed_at: '2026-11-21T14:52:07.253Z',
    } as Partial<Vm>)
    expect(vmFailedAt(vm)).toBe(Date.parse(revokedAt))
  })

  it('falls back to the latest probe/refresh stamp when none is recorded', () => {
    const vm = liveVm({
      last_probe: { at: '2026-11-22T05:10:00.000Z' },
      refreshed_at: '2026-11-21T14:52:07.253Z',
    } as Partial<Vm>)
    expect(vmFailedAt(vm)).toBe(Date.parse('2026-11-22T05:10:00.000Z'))
  })
})

describe('custom quota window restriction labels (#1744)', () => {
  it('formats quota_24h_header as 24h 限制', () => {
    const slot = {
      id: 'vm-24h',
      platform: 'openai',
      has_token: true,
      schedulable: true,
      schedule_state: 'restricted',
      restriction_reason: 'quota_24h_header',
    } as Vm
    expect(restrictionCopy(slot)).toContain('24h 限制')
  })

  it('maps daily_session_limit new_session restriction to caution daily_session tone', () => {
    const resetAt = Date.parse('2026-12-02T00:00:00.000Z')
    const capped = liveVm({
      schedule_state: 'restricted',
      restriction_scope: 'new_session',
      restriction_reason: 'daily_session_limit',
      restriction_text: '今日新会话上限',
      restriction_until: resetAt,
    })
    expect(poolStatus(capped)).toMatchObject({
      key: 'daily_session',
      text: '今日新会话上限',
      cls: 'caution',
    })
    expect(accountStatus(capped)).toMatchObject({
      key: 'daily_session',
      text: '今日新会话上限',
      cls: 'caution',
    })
    expect(restrictionCopy(capped)).toBe('今日新会话上限')
    expect(scheduleStateLabel(capped)).toBe('可用')
    expect(fleetGroup(capped)).toBe('available')
    expect(isRestrictedSchedule(capped)).toBe(true)

    const fallbackText = liveVm({
      schedule_state: 'restricted',
      restriction_scope: 'new_session',
      restriction_reason: 'daily_session_limit',
      availability: undefined,
    })
    expect(poolStatus(fallbackText)).toMatchObject({
      key: 'daily_session',
      text: '今日新会话上限',
      cls: 'caution',
    })
  })

  it('maps hourly_session_limit new_session restriction to its own label', () => {
    const hourly = liveVm({
      schedule_state: 'restricted',
      restriction_scope: 'new_session',
      restriction_reason: 'hourly_session_limit',
      restrict_reasons: ['new_sessions_blocked'],
      availability: undefined,
    })
    expect(poolStatus(hourly)).toMatchObject({
      key: 'daily_session',
      text: '近 1 小时新会话上限',
      cls: 'caution',
    })
    expect(isRestrictedSchedule(hourly)).toBe(true)
  })
})

describe('vmRunning', () => {
  it('reports running for a live container even when no credential is bound', () => {
    expect(
      vmRunning({ id: 'vm-07', status: 'running', has_token: false })
    ).toBe(true)
    expect(vmRunning({ id: 'vm-07', status: 'ok', has_token: false })).toBe(
      true
    )
  })

  it('reports stopped for stopped, dead, or disabled slots even with a token', () => {
    expect(vmRunning({ id: 'vm-06', status: 'stopped', has_token: true })).toBe(
      false
    )
    expect(vmRunning({ id: 'vm-06', status: 'dead', has_token: true })).toBe(
      false
    )
    expect(
      vmRunning({ id: 'vm-06', status: 'disabled', has_token: true })
    ).toBe(false)
    expect(vmRunning(undefined)).toBe(false)
  })

  it('falls back to active or has_token only when status is omitted', () => {
    expect(vmRunning({ id: 'vm-legacy', has_token: true })).toBe(true)
    expect(vmRunning({ id: 'vm-empty', has_token: false })).toBe(false)
    expect(vmRunning({ id: 'vm-active', active: true, has_token: false })).toBe(
      true
    )
  })
})

describe('credential-health unified verdict projection', () => {
  it('enforces Claude fable group exhaustion as available+restricted with scoped pill', () => {
    const now = Date.now()
    const until = now + 3_600_000
    const vm = liveVm({
      id: 'vm-claude-fable',
      health_mode: 'enforce',
      health_verdict: {
        credential: { kind: 'valid' },
        capacity: [
          {
            kind: 'quota_exhausted',
            scope: { kind: 'quota_group', id: 'fable' },
            until_ms: until,
          },
        ],
        path: { kind: 'ok' },
        schedulability: {
          kind: 'restricted',
          scopes: [{ kind: 'quota_group', id: 'fable' }],
        },
        findings: [
          {
            axis: 'capacity',
            code: 'quota_exhausted',
            severity: 'temporary',
            scope: { kind: 'quota_group', id: 'fable' },
            since: now - 1_000,
            http_status: 429,
            message: 'Fable weekly limit reached',
          },
        ],
      },
    })
    expect(availabilityStateOf(vm)).toBe('available')
    expect(scheduleStateLabel(vm)).toBe('可用')
    expect(isRestrictedSchedule(vm)).toBe(true)
    expect(restrictionBadgeText(vm)).toContain('Fable 额度耗尽')
    expect(poolStatus(vm).cls).toBe('warn')
    const pills = vmScopePills(vm, now)
    expect(pills).toHaveLength(1)
    expect(pills[0].label).toContain('Fable')
    expect(vmHasHealthEvidence(vm, now)).toBe(true)
  })

  it('enforces Codex suspected_ban with 2/3 strikes as unavailable', () => {
    const now = Date.now()
    const vm = liveVm({
      id: 'vm-codex-strike',
      health_mode: 'enforce',
      health_verdict: {
        credential: {
          kind: 'suspected_ban',
          until_ms: now + 600_000,
          confirm_deadline_ms: now + 10_800_000,
        },
        capacity: [],
        path: { kind: 'ok' },
        schedulability: { kind: 'blocked' },
        findings: [
          {
            axis: 'credential',
            code: 'ban_suspected',
            severity: 'temporary',
            scope: { kind: 'account' },
            since: now - 5_000,
            http_status: 403,
            strikes: { count: 2, threshold: 3, window_ms: 10_800_000 },
          },
        ],
      },
    })
    expect(availabilityStateOf(vm)).toBe('unavailable')
    expect(isRestrictedSchedule(vm)).toBe(false)
    expect(accountStatus(vm).text).toBe('疑似封禁 (2/3)')
    expect(poolStatus(vm).cls).toBe('bad')
  })

  it('uses Gemini model-test health even with shared verdict enforcement enabled', () => {
    const now = Date.now()
    const vm = liveVm({
      id: 'gem-1',
      health_mode: 'enforce',
      gemini: {
        id: 'gem-1',
        proxy_id: 'p1',
        name: 'Gemini 1',
        status: 'restricted',
        account_health: {
          status: 'restricted',
          reason: 'VALIDATION_REQUIRED',
          action_url: 'https://accounts.google.com/signin/continue?sarp=1',
        },
        availability_state: 'unavailable',
        auth_state: 'authorized',
        auth_method: 'oauth',
        kernel_version: null,
        created_at: null,
        updated_at: null,
        models: [],
        runtime_ready: true,
        billing_ready: true,
        account: {
          state: 'ok',
          checked_at: null,
          email: 'g@example.com',
          project_id: 'proj',
          region: 'US',
          plan: 'Pro',
          expires_at: null,
          quotas: [],
          credits: [],
        },
      },
      health_verdict: {
        credential: { kind: 'needs_user_action', action: 'verify_account' },
        capacity: [],
        path: { kind: 'ok' },
        schedulability: { kind: 'blocked' },
        findings: [
          {
            axis: 'credential',
            code: 'verify_account',
            severity: 'action_required',
            scope: { kind: 'account' },
            since: now - 2_000,
            http_status: 403,
            action_url: 'https://accounts.google.com/signin/continue?sarp=1',
          },
        ],
      },
    })
    expect(availabilityStateOf(vm)).toBe('unavailable')
    expect(accountStatus(vm)).toMatchObject({
      cls: 'caution',
      text: '受限',
    })
    expect(poolStatus(vm).text).toBe('受限')
    expect(
      isTrustedActionUrl('https://accounts.google.com/signin/continue?sarp=1')
    ).toBe(true)
    expect(isTrustedActionUrl('https://evil.example.com/phish')).toBe(false)
    expect(isTrustedActionUrl('javascript:alert(1)')).toBe(false)
  })

  it('shows identity drift and the recovery action only blocks in enforce mode', () => {
    const vm = liveVm({
      health_mode: 'enforce',
      health_verdict: {
        credential: { kind: 'needs_user_action', action: 'reauth' },
        capacity: [],
        path: { kind: 'ok' },
        schedulability: { kind: 'blocked' },
        findings: [
          {
            axis: 'credential',
            code: 'identity_drift',
            severity: 'action_required',
            scope: { kind: 'account' },
            since: Date.now(),
            recovery: { kind: 'user_action', action: 'reauth' },
          },
        ],
      },
    })
    expect(availabilityStateOf(vm)).toBe('unavailable')
    expect(accountStatus(vm).text).toContain('身份漂移')
    expect(poolStatus(vm).text).toContain('重新授权')
    const finding = vm.health_verdict!.findings![0]
    expect(reasonCodeLabel(finding.code)).toBe('身份漂移')
    expect(formatRecoveryHint(finding.recovery)).toContain('重新授权')
    expect(availabilityStateOf({ ...vm, health_mode: 'shadow' })).toBe(
      'available'
    )
  })

  it('preserves legacy projection when health_mode is shadow or off', () => {
    const blockedVerdict = liveVm({
      health_mode: 'shadow',
      health_verdict: {
        credential: { kind: 'banned' },
        capacity: [],
        path: { kind: 'ok' },
        schedulability: { kind: 'blocked' },
        findings: [
          {
            axis: 'credential',
            code: 'account_banned',
            severity: 'terminal',
            scope: { kind: 'account' },
            since: Date.now(),
          },
        ],
      },
    })
    expect(availabilityStateOf(blockedVerdict)).toBe('available')
    expect(poolStatus(blockedVerdict).key).toBe('pool')

    const offVm = { ...blockedVerdict, health_mode: 'off' as const }
    expect(availabilityStateOf(offVm)).toBe('available')
    expect(
      verdictPrimaryView(blockedVerdict.health_verdict!).availability
    ).toBe('unavailable')
  })

  it('keeps manual off and tokenless slots unavailable even when enforced verdict is valid', () => {
    const validVerdict = {
      credential: { kind: 'valid' as const },
      capacity: [],
      path: { kind: 'ok' as const },
      schedulability: { kind: 'eligible' as const },
      findings: [],
    }
    const offVm = liveVm({
      health_mode: 'enforce',
      schedule_state: 'off',
      schedulable: false,
      health_verdict: validVerdict,
    })
    expect(availabilityStateOf(offVm)).toBe('unavailable')
    expect(poolStatus(offVm).key).toBe('off')

    const noTokenVm = liveVm({
      health_mode: 'enforce',
      has_token: false,
      health_verdict: validVerdict,
    })
    expect(availabilityStateOf(noTokenVm)).toBe('unavailable')
    expect(poolStatus(noTokenVm).key).toBe('none')
  })
})

describe('saturation-split restrict reasons each get their own badge', () => {
  // 调度器饱和拆分后每个原因各报各的码，面板徽标必须逐一如实显示，
  // 不许再落进「额度限制」兜底（vm-24 假「会话占位已满」教训）。
  const restrictedWith = (restrict_reasons: string[]) =>
    liveVm({
      main_pool: 'anthropic',
      availability_state: 'available',
      restricted: true,
      restrict_reasons,
      schedule_state: 'on',
    })

  it('kernel_busy shows 内核会话槽已满, not 会话占位已满', () => {
    expect(restrictionCopy(restrictedWith(['kernel_busy']))).toBe(
      '内核会话槽已满'
    )
  })

  it('rpm_full shows 每分钟请求数已满', () => {
    expect(restrictionCopy(restrictedWith(['rpm_full']))).toBe(
      '每分钟请求数已满'
    )
  })

  it('sessions_full shows 对话窗口满', () => {
    expect(restrictionCopy(restrictedWith(['sessions_full']))).toBe(
      '对话窗口满'
    )
  })

  it('concurrency_full still shows 同时请求数已满', () => {
    expect(restrictionCopy(restrictedWith(['concurrency_full']))).toBe(
      '同时请求数已满'
    )
  })

  it('seats_full keeps its 会话占位已满 label', () => {
    expect(restrictionCopy(restrictedWith(['seats_full']))).toBe('会话占位已满')
  })
})

describe('saturation-split multi-reason badge priority: slot-level causes win', () => {
  // codex review 实锤：kernel_busy 与 seats_full 同报时，旧顺序会显示假
  // 「会话占位已满」。槽级硬阻塞（并发/内核/RPM）必须优先于 new-session 限制。
  const restrictedWith = (restrict_reasons: string[]) =>
    liveVm({
      main_pool: 'anthropic',
      availability_state: 'available',
      restricted: true,
      restrict_reasons,
      schedule_state: 'on',
    })

  it('kernel_busy + seats_full shows 内核会话槽已满, not 会话占位已满', () => {
    expect(restrictionCopy(restrictedWith(['kernel_busy', 'seats_full']))).toBe(
      '内核会话槽已满'
    )
  })

  it('concurrency_full + sessions_full shows 同时请求数已满', () => {
    expect(
      restrictionCopy(restrictedWith(['concurrency_full', 'sessions_full']))
    ).toBe('同时请求数已满')
  })

  it('rpm_full outranks seats_full', () => {
    expect(restrictionCopy(restrictedWith(['rpm_full', 'seats_full']))).toBe(
      '每分钟请求数已满'
    )
  })

  it('seats_full alone still shows 会话占位已满 (no slot-level cause)', () => {
    expect(restrictionCopy(restrictedWith(['seats_full']))).toBe('会话占位已满')
  })

  it('sessions_full alone still shows 对话窗口满', () => {
    expect(restrictionCopy(restrictedWith(['sessions_full']))).toBe(
      '对话窗口满'
    )
  })
})

describe('vmSessionOccupancy & seatTitle for OpenAI / Claude / Gemini', () => {
  it('excludes Codex display history when split seat counts are present', () => {
    const vm: Vm = {
      id: 'history',
      platform: 'openai',
      sessions: { active: 2, max: 1 },
      online_sessions: 0,
      held_sessions: 0,
    }
    expect(vmSessionOccupancy(vm)).toMatchObject({ used: 0, isFull: false })
    expect(sessionBreakdown(vm)).toBe('在线 0 · 保留中 0')
    const history: Vm = {
      ...vm,
      sessions: {
        active: 2,
        max: 1,
        items: [1, 2].map((index) => ({
          index,
          session_id: `sample${index}`,
          inflight: 0,
          state: 'held' as const,
          held_until: 90000,
        })),
      },
    }
    expect(seatTitle(history)).not.toContain('sample')
    expect(seatTitle(history)).toContain('在线 0 · 保留中 0')
  })
  it('falls back to the legacy total when a live node omits the split', () => {
    const vm: Vm = {
      id: 'old',
      platform: 'anthropic',
      seats_used: 1,
      seats_max: 3,
    }
    expect(sessionBreakdown(vm)).toBe('占用 1')
    expect(
      sessionBreakdown({ ...vm, online_sessions: 0, held_sessions: 0 })
    ).toBe('占用 1')
    expect(
      sessionBreakdown({ ...vm, online_sessions: 0, held_sessions: 1 })
    ).toBe('在线 0 · 保留中 1')
  })

  it('separates OpenAI session occupancy from live inflight request count (capped and uncapped)', () => {
    const cappedCodex: Vm = {
      id: 'vm-c1',
      platform: 'openai',
      seats_used: null,
      seats_max: null,
      seat_sessions: null,
      inflight: 1,
      max_concurrency: 4,
      queue_depth: 1,
      session_active: 2,
      session_max: 6,
      sessions: {
        active: 2,
        max: 6,
        idle_min: 5,
        items: [
          {
            index: 1,
            session_id: 'sess-alpha-1234',
            state: 'active',
            inflight: 1,
          },
          {
            index: 2,
            session_id: 'sess-beta-5678',
            state: 'held',
            inflight: 0,
          },
        ],
      },
    }
    const occ = vmSessionOccupancy(cappedCodex)
    expect(occ).toMatchObject({
      kind: 'codex',
      used: 2,
      max: 6,
      isFull: false,
      label: '会话占用',
    })
    expect(occ?.sessions).toHaveLength(2)
    expect(vmRequestingCount(cappedCodex)).toBe(1)
    const tip = seatTitle(cappedCodex)
    expect(tip).toContain('会话占用 2/6')
    expect(tip).toContain('请求中 1/4')
    expect(tip).toContain('排队 1')
    expect(tip).toContain('在线')
    expect(tip).toContain('保留中')

    const uncappedCodex: Vm = {
      id: 'vm-c2',
      platform: 'openai',
      seats_used: null,
      seats_max: null,
      seat_sessions: null,
      inflight: 3,
      max_concurrency: 4,
      session_active: 2,
      session_max: 0,
      sessions: { active: 2, max: 0 },
    }
    expect(vmSessionOccupancy(uncappedCodex)).toMatchObject({
      kind: 'codex',
      used: 2,
      max: null,
      isFull: false,
    })
    expect(vmRequestingCount(uncappedCodex)).toBe(3)
    expect(seatTitle(uncappedCodex)).toContain('会话占用 2/不限')
    expect(seatTitle(uncappedCodex)).toContain('请求中 3/4')
  })
  it('calls a session that only has queued requests 排队中', () => {
    const waiting = {
      index: 1,
      session_id: 'root',
      state: 'occupied',
      inflight: 0,
      subagents_queued: 2,
    }
    const claude: Vm = {
      id: 'c',
      seats_used: 0,
      seats_max: 2,
      seat_sessions: [waiting],
    }
    const codex: Vm = {
      id: 'x',
      platform: 'openai',
      sessions: { active: 0, max: 2, items: [waiting] },
    }
    expect(seatTitle(claude)).toContain('#1 root 排队中')
    expect(seatTitle(codex)).toContain('#1 root 排队中')
  })
})
