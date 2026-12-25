import { describe, expect, it } from 'vitest'
import {
  concInfo,
  fableCardInfo,
  fableState,
  fableUsedOf,
  weeklySplitInfo,
} from './fable-status'

describe('Weekly split readings', () => {
  it.each([
    [0.3, 0.35, 0.15, 50, 50],
    [0, 0.65, 0, 65, 0],
    [1, 0, 0.65, 0, 65],
    [0.5, 0.25, 0.125, 50, 25],
  ])(
    'uses each model group’s own share (%s)',
    (share, regularUsed, fableUsed, regularFill, fableFill) => {
      expect(
        weeklySplitInfo({
          weekly_split: {
            enabled: true,
            fable_share: share,
            regular_used_weekly: regularUsed,
            fable_used_weekly: fableUsed,
          },
        })
      ).toMatchObject({ share, regularFill, fableFill })
    }
  )
})

describe('Fable quota readings', () => {
  it.each([
    {},
    { fable_inflight: 0, fable_max: 4 },
    { fable_inflight: 6, fable_max: 4 },
  ])('ignores legacy Fable concurrency fields %j', (legacy) => {
    const subject = {
      ...legacy,
      utilization_7d_oi: 0.25,
      fable_cooldown_until: Date.now() + 60_000,
    }
    expect(fableCardInfo(subject)).toMatchObject({
      usedPct: 25,
      bits: ['冷却中'],
    })
  })

  it('shows account concurrency even when the old Fable count exceeds its cap', () => {
    const info = concInfo({
      inflight: 7,
      max_concurrency: 12,
      fable_inflight: 6,
      fable_max: 4,
    })
    expect(info).toMatchObject({ inf: 7, max: 12, title: '账号 7/12' })
    expect(
      concInfo({
        inflight: 7,
        max_concurrency: 12,
        effective_max_concurrency: 10,
      })
    ).toMatchObject({ inf: 7, max: 10, title: '账号 7/10' })
  })

  it('shows 无额度 instead of 未探测 while upstream wants usage credits', () => {
    const until = new Date(Date.now() + 60_000).toISOString()
    const subject = {
      account_tier: 'pro',
      utilization_7d_oi: 0.25,
      fable_credits_required: { model: 'claude-fable-5-2', until },
    }
    expect(fableState(subject)).toMatchObject({
      usedPct: null,
      tone: { cls: 'bad', text: '无额度' },
    })
    expect(fableCardInfo(subject)).toMatchObject({
      usedPct: null,
      badgeText: '无额度',
      badgeCls: 'bad',
    })
  })

  it('shows both eligible plans when the Fable plan gate blocks a slot', () => {
    const subject = { account_tier: 'pro', fable_requires_max: true }
    expect(fableState(subject)).toMatchObject({
      usedPct: null,
      tone: { text: '仅 Max 或 Team Premium' },
    })
    expect(fableCardInfo(subject).badgeText).toBe('仅 Max 或 Team Premium')
  })

  it('drops the usage-credits mark once it has expired', () => {
    const until = new Date(Date.now() - 1_000).toISOString()
    const subject = {
      account_tier: 'pro',
      fable_credits_required: { model: 'claude-fable-5-2', until },
    }
    expect(fableState(subject).tone.text).toBe('未探测')
  })

  it('uses the returned window regardless of the subscription tier', () => {
    for (const account_tier of ['pro', 'max', 'team', undefined]) {
      const subject = { account_tier, utilization_7d_oi: 0.25 }
      expect(fableUsedOf(subject)).toBe(0.25)
      expect(fableState(subject).usedPct).toBe(25)
      expect(fableCardInfo(subject).usedPct).toBe(25)
    }
  })

  it('keeps a measured zero distinct from absent or invalid readings', () => {
    expect(fableUsedOf({ utilization_7d_oi: 0 })).toBe(0)
    for (const utilization_7d_oi of [
      undefined,
      null,
      '',
      ' ',
      'invalid',
      -1,
      NaN,
    ]) {
      const subject = { account_tier: 'pro', utilization_7d_oi }
      expect(fableUsedOf(subject)).toBeNull()
      expect(fableState(subject).tone.text).toBe('未探测')
      expect(fableCardInfo(subject)).toMatchObject({
        usedPct: null,
        badgeText: '未探测',
        badgeCls: 'none',
      })
    }
  })

  it('retains upstream permission denials without drawing a full usage bar', () => {
    const subject = {
      account_tier: 'pro',
      utilization_7d_oi: 1,
      fable: { status: 403, error: 'Fable requires a Max plan' },
    }
    expect(fableUsedOf(subject)).toBeNull()
    expect(fableState(subject).tone.text).toBe('无 Fable 权限')
    expect(fableCardInfo(subject)).toMatchObject({
      usedPct: null,
      badgeText: '无 Fable 权限',
      badgeCls: 'bad',
    })
  })

  it('includes the returned reset time with a measured window', () => {
    const reset = new Date(Date.now() + 3600_000).toISOString()
    const info = fableCardInfo({ utilization_7d_oi: 0, reset_7d_oi: reset })
    expect(info.reset).toBe(reset)
    expect(info.bits.some((bit) => bit.includes('后重置'))).toBe(true)
  })
})
