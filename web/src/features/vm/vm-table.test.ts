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

  it('groups by status by default but sorts explicit costs across the entire result', () => {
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
      sortVms([a3Unavailable, a1Restricted, a2Healthy], 'default', 'asc').map(
        (r) => r.id
      )
    ).toEqual(['vm-2', 'vm-1', 'vm-3'])
    expect(
      sortVms([a3Unavailable, a1Restricted, a2Healthy], 'today', 'desc').map(
        (r) => r.id
      )
    ).toEqual(['vm-3', 'vm-1', 'vm-2'])
    // Once restriction clears, vm-1 rises back ahead of vm-2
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

  it.each([
    'queue',
    'inflight',
    'seats',
    '7d',
    'fable',
    'total',
    'tokens',
    'perReq',
    'requests',
    'today',
  ] as const)(
    'orders %s globally, preserving zero and putting unknowns last in either direction',
    (key) => {
      const unknown = vm({ id: 'unknown' })
      function measured(id: string, value: number) {
        return vm({
          id,
          restricted: value > 0,
          queue_depth: value,
          inflight: value,
          seats_used: value,
          seats_max: 10,
          subscription_type: 'pro',
          usage_has_fable: true,
          utilization_7d_oi: value / 10,
          utilization_7d: value / 10,
          total_cost: value,
          window_7d_tokens: value,
          window_7d_cost: value,
          window_7d_requests: 2,
          today_requests: value,
          today_cost: value,
        })
      }
      const slots = [unknown, measured('idle', 0), measured('busy', 5)]
      expect(sortVms(slots, key, 'asc').map((row) => row.id)).toEqual([
        'idle',
        'busy',
        'unknown',
      ])
      expect(sortVms(slots, key, 'desc').map((row) => row.id)).toEqual([
        'busy',
        'idle',
        'unknown',
      ])
    }
  )

  it('uses discovered Google model counts and sorts unread catalogs after real zero', () => {
    function google(id: string, models: string[], discovered = true): Vm {
      return vm({
        id,
        gemini: {
          id,
          name: id,
          auth_state: 'authorized',
          auth_method: 'api_key',
          proxy_id: 'p',
          runtime_ready: true,
          billing_ready: true,
          kernel_version: '0.5.0',
          created_at: null,
          updated_at: null,
          account: null,
          models_discovered: discovered,
          models,
        },
      })
    }
    const rows = [
      google('unknown', [], false),
      google('empty', []),
      google('ready', ['gemini-3-pro']),
    ]
    expect(sortVms(rows, 'models', 'desc').map((row) => row.id)).toEqual([
      'ready',
      'empty',
      'unknown',
    ])
    expect(sortVms(rows, 'models', 'asc').map((row) => row.id)).toEqual([
      'empty',
      'ready',
      'unknown',
    ])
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
