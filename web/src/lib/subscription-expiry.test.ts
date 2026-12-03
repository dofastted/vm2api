import type { Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import {
  resolveSubscriptionExpiry,
  shiftCalendarDate,
  subscriptionDateInputValue,
  subscriptionSortKey,
} from './subscription-expiry'

const NOW = new Date(2026, 11, 1, 12, 0, 0, 0).getTime()

describe('resolveSubscriptionExpiry', () => {
  it('returns null when no subscription expiry exists', () => {
    expect(resolveSubscriptionExpiry({ id: 'cc-01' }, NOW)).toBeNull()
    expect(
      resolveSubscriptionExpiry({ id: 'cx-01', platform: 'openai' }, NOW)
    ).toBeNull()
    expect(subscriptionSortKey({ id: 'cc-01' }, NOW)).toBeNull()
  })

  it('parses YYYY-MM-DD as local end-of-day without UTC midnight day shift', () => {
    const today = resolveSubscriptionExpiry(
      {
        id: 'cc-01',
        subscription_expires_at: '2026-12-01',
        subscription_expires_source: 'manual',
      },
      NOW
    )
    expect(today).not.toBeNull()
    expect(today?.dateText).toBe('2026-12-01')
    expect(today?.tone).toBe('bad')
    expect(today?.badgeText).toBe('12-01 · 1d')
    expect(today?.source).toBe('manual')
    expect(today?.staleOauthCycle).toBe(false)

    const afterDayEnd = new Date(2026, 11, 2, 0, 0, 1, 0).getTime()
    const expired = resolveSubscriptionExpiry(
      {
        id: 'cc-01',
        subscription_expires_at: '2026-12-01',
        subscription_expires_source: 'manual',
      },
      afterDayEnd
    )
    expect(expired?.badgeText).toBe('12-01 · 已到期')
    expect(expired?.tone).toBe('bad')
  })

  it('applies urgency thresholds (>7d muted, <=7d warn, <=3d bad) and year prefix across years', () => {
    const ok = resolveSubscriptionExpiry(
      {
        id: 'cc-01',
        subscription_expires_at: '2027-01-15',
        subscription_expires_source: 'manual',
      },
      NOW
    )
    expect(ok?.tone).toBe('muted')
    expect(ok?.badgeText).toBe('27-01-15 · 46d')

    const warn = resolveSubscriptionExpiry(
      {
        id: 'cc-01',
        subscription_expires_at: '2026-12-07',
        subscription_expires_source: 'manual',
      },
      NOW
    )
    expect(warn?.tone).toBe('warn')
    expect(warn?.badgeText).toBe('12-07 · 7d')

    const near = resolveSubscriptionExpiry(
      {
        id: 'cc-01',
        subscription_expires_at: '2026-12-03',
        subscription_expires_source: 'manual',
      },
      NOW
    )
    expect(near?.tone).toBe('bad')
    expect(near?.badgeText).toBe('12-03 · 3d')
  })

  it('marks stale OAuth id_token cycle as 待刷新 when live OpenAI plan_type is still paid', () => {
    const staleIso = new Date(2026, 10, 26, 12, 0, 0, 0).toISOString()
    const vm: Vm = {
      id: 'gpt-01',
      platform: 'openai',
      has_token: true,
      plan_type: 'promax',
      chatgpt_subscription_active_until: staleIso,
    }
    const stale = resolveSubscriptionExpiry(vm, NOW)
    expect(stale).not.toBeNull()
    expect(stale?.staleOauthCycle).toBe(true)
    expect(stale?.tone).toBe('caution')
    expect(stale?.badgeText).toBe('11-26 · 待刷新')

    // Additional paid OpenAI plans (go/prolite/business/enterprise/edu variants) remain live.
    for (const planType of [
      'go',
      'prolite',
      'self_serve_business_prolite',
      'enterprise_cbp_usage_based',
      'edu_plus',
    ]) {
      const res = resolveSubscriptionExpiry({ ...vm, plan_type: planType }, NOW)
      expect(res?.staleOauthCycle).toBe(true)
      expect(res?.tone).toBe('caution')
      expect(res?.badgeText).toBe('11-26 · 待刷新')
    }

    // Downgraded to free tiers, missing token, dead cred, or manual expiry remains hard expired.
    for (const planType of ['free', 'free_workspace', 'guest']) {
      expect(
        resolveSubscriptionExpiry({ ...vm, plan_type: planType }, NOW)
          ?.badgeText
      ).toBe('11-26 · 已到期')
    }
    expect(
      resolveSubscriptionExpiry({ ...vm, has_token: false }, NOW)?.badgeText
    ).toBe('11-26 · 已到期')
    expect(
      resolveSubscriptionExpiry(
        {
          ...vm,
          availability: { key: 'bad', text: '无效凭证', usable: false },
        },
        NOW
      )?.tone
    ).toBe('bad')
    expect(
      resolveSubscriptionExpiry({ ...vm, refresh_error: 'oauth_revoked' }, NOW)
        ?.tone
    ).toBe('bad')
    expect(
      resolveSubscriptionExpiry(
        {
          ...vm,
          subscription_expires_at: '2026-11-26',
          subscription_expires_source: 'manual',
        },
        NOW
      )?.badgeText
    ).toBe('11-26 · 已到期')
  })

  it('computes calendar date shifts and date input values cleanly', () => {
    expect(shiftCalendarDate('2026-12-01', 30)).toBe('2026-12-31')
    expect(shiftCalendarDate('2026-12-31', 1)).toBe('2027-01-01')
    expect(
      subscriptionDateInputValue({
        id: 'cc-01',
        subscription_expires_at: '2026-12-20',
        subscription_expires_source: 'manual',
      })
    ).toBe('2026-12-20')
  })
})
