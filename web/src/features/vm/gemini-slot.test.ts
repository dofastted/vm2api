import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import { geminiQuotaWindows, geminiSlot } from './gemini-slot'

const now = '2026-11-29T12:00:00Z'
const future = '2026-11-30T12:00:00Z'
const past = '2026-11-29T11:59:00Z'

function environment(): GeminiEnvironment {
  return {
    id: 'gemini-quota',
    name: 'Gemini',
    proxy_id: 'proxy-01',
    auth_state: 'authorized',
    auth_method: 'oauth',
    runtime_ready: false,
    billing_ready: false,
    proxy_ready: true,
    kernel_version: '0.3.0',
    created_at: null,
    updated_at: null,
    models_discovered: true,
    models: ['gemini-4-neon-high'],
    account: {
      state: 'ok',
      checked_at: now,
      email: null,
      project_id: null,
      region: null,
      plan: null,
      expires_at: null,
      quotas: [],
      quota_groups: [],
      credits: [],
    },
    quota_status: {
      state: 'unknown',
      model_count: 1,
      exhausted_models: [],
      unknown_count: 1,
      checked_at: now,
      reset_at: null,
      snapshot_state: 'fresh',
    },
  }
}

describe('Gemini quota window freshness', () => {
  beforeEach(() => vi.useFakeTimers({ now: new Date(now) }))
  afterEach(() => vi.useRealTimers())

  it.each([past, now])(
    'discards reset windows at or before now: %s',
    (resetAt) => {
      const env = environment()
      env.account!.quota_groups = [
        {
          name: 'Gemini',
          windows: [
            {
              id: 'gemini-5h',
              period: '5h',
              remaining_fraction: 0,
              reset_at: resetAt,
            },
            {
              id: 'gemini-weekly',
              period: 'weekly',
              remaining_fraction: 0,
              reset_at: resetAt,
            },
          ],
        },
      ]
      env.account!.quotas = [
        { model: env.models[0], remaining_fraction: 0, reset_at: resetAt },
      ]
      expect(geminiQuotaWindows(env)).toEqual({
        fiveHour: { utilization: null, resetAt: null },
        weekly: { utilization: null, resetAt: null },
      })
    }
  )

  it('does not borrow third-party windows when Gemini windows have reset', () => {
    const env = environment()
    env.models.push('claude-sonnet-4-6')
    env.quota_status!.model_count = 2
    env.account!.quota_groups = [
      {
        name: 'Gemini',
        windows: [
          {
            id: 'gemini-5h',
            period: '5h',
            remaining_fraction: 0,
            reset_at: past,
          },
          {
            id: 'gemini-weekly',
            period: 'weekly',
            remaining_fraction: 0,
            reset_at: past,
          },
        ],
      },
      {
        name: 'Claude / 3P',
        windows: [
          {
            id: '3p-5h',
            period: '5h',
            remaining_fraction: 0.25,
            reset_at: future,
          },
          {
            id: '3p-weekly',
            period: 'weekly',
            remaining_fraction: 0.5,
            reset_at: future,
          },
        ],
      },
    ]
    expect(geminiQuotaWindows(env)).toEqual({
      fiveHour: { utilization: null, resetAt: null },
      weekly: { utilization: null, resetAt: null },
    })
  })

  it.each([
    { remaining_fraction: 0, reset_at: past },
    { remaining_fraction: null, reset_at: future },
  ])(
    'does not present a periodless model reading as a five-hour window: %j',
    (reading) => {
      const env = environment()
      env.account!.quota_groups = [
        {
          name: 'Gemini',
          windows: [
            {
              id: 'gemini-5h',
              period: '5h',
              ...reading,
            },
          ],
        },
      ]
      env.account!.quotas = [
        { model: env.models[0], remaining_fraction: 0.5, reset_at: future },
      ]
      expect(geminiQuotaWindows(env).fiveHour).toEqual({
        utilization: null,
        resetAt: reading.reset_at === future ? future : null,
      })
    }
  )

  it.each([
    { canonicalReset: future, expected: 0.25 },
    { canonicalReset: past, expected: 0.75 },
  ])(
    'prefers a current canonical bucket and accepts other shared IDs: %j',
    ({ canonicalReset, expected }) => {
      const env = environment()
      env.account!.quota_groups = [
        {
          name: 'Shared pool',
          windows: [
            {
              id: 'public-5h',
              period: '5h',
              remaining_fraction: 0.25,
              reset_at: future,
            },
            {
              id: 'gemini-5h',
              period: '5h',
              remaining_fraction: 0.75,
              reset_at: canonicalReset,
            },
            {
              id: 'g-7d',
              period: 'weekly',
              remaining_fraction: 0.5,
              reset_at: future,
            },
          ],
        },
        {
          name: 'Gemini Argon',
          windows: [
            {
              id: 'gemini-dedicated-weekly',
              period: 'weekly',
              remaining_fraction: 0,
              reset_at: future,
            },
          ],
        },
      ]
      expect(geminiQuotaWindows(env)).toEqual({
        fiveHour: { utilization: expected, resetAt: future },
        weekly: { utilization: 0.5, resetAt: future },
      })
    }
  )

  it('accepts normalized periods from a shared group without canonical IDs', () => {
    const env = environment()
    env.account!.quota_groups = [
      {
        name: '公共额度',
        windows: [
          {
            id: 'public-week',
            period: 'weekly',
            remaining_fraction: 0.5,
            reset_at: future,
          },
        ],
      },
      {
        name: '公共额度',
        windows: [
          {
            id: '3p-weekly',
            period: 'weekly',
            remaining_fraction: 0,
            reset_at: future,
          },
        ],
      },
    ]
    expect(geminiQuotaWindows(env).weekly).toEqual({
      utilization: 0.5,
      resetAt: future,
    })
  })

  it('leaves a missing shared period unknown when only dedicated model quotas exist', () => {
    const env = environment()
    env.account!.quota_groups = [
      {
        name: 'Gemini',
        windows: [
          {
            id: 'gemini-5h',
            period: '5h',
            remaining_fraction: 0.5,
            reset_at: future,
          },
        ],
      },
    ]
    env.account!.model_catalog = [
      {
        id: env.models[0],
        provider: 'google',
        quota_group: 'gemini-argon-wtu',
      },
    ]
    env.account!.quotas = [
      { model: env.models[0], remaining_fraction: 0, reset_at: future },
      { model: 'claude-opus', remaining_fraction: 0, reset_at: future },
    ]
    expect(geminiQuotaWindows(env).weekly).toEqual({
      utilization: null,
      resetAt: null,
    })
  })

  it('hides numeric readings for an explicitly unknown snapshot', () => {
    const env = environment()
    env.quota_status!.snapshot_state = 'unknown'
    env.account!.quotas = [
      { model: env.models[0], remaining_fraction: 0, reset_at: future },
    ]
    env.account!.quota_groups = [
      {
        name: 'Gemini',
        windows: [
          {
            id: 'gemini-weekly',
            period: 'weekly',
            remaining_fraction: 0,
            reset_at: future,
          },
        ],
      },
    ]
    expect(geminiQuotaWindows(env)).toEqual({
      fiveHour: { utilization: null, resetAt: null },
      weekly: { utilization: null, resetAt: null },
    })
  })

  it('retains last valid non-expired readings for a stale snapshot', () => {
    const env = environment()
    env.quota_status!.snapshot_state = 'stale'
    env.account!.quotas = [
      { model: env.models[0], remaining_fraction: 0.4, reset_at: future },
    ]
    env.account!.quota_groups = [
      {
        name: 'Gemini',
        windows: [
          {
            id: 'gemini-weekly',
            period: 'weekly',
            remaining_fraction: 0.2,
            reset_at: future,
          },
        ],
      },
    ]
    expect(geminiQuotaWindows(env)).toEqual({
      fiveHour: { utilization: 0.6, resetAt: future },
      weekly: { utilization: 0.8, resetAt: future },
    })
  })

  it('falls back to long-horizon quotas for weekly when quota_groups lacks weekly and surfaces agy_usage source', () => {
    const env = environment()
    const sevenDaysLater = '2026-12-06T12:00:00Z'
    env.account!.usage_source = 'agy_usage'
    env.account!.quota_groups = []
    env.account!.quotas = [
      {
        model: env.models[0],
        remaining_fraction: 0.35,
        reset_at: sevenDaysLater,
      },
    ]
    expect(geminiQuotaWindows(env).weekly).toEqual({
      utilization: 0.65,
      resetAt: sevenDaysLater,
    })
    const vm = geminiSlot(env)
    expect(vm.last_probe?.source).toBe('agy_usage')
    expect(vm.utilization_7d).toBeCloseTo(0.65)
  })

  it.each([true, false])(
    'preserves old-host readings without snapshot freshness (projection: %s)',
    (hasProjection) => {
      const env = environment()
      if (hasProjection) delete env.quota_status!.snapshot_state
      else delete env.quota_status
      env.account!.quotas = [
        { model: env.models[0], remaining_fraction: 0.25, reset_at: null },
      ]
      expect(geminiQuotaWindows(env).fiveHour).toEqual({
        utilization: 0.75,
        resetAt: null,
      })
    }
  )

  it('does not retain a past reset label when the reading itself is unknown', () => {
    const env = environment()
    env.account!.quota_groups = [
      {
        name: 'Gemini',
        windows: [
          {
            id: 'gemini-weekly',
            period: 'weekly',
            remaining_fraction: null,
            reset_at: past,
          },
        ],
      },
    ]
    expect(geminiQuotaWindows(env).weekly).toEqual({
      utilization: null,
      resetAt: null,
    })
  })

  it('maps slot_code, slot_seq, top-level email, lifetime_usage, and credential lifecycle fields onto Vm', () => {
    const env = environment()
    env.slot_code = 'g-03'
    env.slot_seq = 3
    env.email = 'top@gmail.com'
    env.lifetime_usage = { cost: 5.5, tokens: 12000, requests: 9 }
    env.credential_lifecycle = {
      lifecycle_id: 'lc-g3',
      credential_key: 'gemini:top',
      provider: 'gemini',
      slot_code: 'g-03',
      email: 'top@gmail.com',
      status: 'active',
      loaded_at: now,
      requests: 9,
      success_requests: 9,
      error_requests: 0,
      total_tokens: 12000,
      total_cost: 5.5,
    }
    env.auto_stop = {
      state: 'pending',
      reason: 'account_suspended',
      detected_at: now,
      due_at: '2026-11-29T12:58:00Z',
      remaining_sec: 3480,
      stopped_at: null,
      cancelled_at: null,
      attempts: 0,
      last_error: null,
    }
    const mapped = geminiSlot(env)
    expect(mapped.slot_code).toBe('g-03')
    expect(mapped.slot_seq).toBe(3)
    expect(mapped.email).toBe('top@gmail.com')
    expect(mapped.lifetime_usage).toEqual({
      cost: 5.5,
      tokens: 12000,
      requests: 9,
    })
    expect(mapped.credential_lifecycle?.lifecycle_id).toBe('lc-g3')
    expect(mapped.auto_stop).toEqual(env.auto_stop)
    expect(mapped.main_pool).toBe('google')
    expect(mapped.weight).toBe(10)
    expect(mapped.availability_state).toBe('available')
    expect(mapped.restricted).toBe(false)

    const weightedExhausted = geminiSlot({
      ...env,
      weight: 25,
      quota_status: {
        ...env.quota_status!,
        state: 'exhausted',
      },
    })
    expect(weightedExhausted.weight).toBe(25)
    expect(weightedExhausted.availability_state).toBe('available')
    expect(weightedExhausted.restricted).toBe(true)
    expect(weightedExhausted.schedule_state).toBe('on')
    expect(weightedExhausted.restrict_reasons).toContain('quota_gate_reached')
  })
})
