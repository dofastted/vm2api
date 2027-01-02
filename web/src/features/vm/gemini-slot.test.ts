import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import {
  geminiAccountStatus,
  geminiInferenceErrorLabel,
  geminiUnschedulableLabel,
} from '@/lib/gemini-account-status'
import {
  candidate,
  evidence,
  slot,
  type Environment,
} from '@/lib/gemini-test-fixtures'
import { vmScopePills } from '@/lib/health-verdict'
import {
  accountStatus,
  credentialStatus,
  fleetCounts,
  poolStatus,
  vmCredDead,
} from '@/lib/vm-status'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import { GeminiRowDetailQuota } from './gemini-account-quota'
import {
  buildProxyMap,
  geminiQuotaWindows,
  geminiSlot,
  geminiSlotExpiryEpoch,
  hasGeminiPendingExpiry,
} from './gemini-slot'

const now = '2026-11-29T12:00:00Z'
const future = '2026-11-30T12:00:00Z'
const past = '2026-11-29T11:59:00Z'

function environment(): GeminiEnvironment {
  return {
    id: 'gemini-quota',
    availability_state: 'available',
    account_health: { status: 'available' },
    schedulable: true,
    schedule_state: 'on',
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

  it('hides stale model percentages in quick view even before reset', () => {
    const env = environment()
    env.quota_status!.state = 'available'
    env.account!.quotas = [
      { model: env.models[0], remaining_fraction: 0.35, reset_at: future },
    ]
    const render = () =>
      renderToStaticMarkup(
        createElement(GeminiRowDetailQuota, {
          vm: geminiSlot(env),
          now: Date.now(),
        })
      )
    expect(render()).toContain('35%')

    env.quota_status!.snapshot_state = 'stale'
    const stale = render()
    expect(stale).not.toContain('35%')
    expect(stale).not.toContain('role="meter"')
    expect(stale).toContain('额度快照已过期，待刷新')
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
    expect(weightedExhausted.restricted).toBe(false)
    expect(weightedExhausted.schedule_state).toBe('on')
    expect(weightedExhausted.restrict_reasons).not.toContain(
      'quota_gate_reached'
    )
  })

  it('preserves protobuf zero-epoch reset_at as open window and keeps G-04 Gemini weekly isolated from depleted 3p-weekly', () => {
    const env = environment()
    const gemini5hReset = '2026-11-29T17:00:00Z'
    const geminiWeeklyReset = '2026-12-04T06:00:00Z'
    const thirdPartyWeeklyReset = '2026-12-02T13:00:00Z'
    env.account!.quota_groups = [
      {
        name: 'Gemini Models',
        windows: [
          {
            id: 'gemini-5h',
            period: '5h',
            remaining_fraction: 1,
            reset_at: '1970-01-01T00:00:00Z',
          },
          {
            id: 'gemini-weekly',
            period: 'weekly',
            remaining_fraction: 0.592,
            reset_at: geminiWeeklyReset,
          },
        ],
      },
      {
        name: 'Claude and GPT models',
        windows: [
          {
            id: '3p-5h',
            period: '5h',
            remaining_fraction: 1,
            reset_at: '1970-01-01T00:00:00Z',
          },
          {
            id: '3p-weekly',
            period: 'weekly',
            remaining_fraction: 0,
            reset_at: thirdPartyWeeklyReset,
          },
        ],
      },
    ]
    const windows = geminiQuotaWindows(env)
    expect(windows.fiveHour).toEqual({ utilization: 0, resetAt: null })
    expect(windows.weekly.utilization).toBeCloseTo(0.408)
    expect(windows.weekly.resetAt).toBe(geminiWeeklyReset)

    env.account!.quota_groups[0].windows[0].reset_at = gemini5hReset
    const mapped = geminiSlot(env)
    expect(mapped.utilization_5h).toBe(0)
    expect(mapped.reset_5h).toBe(gemini5hReset)
    expect(mapped.utilization_7d).toBeCloseTo(0.408)
    expect(mapped.reset_7d).toBe(geminiWeeklyReset)
  })

  it('maps usage.requests onto Vm.requests for custom Gemini env IDs', () => {
    const env = environment()
    env.id = 'celly131417'
    env.usage = {
      today_cost: 4.2,
      today_requests: 320,
      today_tokens: 100_000,
      today_input_tokens: 70_000,
      today_output_tokens: 30_000,
      today_cache_read_tokens: 0,
      today_cache_creation_tokens: 0,
      cache_hit_rate: null,
      window_5h_cost: 1.1,
      window_5h_requests: 85,
      window_5h_tokens: 25_000,
      window_7d_cost: 15.8,
      window_7d_requests: 1600,
      window_7d_success: 1580,
      window_7d_errors: 20,
      window_7d_tokens: 500_000,
      requests: 1600,
      total_cost: 15.8,
      total_tokens: 500_000,
      health_24h: null,
    }
    const mapped = geminiSlot(env)
    expect(mapped.requests).toBe(1600)
    expect(mapped.today_requests).toBe(320)
    expect(mapped.window_7d_requests).toBe(1600)
    expect(mapped.total_cost).toBe(15.8)
  })

  it('projects configured OAuth and API Key concurrency with live Rust inflight onto seats_used/seats_max', () => {
    const oauthEnv = environment()
    oauthEnv.auth_method = 'oauth'
    oauthEnv.max_concurrency = 20
    oauthEnv.effective_max_concurrency = 20
    oauthEnv.inflight = 1
    const oauthSlot = geminiSlot(oauthEnv)
    expect(oauthSlot.seats_used).toBe(1)
    expect(oauthSlot.seats_max).toBe(20)
    expect(oauthSlot.inflight).toBe(1)

    const apiKeyEnv = environment()
    apiKeyEnv.auth_method = 'api_key'
    apiKeyEnv.max_concurrency = 12
    apiKeyEnv.effective_max_concurrency = 12
    apiKeyEnv.inflight = 3
    const apiKeySlot = geminiSlot(apiKeyEnv)
    expect(apiKeySlot.seats_used).toBe(3)
    expect(apiKeySlot.seats_max).toBe(12)
    expect(apiKeySlot.inflight).toBe(3)
  })

  it('projects live queue_depth, rpm, active_sessions, health, and auto schedule_level onto Vm', () => {
    const env = environment()
    env.queue_depth = 2
    env.rpm = 18
    env.active_sessions = 4
    env.schedule_level = 6
    env.schedule_level_mode = 'auto'
    env.health_mode = 'enforce'
    env.model_cooldowns = [
      {
        model_scope: 'model:gemini-3-pro',
        reason: 'rate_limit_429',
        cooldown_until_ms: Date.parse(future),
        cooldown_left_ms: 60_000,
      },
    ]
    const mapped = geminiSlot(env)
    expect(mapped.queue_depth).toBe(2)
    expect(mapped.rpm).toBe(18)
    expect(mapped.session_active).toBe(4)
    expect(mapped.schedule_level).toBe(6)
    expect(mapped.schedule_level_mode).toBe('auto')
    expect(mapped.health_mode).toBe('enforce')
    expect(mapped.model_cooldowns).toHaveLength(1)
  })

  it('shows a model quota reset in local time and removes it at expiry', () => {
    const env = environment()
    env.model_cooldowns = [
      {
        model_scope: 'gemini-nano-banana-3',
        reason: 'quota_exhausted',
        cooldown_until_ms: Date.parse(future),
        cooldown_left_ms: Date.parse(future) - Date.parse(now),
      },
    ]
    const vm = geminiSlot(env)
    const [pill] = vmScopePills(vm, Date.parse(now))
    expect(pill?.detail).toContain('gemini-nano-banana-3')
    expect(pill?.detail).toContain(new Date(future).toLocaleString())
    expect(vmScopePills(vm, Date.parse(future))).toEqual([])
  })

  it('resolves proxies via pre-built Map in O(1) with the same fallback behavior as array lookup', () => {
    const env = environment()
    env.proxy_id = 'px-42'
    const proxyList = Array.from({ length: 100 }, (_, i) => ({
      id: `px-${i + 1}`,
      host: `10.0.0.${i + 1}`,
      status: 'ok',
    }))
    const proxyMap = buildProxyMap(proxyList)
    const viaMap = geminiSlot(env, undefined, proxyMap)
    const viaArray = geminiSlot(env, undefined, proxyList)
    expect(viaMap.proxy).toBe(proxyList[41])
    expect(viaMap.proxy).toEqual(viaArray.proxy)

    const missingEnv = { ...env, proxy_id: 'px-missing' }
    expect(geminiSlot(missingEnv, undefined, proxyMap).proxy).toEqual({
      id: 'px-missing',
    })
  })

  it('tracks restriction.until and quota reset_at expiry boundaries via geminiSlotExpiryEpoch', () => {
    const baseNow = Date.parse('2030-01-01T00:00:00Z')
    const env = environment()
    env.restriction = {
      reason: 'rate_limited_429',
      text: '429 冷却中',
      until: baseNow + 60_000,
    }
    env.account = {
      state: 'ok',
      checked_at: '2030-01-01T00:00:00Z',
      email: 'g@example.test',
      project_id: 'p1',
      region: 'us',
      plan: 'Pro',
      expires_at: null,
      quotas: [],
      quota_groups: [
        {
          name: 'Gemini',
          windows: [
            {
              id: 'gemini-5h',
              period: '5h',
              remaining_fraction: 0.2,
              reset_at: '2030-01-01T00:05:00Z',
            },
          ],
        },
      ],
      credits: [],
    }
    expect(hasGeminiPendingExpiry([env])).toBe(true)
    expect(hasGeminiPendingExpiry([environment()])).toBe(false)

    const e0 = geminiSlotExpiryEpoch(env, baseNow)
    const e1 = geminiSlotExpiryEpoch(env, baseNow + 30_000)
    expect(e1).toBe(e0)
    expect(
      geminiSlot(env, undefined, undefined, baseNow).restriction_until
    ).toBe(baseNow + 60_000)

    const afterRestriction = baseNow + 60_001
    const e2 = geminiSlotExpiryEpoch(env, afterRestriction)
    expect(e2).not.toBe(e0)
    expect(
      geminiSlot(env, undefined, undefined, afterRestriction).restriction_until
    ).toBe(baseNow + 60_000)

    const afterReset = Date.parse('2030-01-01T00:05:01Z')
    const e3 = geminiSlotExpiryEpoch(env, afterReset)
    expect(e3).not.toBe(e2)
    expect(
      geminiSlot(env, undefined, undefined, afterReset).utilization_5h
    ).toBeNull()
  })

  it('does not synthesize 5h/7d utilization from tab_* autocomplete quotas on Workspace Business plans', () => {
    const env = environment()
    env.account!.plan = 'Gemini Teams Premium'
    env.account!.plan_id = 'ws-gemini-teams-premium-tier'
    env.account!.quota_groups = []
    env.account!.quotas = [
      {
        model: 'tab_flash_lite_preview',
        remaining_fraction: 1,
        reset_at: null,
      },
      {
        model: 'tab_jump_flash_lite_preview',
        remaining_fraction: 1,
        reset_at: null,
      },
    ]
    env.quota_status = {
      state: 'unprobeable',
      probe_supported: false,
      model_count: 2,
      exhausted_models: [],
      unknown_count: 0,
      reset_at: null,
      checked_at: '2026-12-20T05:55:35Z',
      snapshot_state: 'fresh',
    }
    const vm = geminiSlot(
      env,
      undefined,
      undefined,
      Date.parse('2026-12-20T06:00:00Z')
    )
    expect(vm.availability_state).toBe('available')
    expect(vm.restricted).toBe(false)
    expect(vm.utilization_5h).toBeNull()
    expect(vm.utilization_7d).toBeNull()
  })
})

describe('Gemini account presentation', () => {
  it('projects model health independently of the runtime and operator switch', () => {
    const environment = {
      ...candidate,
      availability_state: 'unavailable' as const,
      schedulable: false,
      schedule_state: 'unschedulable' as const,
      runtime_ready: true,
    }
    for (const [status, text] of [
      ['initializing', '初始化中'],
      ['restricted', '受限'],
      ['reauth_required', '需重新登录'],
    ] as const) {
      const vm = geminiSlot({ ...environment, account_health: { status } })
      expect(vm.schedulable).toBe(false)
      expect(vm.status).toBe('running')
      expect(poolStatus(vm).text).toBe(text)
    }
    expect(
      geminiAccountStatus({ ...environment, operator_disabled: true }).tone.text
    ).toBe('调度关')
    expect(
      geminiInferenceErrorLabel('gemini_inference_failed', 'PERMISSION_DENIED')
    ).not.toContain('地区')
  })

  it('does not mistake a failed host request for an invalidated credential', () => {
    const failed = slot({
      ...candidate,
      last_inference: evidence('failed', 'gemini_api_key_invalid'),
    })
    expect(credentialStatus(failed)).toMatchObject({
      cls: 'none',
      text: '已完成官方 Google 授权',
    })
    expect(accountStatus(failed)).toMatchObject({
      cls: 'ok',
      text: '可用',
    })
    expect(vmCredDead(failed)).toBe(false)
    expect(
      vmCredDead(
        slot({ ...candidate, account_health: { status: 'reauth_required' } })
      )
    ).toBe(true)
    expect(geminiInferenceErrorLabel('gemini_location_unsupported')).toBe(
      'Google 403：地区不受支持或账号受限'
    )
    expect(
      geminiInferenceErrorLabel('gemini_account_verification_required')
    ).toBe('Google 账号需完成身份验证')
    expect(geminiInferenceErrorLabel('gemini_account_ineligible')).toBe(
      'Google 账号不符合资格或可能已停用'
    )
    expect(geminiInferenceErrorLabel('license_required')).toBe(
      '未绑定 CRAGGemini 订阅授权名额'
    )
    expect(geminiInferenceErrorLabel('gemini_native_worker_unavailable')).toBe(
      'CRAGGemini 常驻内核未就绪'
    )
    expect(geminiInferenceErrorLabel('gemini_authorization_unavailable')).toBe(
      'Google 授权服务暂不可用'
    )
    expect(geminiInferenceErrorLabel('gemini_native_tty_unavailable')).toBe(
      '宿主机虚拟终端资源不足'
    )
    expect(geminiInferenceErrorLabel('gemini_native_bridge_timeout')).toBe(
      'CRAGGemini 通道握手超时'
    )
    expect(geminiInferenceErrorLabel('gemini_inference_start_failed')).toBe(
      '本地运行进程启动失败'
    )
    expect(geminiInferenceErrorLabel('gemini_host_unavailable')).toBe(
      'Gemini 宿主服务暂不可用'
    )
    expect(geminiInferenceErrorLabel('gemini_host_protocol_error')).toBe(
      'Gemini 宿主服务协议不兼容'
    )
    expect(geminiInferenceErrorLabel('gemini_terminal_unavailable')).toBe(
      '宿主机终端服务不可用'
    )
    expect(geminiInferenceErrorLabel('gemini_host_socket_missing')).toBe(
      '找不到 Gemini 控制 socket'
    )
    expect(geminiUnschedulableLabel('env_not_ready')).toBe(
      '宿主环境未就绪 · 已暂停调度'
    )
    expect(geminiUnschedulableLabel('quota_restricted')).toBe(
      '配额受限 · 已暂停调度'
    )
    expect(geminiUnschedulableLabel('client_unsupported')).toBe(
      '客户端版本不受支持 · 已暂停调度'
    )
    expect(geminiUnschedulableLabel('error')).toBe('账号检查失败 · 已暂停调度')
    expect(geminiUnschedulableLabel('partial')).toBe(
      '账号信息不完整 · 已暂停调度'
    )
    expect(geminiInferenceErrorLabel('gemini_inference_failed')).toBe(
      '上游请求失败'
    )
    expect(geminiInferenceErrorLabel('gemini_upstream_unavailable')).toBe(
      'Google 上游暂时不可用（503）'
    )
    expect(geminiInferenceErrorLabel('gemini_pool_overloaded')).toBe(
      'Google 号池暂无可用账号（429）'
    )
    expect(geminiInferenceErrorLabel('raw upstream failure or secret')).toBe(
      '未知原因'
    )
    expect(geminiInferenceErrorLabel(null)).toBe('未知原因')

    const parked502 = geminiSlot({
      ...candidate,
      unschedulable: {
        reason: 'upstream_502',
        detail: '502 bad gateway',
        at: '2026-11-26T12:00:00Z',
        upstream_status: 502,
      },
    })
    expect(parked502.schedule_state).toBe('on')
    expect(parked502.unschedulable_reason).toBeUndefined()
  })
})

describe('Gemini quota and business completion evidence', () => {
  const success = () => ({
    model: 'gemini-4-neon-high',
    source: 'business' as const,
    finished_at: new Date(Date.now() - 1000).toISOString(),
    expires_at: new Date(Date.now() + 60000).toISOString(),
    valid: true,
  })
  const quota = (state: 'available' | 'partial' | 'exhausted' | 'unknown') => ({
    state,
    model_count: 2,
    exhausted_models: state === 'partial' ? ['gemini-4-neon-high'] : [],
    unknown_count: 0,
    reset_at: null,
    checked_at: null,
  })
  it('only the model test releases a restriction, including after business success', () => {
    const env: Environment = {
      ...candidate,
      last_business_success: success(),
      account_health: {
        status: 'restricted',
        reason: 'HTTP_429',
        next_probe_at_ms: 1,
      },
      schedulable: false,
      availability_state: 'unavailable',
      restricted: true,
      schedule_state: 'unschedulable',
    }
    expect(geminiAccountStatus(env).tone.text).toBe('受限')
    expect(geminiSlot(env).schedulable).toBe(false)
  })
  it('preserves missing request count as unknown and projects exhausted quota as available + restricted', () => {
    expect(
      geminiSlot({ ...candidate, max_concurrency: 10 }).seats_used
    ).toBeNull()
    expect(
      geminiSlot({
        ...candidate,
        max_concurrency: 10,
        inflight: 0,
        active_slots: 7,
      }).seats_used
    ).toBe(0)
    expect(
      geminiSlot({
        ...candidate,
        max_concurrency: 10,
        inflight: 4,
        active_slots: 0,
      }).seats_used
    ).toBe(4)
    expect(
      geminiSlot({
        ...candidate,
        max_concurrency: 10,
        inflight: -1,
        active_slots: -2,
      }).seats_used
    ).toBeNull()
    const vm = geminiSlot({ ...candidate, quota_status: quota('exhausted') })
    expect(vm.main_pool).toBe('google')
    expect(vm.availability_state).toBe('available')
    expect(vm.restricted).toBe(false)
    expect(vm.schedule_state).toBe('on')
    expect(fleetCounts([vm])).toEqual({ all: 1, available: 1, unavailable: 0 })
  })
})
