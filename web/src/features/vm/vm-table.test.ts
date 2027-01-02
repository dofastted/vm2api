import type { Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import { filterVms, sortVms } from './vm-table'

function vm(over: Partial<Vm> = {}): Vm {
  return {
    id: 'vm-01',
    has_token: true,
    has_refresh: true,
    availability: { key: 'ok', usable: true, text: '可用' },
    ...over,
  }
}

describe('filterVms fleet chips', () => {
  it('同时列出原号和现号，默认按现号定位，旧接口仍按原号', () => {
    const a = vm({
      id: 'vm-70',
      slot_seq: 19,
      slot_code: 'vm-a-19',
      display_slot_code: 'vm-a-70',
      display_slot_seq: 70,
    })
    const b = vm({
      id: 'vm-19',
      slot_seq: 71,
      slot_code: 'vm-a-71',
      display_slot_code: 'vm-a-19',
      display_slot_seq: 19,
    })
    const find = (items: Vm[]) =>
      sortVms(filterVms(items, 'VM-A-19', 'all'), 'slot', 'asc').map(
        (v) => v.id
      )
    expect(find([a, b])).toEqual(['vm-19', 'vm-70'])
    expect(find([a])).toEqual(['vm-70'])
    expect(find([b])).toEqual(['vm-19'])
    expect(
      find([vm({ id: 'vm-70', slot_seq: 19, slot_code: 'vm-a-19' })])
    ).toEqual(['vm-70'])
  })

  it('sorts total spend key by lifetime cost', () => {
    const high = vm({
      id: 'high',
      window_7d_cost: 1,
      lifetime_usage: { cost: 40, tokens: 99 },
    })
    const low = vm({
      id: 'low',
      window_7d_cost: 28,
      lifetime_usage: { cost: 30, tokens: 99 },
    })
    expect(sortVms([low, high], 'total', 'desc').map((row) => row.id)).toEqual([
      'high',
      'low',
    ])
  })

  const pool = vm({ id: 'pool', schedule_state: 'on', schedulable: true })
  const restricted = vm({
    id: 'restricted',
    schedulable: true,
    schedule_state: 'restricted',
    restriction_reason: 'quota_5h_header',
    availability: {
      key: 'quota',
      usable: true,
      text: '5h 限制',
      reason: 'quota_5h_header',
    },
  })
  const cool = vm({
    id: 'cool',
    schedulable: true,
    schedule_state: 'restricted',
    restriction_reason: 'rate_limited',
    availability: { key: 'cool', usable: true, text: '冷却中' },
  })
  const off = vm({
    id: 'off',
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
  const leftover = vm({
    id: 'leftover',
    schedulable: false,
    schedule_disabled_reason: 'quota_7d_safety',
    availability: {
      key: 'off',
      usable: false,
      text: '调度关',
      reason: 'quota_7d_safety',
    },
  })
  const warn = vm({
    id: 'warn',
    schedulable: true,
    schedule_state: 'on',
    near_limit: true,
    utilization_5h: 0.86,
    status_5h: 'allowed_warning',
    availability: undefined,
  })
  const all = [pool, restricted, cool, off, leftover, warn]

  it('keeps restricted (quota / cooldown / leftover / seats-full) inside available instead of a separate state', () => {
    expect(filterVms(all, '', 'available').map((row) => row.id)).toEqual([
      'pool',
      'restricted',
      'cool',
      'leftover',
      'warn',
    ])
  })

  it('groups manually off, bad, and revoked slots under unavailable', () => {
    const bad = vm({
      id: 'bad',
      availability: {
        key: 'bad',
        usable: false,
        text: '无效凭证',
        reason: 'credential_refresh_failed',
      },
      refresh_error: 'invalid_grant',
    })
    const revoked = vm({
      id: 'revoked',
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
    expect(
      filterVms([...all, bad, revoked], '', 'unavailable').map((row) => row.id)
    ).toEqual(['off', 'bad', 'revoked'])
  })

  it('按编号或花费排序时不再把受限和暂停的槽排到后面', () => {
    const a1Restricted = vm({
      id: 'vm-1',
      slot_code: 'vm-a-01',
      slot_seq: 1,
      schedule_state: 'on',
      availability_state: 'available',
      restricted: true,
      restrict_reasons: ['rate_limited_429'],
      restriction_text: '429 冷却中',
      today_cost: 99,
    })
    const a2Healthy = vm({
      id: 'vm-2',
      slot_code: 'vm-a-02',
      slot_seq: 2,
      schedule_state: 'on',
      availability_state: 'available',
      restricted: false,
      today_cost: 5,
    })
    const a3Unavailable = vm({
      id: 'vm-3',
      slot_code: 'vm-a-03',
      slot_seq: 3,
      schedule_state: 'off',
      schedulable: false,
      availability_state: 'unavailable',
      today_cost: 500,
    })
    expect(
      sortVms([a3Unavailable, a1Restricted, a2Healthy], 'slot', 'asc').map(
        (r) => r.id
      )
    ).toEqual(['vm-1', 'vm-2', 'vm-3'])
    expect(
      sortVms([a3Unavailable, a1Restricted, a2Healthy], 'today', 'desc').map(
        (r) => r.id
      )
    ).toEqual(['vm-3', 'vm-1', 'vm-2'])
    const a1Recovered = {
      ...a1Restricted,
      restricted: false,
      restrict_reasons: [],
      restriction_text: undefined,
    }
    expect(
      sortVms([a3Unavailable, a1Recovered, a2Healthy], 'slot', 'asc').map(
        (r) => r.id
      )
    ).toEqual(['vm-1', 'vm-2', 'vm-3'])
  })

  it('splits Claude and OpenAI slots', () => {
    const claude = vm({ id: 'claude', platform: 'anthropic' })
    const openai = vm({ id: 'openai', platform: 'openai' })
    const rows = [...all, claude, openai]
    expect(filterVms(rows, '', 'all', 'gpt').map((row) => row.id)).toEqual([
      'openai',
    ])
    expect(filterVms(rows, '', 'all', 'claude').map((row) => row.id)).toEqual([
      'pool',
      'restricted',
      'cool',
      'off',
      'leftover',
      'warn',
      'claude',
    ])
  })

  it('sorts by subscription expiry and keeps slots without expiry at the bottom', () => {
    const soon = vm({
      id: 'soon',
      subscription_expires_at: '2026-12-05',
      subscription_expires_source: 'manual',
    })
    const later = vm({
      id: 'later',
      subscription_expires_at: '2026-12-25',
      subscription_expires_source: 'manual',
    })
    const unknown = vm({ id: 'unknown' })
    const dead = vm({
      id: 'dead',
      subscription_expires_at: '2026-12-02',
      subscription_expires_source: 'manual',
      refresh_error: 'oauth_revoked',
      availability: {
        key: 'bad',
        usable: false,
        text: '无效凭证',
        reason: 'oauth_revoked',
      },
    })
    const items = [unknown, later, dead, soon]
    expect(sortVms(items, 'expiry', 'asc').map((row) => row.id)).toEqual([
      'dead',
      'soon',
      'later',
      'unknown',
    ])
    expect(sortVms(items, 'expiry', 'desc').map((row) => row.id)).toEqual([
      'later',
      'soon',
      'dead',
      'unknown',
    ])
  })

  it('sorts slots naturally by provider prefix and numeric sequence (slot sort) and searches slot_code', () => {
    const a2 = vm({
      id: 'vm-2',
      platform: 'anthropic',
      slot_code: 'vm-a-02',
      slot_seq: 2,
    })
    const a10 = vm({
      id: 'vm-10',
      platform: 'anthropic',
      slot_code: 'vm-a-10',
      slot_seq: 10,
    })
    const a1 = vm({
      id: 'vm-1',
      platform: 'anthropic',
      slot_code: 'vm-a-01',
      slot_seq: 1,
    })
    const c1 = vm({
      id: 'vm-c1',
      platform: 'openai',
      slot_code: 'vm-c-01',
      slot_seq: 1,
    })
    const g2 = vm({
      id: 'gem-2',
      slot_code: 'g-02',
      slot_seq: 2,
      availability_state: 'available',
      gemini: {
        auth_state: 'authorized',
        models: ['gemini-2.5-pro'],
        models_discovered: true,
      } as Vm['gemini'],
    })
    const g1 = vm({
      id: 'gem-1',
      slot_code: 'g-01',
      slot_seq: 1,
      availability_state: 'available',
      gemini: {
        auth_state: 'authorized',
        models: ['gemini-2.5-pro'],
        models_discovered: true,
      } as Vm['gemini'],
    })
    const sorted = sortVms([g2, a10, c1, a2, g1, a1], 'slot', 'asc')
    expect(sorted.map((r) => r.slot_code)).toEqual([
      'vm-a-01',
      'vm-a-02',
      'vm-a-10',
      'vm-c-01',
      'g-01',
      'g-02',
    ])
    expect(filterVms([g2, a1], 'g-02', 'all').map((r) => r.id)).toEqual([
      'gem-2',
    ])
  })
})
