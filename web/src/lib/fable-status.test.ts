import { describe, expect, it } from 'vitest'
import {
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
    expect(fableCardInfo(subject, 4)).toMatchObject({
      usedPct: null,
      badgeText: '无额度',
      badgeCls: 'bad',
    })
  })

  it('shows 仅 Max on a non-Max slot when Fable only goes to Max', () => {
    const subject = { account_tier: 'pro', fable_requires_max: true }
    expect(fableState(subject)).toMatchObject({
      usedPct: null,
      tone: { text: '仅 Max' },
    })
    expect(fableCardInfo(subject, 4).badgeText).toBe('仅 Max')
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
      expect(fableCardInfo(subject, 4).usedPct).toBe(25)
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
      expect(fableCardInfo(subject, 4)).toMatchObject({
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
    expect(fableCardInfo(subject, 4)).toMatchObject({
      usedPct: null,
      badgeText: '无 Fable 权限',
      badgeCls: 'bad',
    })
  })

  it('includes the returned reset time with a measured window', () => {
    const reset = new Date(Date.now() + 3600_000).toISOString()
    const info = fableCardInfo({ utilization_7d_oi: 0, reset_7d_oi: reset }, 4)
    expect(info.reset).toBe(reset)
    expect(info.bits.some((bit) => bit.includes('后重置'))).toBe(true)
  })
})
