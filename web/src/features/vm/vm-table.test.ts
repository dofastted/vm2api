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

  it('keeps 在池 from counting restricted', () => {
    expect(filterVms(all, '', 'pool').map((row) => row.id)).toEqual([
      'pool',
      'warn',
    ])
  })

  it('filters 受限 from cool / quota, including leftover quota-off', () => {
    expect(filterVms(all, '', 'restricted').map((row) => row.id)).toEqual([
      'restricted',
      'cool',
      'leftover',
    ])
  })

  it('keeps 关闭调用 as operator off only', () => {
    expect(filterVms(all, '', 'off').map((row) => row.id)).toEqual(['off'])
  })

  it('selects 无效凭证 and 已吊销 together under the dead zone', () => {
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
      filterVms([...all, bad, revoked], '', 'dead').map((row) => row.id)
    ).toEqual(['bad', 'revoked'])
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

  it('sorts by subscription expiry and keeps slots without expiry or dead credentials at the bottom', () => {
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
      'soon',
      'later',
      'unknown',
      'dead',
    ])
    expect(sortVms(items, 'expiry', 'desc').map((row) => row.id)).toEqual([
      'later',
      'soon',
      'unknown',
      'dead',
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
      gemini: {} as Vm['gemini'],
    })
    const g1 = vm({
      id: 'gem-1',
      slot_code: 'g-01',
      slot_seq: 1,
      gemini: {} as Vm['gemini'],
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
