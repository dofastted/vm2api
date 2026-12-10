import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { authorizePanelRoute } from '../../src/lib/admin/panel-acl.mjs'
import { publicRoutingConfig } from '../../src/lib/admin/notify.mjs'
import { buildRouting, validatePersonaRoutingPatch } from '../../src/lib/admin/panel-api.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { createRoutingRuntime } from '../../src/lib/admin/routing-runtime.mjs'
import {
  DEFAULT_GEMINI_ROUTING,
  isGeminiProtocolAllowed,
  mergeGeminiRouting,
  normalizeGeminiRouting,
  validateGeminiRoutingPatch,
} from '../../src/lib/gemini/routing-config.mjs'
import { createGeminiPanelHandler, createGeminiPublicHandler } from '../../src/lib/gemini/routes.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'
import {
  CRAGGEMINI_SYSTEM_PLACEMENTS,
  normalizeCragGeminiSystemPlacement,
  resolveCragGeminiPromptPolicy,
  validateCragGeminiInboundSystemConfig,
} from '../../src/lib/gemini/system-prompt.mjs'
import { createGeminiUsageProbeMonitor, isGeminiUsageProbeTarget } from '../../src/lib/gemini/usage-probe-monitor.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'

test('routing-config defaults, validation, merge, and protocol gating', () => {
  const def = normalizeGeminiRouting({})
  assert.equal(def.enabled, true)
  assert.equal(def.pool.strategy, 'balanced')
  assert.equal(def.pool.accounts_per_daemon, 50)
  assert.equal(def.pool.daemon_fault_isolation, true)
  assert.equal(def.pool.max_concurrency_per_account, 20)
  assert.equal(def.pool.max_sessions_per_account, 20)
  assert.equal(def.pool.eligibility_probe_interval_secs, 180)
  assert.equal(def.pool.session_idle_ttl_secs, 1800)
  assert.equal(def.pool.timeout_ms, 0)
  assert.equal(def.pool.idle_timeout_ms, 180_000)
  assert.equal(def.pool.mcp_tool_timeout_ms, 1_800_000)
  assert.equal(def.sticky.ttl_seconds, 1800)
  assert.equal(def.shm.require_shm, true)
  assert.equal(def.shm.request_mb, 16)
  assert.equal(def.shm.response_mb, 16)
  assert.equal(def.failover.unschedulable_on_502, false)

  assert.throws(() => validateGeminiRoutingPatch({ gemini: { pool: { max_sessions_per_account: 0 } } }), {
    code: 'invalid_gemini_pool',
  })
  assert.doesNotThrow(() => validateGeminiRoutingPatch({ gemini: { pool: { max_sessions_per_account: 256 } } }))
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { pool: { max_sessions_per_account: 257 } } }), {
    code: 'invalid_gemini_pool',
  })
  assert.equal(normalizeGeminiRouting({ pool: { max_sessions_per_account: 300 } }).pool.max_sessions_per_account, 256)
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { pool: { eligibility_probe_interval_secs: 10 } } }), {
    code: 'invalid_gemini_pool',
  })

  assert.throws(() => validateGeminiRoutingPatch({ gemini: { pool: { strategy: 'random' } } }), {
    code: 'invalid_gemini_pool',
  })
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { pool: { accounts_per_daemon: 0 } } }), {
    code: 'invalid_gemini_pool',
  })
  assert.throws(
    () =>
      validateGeminiRoutingPatch({
        gemini: { pool: { max_concurrency_per_account: 2, min_warm_slots: 4 } },
      }),
    { code: 'invalid_gemini_pool' },
  )
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { shm: { request_mb: 128 } } }), {
    code: 'invalid_gemini_shm',
  })

  const merged = mergeGeminiRouting(DEFAULT_GEMINI_ROUTING, {
    pool: { strategy: 'fill', accounts_per_daemon: 25, max_concurrency_per_account: 4 },
    sticky: { enabled: false },
    protocols: { 'openai.chat': { mode: 'convert', enabled: false } },
  })
  assert.equal(merged.pool.strategy, 'fill')
  assert.equal(merged.pool.accounts_per_daemon, 25)
  assert.equal(merged.pool.max_concurrency_per_account, 4)
  assert.equal(merged.sticky.enabled, false)
  assert.equal(isGeminiProtocolAllowed('openai.chat', merged).ok, false)
  assert.equal(isGeminiProtocolAllowed('google.gemini', merged).ok, true)

  const disabled = mergeGeminiRouting(merged, { enabled: false })
  const disabledCheck = isGeminiProtocolAllowed('google.gemini', disabled)
  assert.equal(disabledCheck.ok, false)
  assert.equal(disabledCheck.code, 'gemini_disabled')
  assert.equal(disabledCheck.status, 403)

  // Default routing.json ships aligned 180s idle / unlimited (0) turn timeout / 3600s session idle TTL.
  const shippedRouting = JSON.parse(fs.readFileSync(new URL('../../src/config/routing.json', import.meta.url), 'utf8'))
  assert.equal(shippedRouting.gemini.pool.idle_timeout_ms, 180_000)
  assert.equal(shippedRouting.gemini.pool.timeout_ms, 0)
  assert.equal(shippedRouting.gemini.pool.session_idle_ttl_secs, 3600)
  assert.equal(shippedRouting.gemini.pool.mcp_tool_timeout_ms, 1_800_000)

  // Persisted legacy 15s idle_timeout_ms (and paired 120s timeout_ms) lift to SSOT defaults,
  // while explicit non-legacy values remain untouched.
  const liftedPair = normalizeGeminiRouting({ pool: { timeout_ms: 120_000, idle_timeout_ms: 15_000 } })
  assert.equal(liftedPair.pool.idle_timeout_ms, 180_000)
  assert.equal(liftedPair.pool.timeout_ms, 0)

  // Long-task (>10m) bounds: timeout_ms=0 or 100..=3_600_000, mcp_tool_timeout_ms 100..=3_600_000
  assert.doesNotThrow(() =>
    validateGeminiRoutingPatch({
      gemini: {
        pool: {
          timeout_ms: 0,
          first_byte_timeout_ms: 900_000,
          idle_timeout_ms: 1_200_000,
          mcp_tool_timeout_ms: 3_600_000,
        },
      },
    }),
  )
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { pool: { timeout_ms: 3_600_001 } } }), {
    code: 'invalid_gemini_pool',
  })
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { pool: { mcp_tool_timeout_ms: 3_600_001 } } }), {
    code: 'invalid_gemini_pool',
  })

  const liftedIdleOnly = normalizeGeminiRouting({ pool: { timeout_ms: 240_000, idle_timeout_ms: 15_000 } })
  assert.equal(liftedIdleOnly.pool.idle_timeout_ms, 180_000)
  assert.equal(liftedIdleOnly.pool.timeout_ms, 240_000)

  const explicitCustom = normalizeGeminiRouting({ pool: { timeout_ms: 120_000, idle_timeout_ms: 60_000 } })
  assert.equal(explicitCustom.pool.idle_timeout_ms, 60_000)
  assert.equal(explicitCustom.pool.timeout_ms, 120_000)

  const explicitLarge = normalizeGeminiRouting({ pool: { idle_timeout_ms: 300_000 } })
  assert.equal(explicitLarge.pool.idle_timeout_ms, 300_000)

  // usage_probe SSOT defaults, validation, clamping, and shipped routing.json alignment
  assert.equal(def.pool.usage_probe_interval_secs, 60)
  assert.equal(def.pool.usage_probe_concurrency, 2)
  assert.equal(def.pool.usage_probe_timeout_ms, 20_000)
  assert.deepEqual(def.pool.usage_probe_account_ids, [])
  assert.equal(shippedRouting.gemini.pool.usage_probe_interval_secs, 60)
  assert.equal(shippedRouting.gemini.pool.usage_probe_concurrency, 2)
  assert.equal(shippedRouting.gemini.pool.usage_probe_timeout_ms, 20_000)
  assert.deepEqual(shippedRouting.gemini.pool.usage_probe_account_ids, [])

  assert.doesNotThrow(() =>
    validateGeminiRoutingPatch({
      gemini: {
        pool: {
          usage_probe_interval_secs: 0,
          usage_probe_concurrency: 4,
          usage_probe_timeout_ms: 15_000,
          usage_probe_account_ids: ['gem-1', 'gem-2'],
        },
      },
    }),
  )
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { pool: { usage_probe_interval_secs: 10 } } }), {
    code: 'invalid_gemini_pool',
  })
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { pool: { usage_probe_interval_secs: 3601 } } }), {
    code: 'invalid_gemini_pool',
  })
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { pool: { usage_probe_concurrency: 0 } } }), {
    code: 'invalid_gemini_pool',
  })
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { pool: { usage_probe_timeout_ms: 1_000 } } }), {
    code: 'invalid_gemini_pool',
  })
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { pool: { usage_probe_account_ids: [''] } } }), {
    code: 'invalid_gemini_pool',
  })
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { pool: { usage_probe_account_ids: 'gem-1' } } }), {
    code: 'invalid_gemini_pool',
  })

  const clampedUsage = normalizeGeminiRouting({
    pool: {
      usage_probe_interval_secs: 5,
      usage_probe_concurrency: 99,
      usage_probe_timeout_ms: 1_000,
      usage_probe_account_ids: [' gem-a ', 'gem-b', 'gem-a', '', 123],
    },
  })
  assert.equal(clampedUsage.pool.usage_probe_interval_secs, 15)
  assert.equal(clampedUsage.pool.usage_probe_concurrency, 8)
  assert.equal(clampedUsage.pool.usage_probe_timeout_ms, 5_000)
  assert.deepEqual(clampedUsage.pool.usage_probe_account_ids, ['gem-a', 'gem-b'])

  const disabledUsage = normalizeGeminiRouting({ pool: { usage_probe_interval_secs: 0 } })
  assert.equal(disabledUsage.pool.usage_probe_interval_secs, 0)
})

test('Gemini routing drops legacy account cooldown on load and merge', () => {
  const saved = { failover: { account_cooldown_ms: 300_000, quota_cooldown_ms: 120_000 } }
  const normalized = normalizeGeminiRouting(saved)
  assert.equal(Object.hasOwn(normalized.failover, 'account_cooldown_ms'), false)
  assert.equal(normalized.failover.quota_cooldown_ms, 120_000)

  const merged = mergeGeminiRouting(saved, { failover: { account_cooldown_ms: 600_000 } })
  assert.deepEqual(merged.failover, normalized.failover)
})

test('Gemini routing validation ignores legacy account cooldown even outside its old range', () => {
  assert.doesNotThrow(() => validateGeminiRoutingPatch({ gemini: { failover: { account_cooldown_ms: 0 } } }))
})

test('Gemini routing validation still enforces the quota cooldown range', () => {
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { failover: { quota_cooldown_ms: 4_999 } } }), {
    code: 'invalid_gemini_failover',
    message: /gemini\.failover\.quota_cooldown_ms/,
  })
  assert.doesNotThrow(() => validateGeminiRoutingPatch({ gemini: { failover: { quota_cooldown_ms: 60_000 } } }))
})

test('Gemini scheduler honors balanced, fill, round_robin, sticky TTL, and gateway_policy', async () => {
  const envs = [
    {
      id: 'gemini-a',
      name: 'A',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      models_discovered: true,
      max_concurrency: 4,
      capabilities: ['streaming'],
      models: ['gemini-4-neon-high'],
    },
    {
      id: 'gemini-b',
      name: 'B',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      models_discovered: true,
      max_concurrency: 4,
      capabilities: ['streaming'],
      models: ['gemini-4-neon-high'],
    },
    {
      id: 'gemini-c',
      name: 'C',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      models_discovered: true,
      max_concurrency: 4,
      capabilities: ['streaming'],
      models: ['gemini-4-neon-high'],
    },
  ]

  let routing = {
    gemini: mergeGeminiRouting(DEFAULT_GEMINI_ROUTING, {
      pool: {
        strategy: 'balanced',
        queue_timeout_ms: 8_000,
        first_byte_timeout_ms: 45_000,
        idle_timeout_ms: 22_000,
      },
      sticky: { enabled: true, ttl_seconds: 600 },
    }),
  }

  const dispatched = []
  let holdRelease = null
  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime({ getRoutingConfig: () => routing, maxConcurrency: 4 }),
    resolveProxy: () => 'socks5h://u:p@192.0.2.11:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload?.id) || null
      return {}
    },
    callHostStream: async (_op, payload) => {
      dispatched.push(payload)
      const wait = holdRelease
      holdRelease = null
      return {
        statusCode: 200,
        headers: { 'content-type': 'text/event-stream' },
        async *[Symbol.asyncIterator]() {
          if (wait) await wait
          yield Buffer.from('data: {"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}\n\n')
        },
        destroy() {},
      }
    },
    getRoutingConfig: () => routing,
  })

  // Hold 1 in-flight request on gemini-a, then balanced picks an idle account (gemini-b).
  let releaseHold
  holdRelease = new Promise((resolve) => {
    releaseHold = resolve
  })
  const heldPromise = scheduler.complete({ model: 'gemini-4-neon-high', prompt: 'hold' })
  await new Promise((r) => setTimeout(r, 15))
  const rBalanced = await scheduler.complete({
    model: 'gemini-4-neon-high',
    prompt: 'hi',
    stickyKey: 'conv-42',
  })
  assert.notEqual(rBalanced.account_id, 'gemini-a')
  assert.equal(dispatched[0].gateway_policy.queue_wait_ms, 8_000)
  assert.equal(dispatched[0].gateway_policy.first_byte_timeout_ms, 45_000)
  assert.equal(dispatched[0].gateway_policy.stream_idle_timeout_ms, 22_000)

  // Fill: while gemini-a still has 1 active slot (<4), fill concentrates onto gemini-a.
  routing = {
    gemini: mergeGeminiRouting(routing.gemini, { pool: { strategy: 'fill' } }),
  }
  const rFill = await scheduler.complete({ model: 'gemini-4-neon-high', prompt: 'fill-hit' })
  assert.equal(rFill.account_id, 'gemini-a')

  // Sticky still keeps conv-42 on its pinned account even under fill.
  const rSticky = await scheduler.complete({
    model: 'gemini-4-neon-high',
    prompt: 'follow-up',
    stickyKey: 'conv-42',
  })
  assert.equal(rSticky.account_id, rBalanced.account_id)
  releaseHold()
  await heldPromise

  // Round-robin cycles through all 3 candidates when sticky is disabled.
  routing = {
    gemini: mergeGeminiRouting(routing.gemini, {
      pool: { strategy: 'round_robin' },
      sticky: { enabled: false },
    }),
  }
  const rrPicks = new Set()
  for (let i = 0; i < 3; i++) {
    const res = await scheduler.complete({ model: 'gemini-4-neon-high', prompt: `rr-${i}` })
    rrPicks.add(res.account_id)
  }
  assert.equal(rrPicks.size, 3)
})

test('Gemini panel daemon-status, daemon-action, and public protocol gating', async () => {
  assert.equal(authorizePanelRoute('GET', '/api/panel/gemini/daemon-status', 'user').ok, false)
  assert.equal(authorizePanelRoute('GET', '/api/panel/gemini/daemon-status', 'admin').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/gemini/daemon-action', 'super').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/gemini/daemon-action', 'admin').ok, true)

  const calls = []
  const panel = createGeminiPanelHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async (req) => req.body,
    proxyPool: () => ({ snapshot: () => ({ proxies: [] }) }),
    callHost: async (op, payload) => {
      calls.push([op, payload])
      if (op === 'daemon-status') {
        return { mode: 'sharded', accounts_per_daemon: 50, shards: [] }
      }
      return { ok: true, action: payload.action }
    },
  })
  const res = { setHeader() {} }
  const statusRes = await panel({ method: 'GET' }, res, '/api/panel/gemini/daemon-status')
  assert.equal(statusRes.status, 200)
  assert.equal(statusRes.body.data.available, true)
  assert.equal(statusRes.body.data.accounts_per_daemon, 50)

  const badAction = await panel(
    { method: 'POST', body: { action: 'drop_all' } },
    res,
    '/api/panel/gemini/daemon-action',
  )
  assert.equal(badAction.status, 400)

  const goodAction = await panel(
    { method: 'POST', body: { action: 'rebalance' } },
    res,
    '/api/panel/gemini/daemon-action',
  )
  assert.equal(goodAction.status, 200)
  assert.equal(goodAction.body.data.ok, true)

  // Public route protocol gate
  let routing = {
    gemini: mergeGeminiRouting(DEFAULT_GEMINI_ROUTING, {
      protocols: { 'google.gemini.session': { mode: 'native', enabled: false } },
    }),
  }
  const pub = createGeminiPublicHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async () => ({ model: 'gemini-3-pro', input: 'hello' }),
    scheduler: {
      catalog: async () => ({ models: [{ id: 'gemini-3-pro' }] }),
      complete: async () => assert.fail('disabled protocol must not dispatch'),
    },
    getRoutingConfig: () => routing,
  })
  const blocked = await pub(
    {
      method: 'POST',
      url: '/v1/gemini/sessions/turn-1',
      apiKeyKind: 'managed',
      apiKeyRecord: { group_type: 'gemini' },
      headers: {},
      once() {},
    },
    { setHeader() {}, once() {} },
  )
  assert.equal(blocked.status, 403)
  assert.equal(blocked.body.error.code, 'gemini_protocol_disabled')
})

test('Gemini host sharded daemon policy, capacity=50 sharding, and fault isolation', { timeout: 15_000 }, () => {
  execFileSync('python3', ['-B', fileURLToPath(new URL('./gemini-host-shards.py', import.meta.url))], {
    stdio: 'pipe',
    timeout: 12_000,
  })
})

test('Gemini usage-probe monitor: dynamic schedule, whitelist, single-flight, concurrency, and backoff', async () => {
  let now = 1_700_000_000_000
  const timers = []
  let nextTimerId = 1
  const fakeSetTimeout = (fn, ms) => {
    const entry = { id: nextTimerId++, fn, ms, cleared: false }
    timers.push(entry)
    return entry
  }
  const fakeClearTimeout = (entry) => {
    if (entry) entry.cleared = true
  }

  let policy = normalizeGeminiRouting({
    pool: {
      usage_probe_interval_secs: 60,
      usage_probe_concurrency: 2,
      usage_probe_timeout_ms: 10_000,
      usage_probe_account_ids: [],
    },
  })

  const envs = [
    { id: 'gem-1', auth_method: 'oauth', auth_state: 'authorized', proxy_id: 'px-1' },
    { id: 'gem-2', auth_method: 'oauth', auth_state: 'authorized', proxy_id: 'px-1' },
    { id: 'gem-3', auth_method: 'oauth', auth_state: 'authorized', proxy_id: 'px-1' },
    { id: 'gem-apikey', auth_method: 'api_key', auth_state: 'authorized', proxy_id: 'px-1' },
    { id: 'gem-unauth', auth_method: 'oauth', auth_state: 'reauth_required', proxy_id: 'px-1' },
    { id: 'gem-noproxy', auth_method: 'oauth', auth_state: 'authorized', proxy_id: '' },
  ]

  assert.equal(isGeminiUsageProbeTarget(envs[0]), true)
  assert.equal(isGeminiUsageProbeTarget(envs[3]), false)
  assert.equal(isGeminiUsageProbeTarget(envs[4]), false)
  assert.equal(isGeminiUsageProbeTarget(envs[5]), false)
  assert.equal(isGeminiUsageProbeTarget(envs[1], { accountIds: ['gem-1'] }), false)
  assert.equal(isGeminiUsageProbeTarget(envs[0], { accountIds: ['gem-1'] }), true)

  let active = 0
  let peakActive = 0
  const calls = []
  let failSet = new Set()
  const releases = new Map()

  const monitor = createGeminiUsageProbeMonitor({
    getPolicy: () => policy,
    listEnvironments: async () => envs,
    now: () => now,
    setTimeoutFn: fakeSetTimeout,
    clearTimeoutFn: fakeClearTimeout,
    probeOne: async (env, opts) => {
      calls.push({ id: env.id, manual: opts.manual, reason: opts.reason })
      active += 1
      peakActive = Math.max(peakActive, active)
      try {
        if (releases.has(env.id)) {
          await releases.get(env.id)
        } else {
          await new Promise((r) => setTimeout(r, 15))
        }
        if (failSet.has(env.id)) {
          throw Object.assign(new Error('oauth required'), { code: 'gemini_oauth_required' })
        }
        return { ok: true, quota_groups: [{ id: 'gemini-5h', remaining_fraction: 0.98 }] }
      } finally {
        active -= 1
      }
    },
  })

  // 1) start schedules 60s dynamic setTimeout; reconfigure changes interval or stops at 0
  const started = monitor.start()
  assert.equal(started.polling, true)
  assert.equal(timers.at(-1).ms, 60_000)

  policy = mergeGeminiRouting(policy, { pool: { usage_probe_interval_secs: 120 } })
  const reconf1 = monitor.reconfigure()
  assert.equal(reconf1.interval_secs, 120)
  assert.equal(timers[0].cleared, true)
  assert.equal(timers.at(-1).ms, 120_000)

  policy = mergeGeminiRouting(policy, { pool: { usage_probe_interval_secs: 0 } })
  const reconf0 = monitor.reconfigure()
  assert.equal(reconf0.polling, false)
  assert.equal(timers.at(-1).cleared, true)
  assert.equal(monitor.getStatus().next_run_at, null)

  // 2) concurrency cap (2 across 3 eligible OAuth slots) + single-flight merge with manual probeAccount
  let releaseGem1
  releases.set(
    'gem-1',
    new Promise((resolve) => {
      releaseGem1 = resolve
    }),
  )
  const batchPromise = monitor.runNow({ reason: 'scheduled' })
  await new Promise((r) => setTimeout(r, 10))
  // Manual call for gem-1 while scheduled run holds gem-1 in flight must share the exact same probe
  const manualShared = monitor.probeAccount('gem-1')
  assert.equal(monitor.getStatus().in_flight_ids.includes('gem-1'), true)
  releaseGem1()
  releases.delete('gem-1')
  const [batchRes, manualRes] = await Promise.all([batchPromise, manualShared])
  assert.equal(batchRes.total_targets, 3)
  assert.equal(batchRes.succeeded, 3)
  assert.equal(manualRes.ok, true)
  assert.equal(peakActive <= 2, true)
  assert.equal(calls.filter((c) => c.id === 'gem-1').length, 1)

  // 3) whitelist filtering: only gem-2 polled automatically
  calls.length = 0
  policy = mergeGeminiRouting(policy, { pool: { usage_probe_account_ids: ['gem-2'] } })
  const wlRes = await monitor.runNow({ reason: 'scheduled' })
  assert.deepEqual(
    calls.map((c) => c.id),
    ['gem-2'],
  )
  assert.equal(wlRes.total_targets, 1)

  // 4) failure backoff skips automatic ticks, but manual probeAccount clears backoff & bypasses whitelist
  calls.length = 0
  failSet = new Set(['gem-2'])
  const failRun = await monitor.runNow({ reason: 'scheduled' })
  assert.equal(failRun.failed, 1)
  assert.equal(monitor.getStatus().backoff_count, 1)

  const skippedRun = await monitor.runNow({ reason: 'scheduled' })
  assert.equal(skippedRun.skipped, 1)
  assert.equal(calls.length, 1)

  failSet.clear()
  const forced = await monitor.probeAccount('gem-2')
  assert.equal(forced.ok, true)
  assert.equal(monitor.getStatus().backoff_count, 0)

  // Manual probe on non-whitelisted account gem-3 works directly
  const manualNonWl = await monitor.probeAccount('gem-3')
  assert.equal(manualNonWl.ok, true)

  monitor.stop()
})

test('gemini.waf_sanitizer defaults, fail-closed validation, non-clobbering merge, and preview HTTP endpoint/RBAC', async () => {
  // 1. Defaults and shipped routing.json alignment
  const def = normalizeGeminiRouting({})
  assert.deepEqual(def.waf_sanitizer, {
    enabled: true,
    strip_billing_headers: true,
    strip_ctf_policy: 'auto',
    rewrite_agent_guidelines: true,
    rewrite_codemode: true,
    text_data_url_mode: 'attach',
    sanitize_tools_description: true,
    apply_to_google_direct: false,
    custom_rules: [],
  })
  const shippedRouting = JSON.parse(fs.readFileSync(new URL('../../src/config/routing.json', import.meta.url), 'utf8'))
  assert.deepEqual(shippedRouting.gemini.waf_sanitizer, def.waf_sanitizer)

  // 2. One single-violation counterexample per validation rule (code-standards.md §2 rule 15)
  const invalidPatches = [
    { waf_sanitizer: null },
    { waf_sanitizer: [] },
    { waf_sanitizer: { enabled: 'yes' } },
    { waf_sanitizer: { strip_billing_headers: 1 } },
    { waf_sanitizer: { rewrite_agent_guidelines: 'true' } },
    { waf_sanitizer: { rewrite_codemode: 0 } },
    { waf_sanitizer: { sanitize_tools_description: null } },
    { waf_sanitizer: { apply_to_google_direct: 'false' } },
    { waf_sanitizer: { strip_ctf_policy: 'strict_all' } },
    { waf_sanitizer: { text_data_url_mode: 'inline' } },
    { waf_sanitizer: { custom_rules: 'not-array' } },
    {
      waf_sanitizer: {
        custom_rules: Array.from({ length: 65 }, (_, i) => ({
          id: `r-${i}`,
          enabled: true,
          scope: 'all',
          pattern: `tok-${i}`,
          replacement: '',
        })),
      },
    },
    { waf_sanitizer: { custom_rules: [null] } },
    { waf_sanitizer: { custom_rules: [{ id: 123, pattern: 'foo' }] } },
    { waf_sanitizer: { custom_rules: [{ id: 'bad id!', pattern: 'foo' }] } },
    {
      waf_sanitizer: {
        custom_rules: [
          { id: 'dup-1', pattern: 'foo' },
          { id: 'dup-1', pattern: 'bar' },
        ],
      },
    },
    { waf_sanitizer: { custom_rules: [{ label: 123, pattern: 'foo' }] } },
    { waf_sanitizer: { custom_rules: [{ label: 'x'.repeat(129), pattern: 'foo' }] } },
    { waf_sanitizer: { custom_rules: [{ enabled: 'yes', pattern: 'foo' }] } },
    { waf_sanitizer: { custom_rules: [{ scope: 'system', pattern: 'foo' }] } },
    { waf_sanitizer: { custom_rules: [{ pattern: '' }] } },
    { waf_sanitizer: { custom_rules: [{ pattern: 'x'.repeat(8193) }] } },
    { waf_sanitizer: { custom_rules: [{ pattern: '*' }] } },
    { waf_sanitizer: { custom_rules: [{ pattern: '***' }] } },
    { waf_sanitizer: { custom_rules: [{ pattern: 'foo', replacement: 42 }] } },
    { waf_sanitizer: { custom_rules: [{ pattern: 'foo', replacement: 'x'.repeat(16385) }] } },
  ]
  for (const patch of invalidPatches) {
    assert.throws(
      () => validateGeminiRoutingPatch({ gemini: patch }),
      { code: 'invalid_gemini_waf_sanitizer' },
      `expected fail-closed rejection for ${JSON.stringify(patch).slice(0, 120)}`,
    )
  }

  // Legacy boolean `apply_to_google_direct: true` is accepted without 400 and normalized to false
  assert.doesNotThrow(() =>
    validateGeminiRoutingPatch({
      gemini: { waf_sanitizer: { apply_to_google_direct: true } },
    }),
  )
  assert.equal(
    mergeGeminiRouting(DEFAULT_GEMINI_ROUTING, { waf_sanitizer: { apply_to_google_direct: true } }).waf_sanitizer
      .apply_to_google_direct,
    false,
  )
  assert.equal(
    normalizeGeminiRouting({ waf_sanitizer: { apply_to_google_direct: true } }).waf_sanitizer.apply_to_google_direct,
    false,
  )

  // Valid patch with omitted id, escaped literal star, and empty replacement succeeds
  assert.doesNotThrow(() =>
    validateGeminiRoutingPatch({
      gemini: {
        waf_sanitizer: {
          strip_ctf_policy: 'harness_only',
          text_data_url_mode: 'omit',
          custom_rules: [
            { label: '删除自定义头', enabled: true, scope: 'prompt', pattern: 'x-my-*: *', replacement: '' },
            { id: 'waf-rule-1', enabled: true, scope: 'tools', pattern: 'literal\\*token', replacement: 'safe' },
          ],
        },
      },
    }),
  )

  // 3. Partial merge preserves sibling gemini sections & generates collision-free auto IDs
  const existing = mergeGeminiRouting(DEFAULT_GEMINI_ROUTING, {
    pool: { strategy: 'fill', accounts_per_daemon: 25 },
    sticky: { enabled: false, ttl_seconds: 900 },
  })
  const merged = mergeGeminiRouting(existing, {
    waf_sanitizer: {
      strip_ctf_policy: 'all',
      custom_rules: [
        { label: '自动编号', enabled: true, scope: 'prompt', pattern: 'foo*', replacement: 'bar' },
        { id: 'waf-rule-1', label: '显式编号', enabled: true, scope: 'tools', pattern: 'baz', replacement: '' },
      ],
    },
  })
  assert.equal(merged.pool.strategy, 'fill')
  assert.equal(merged.pool.accounts_per_daemon, 25)
  assert.equal(merged.sticky.enabled, false)
  assert.equal(merged.waf_sanitizer.strip_ctf_policy, 'all')
  assert.equal(merged.waf_sanitizer.strip_billing_headers, true)
  assert.equal(merged.waf_sanitizer.custom_rules.length, 2)
  assert.equal(
    merged.waf_sanitizer.custom_rules[0].id,
    'waf-rule-2',
    'auto id avoids collision with explicit waf-rule-1',
  )
  assert.equal(merged.waf_sanitizer.custom_rules[1].id, 'waf-rule-1')

  // 4. Panel ACL & POST /api/panel/gemini/waf-sanitizer/preview HTTP handler
  assert.equal(authorizePanelRoute('POST', '/api/panel/gemini/waf-sanitizer/preview', 'admin').ok, true)
  assert.equal(authorizePanelRoute('POST', '/api/panel/gemini/waf-sanitizer/preview', 'super').ok, false)
  assert.equal(authorizePanelRoute('POST', '/api/panel/gemini/waf-sanitizer/preview', 'user').ok, false)

  const liveRouting = {
    compatibility: { craggemini_prompt_normalization: 'auto' },
    gemini: normalizeGeminiRouting({
      waf_sanitizer: {
        custom_rules: [
          {
            id: 'saved-1',
            label: '已保存',
            enabled: true,
            scope: 'prompt',
            pattern: 'SAVED_TOK',
            replacement: 'SAVED_OK',
          },
        ],
      },
    }),
  }
  const liveSnap = structuredClone(liveRouting)
  const panelHandler = createGeminiPanelHandler({
    projectRoot: '/tmp/vm2api-waf-preview-test',
    getRoutingConfig: () => liveRouting,
    json: (res, status, body) => {
      res.statusCode = status
      res.body = body
    },
    readBody: async (req) => req._body,
  })
  const callPreview = async (body) => {
    const res = {
      statusCode: 200,
      headers: {},
      body: null,
      setHeader(k, v) {
        this.headers[k] = v
      },
    }
    await panelHandler({ method: 'POST', headers: {}, _body: body }, res, '/api/panel/gemini/waf-sanitizer/preview')
    return res
  }

  // Saved config used when `config` omitted
  const savedPreview = await callPreview({ prompt: 'Hello SAVED_TOK' })
  assert.equal(savedPreview.statusCode, 200)
  assert.equal(savedPreview.body.ok, true)
  assert.equal(savedPreview.body.data.after.prompt, 'Hello SAVED_OK')
  assert.equal(savedPreview.body.data.custom_matches[0].id, 'saved-1')

  // Draft config overrides for dry-run on craggemini without mutating saved liveRouting
  const draftPreview = await callPreview({
    channel: 'craggemini',
    prompt: 'x-anthropic-billing-header: cc_version=2.1\nYou are Claude Code.\nDRAFT_TOK',
    tool_description: 'Desc TOOL_DRAFT',
    config: {
      custom_rules: [
        { id: 'draft-1', label: '草稿', enabled: true, scope: 'all', pattern: 'DRAFT_TOK', replacement: 'DRAFT_OK' },
      ],
    },
  })
  assert.equal(draftPreview.statusCode, 200)
  assert.equal(draftPreview.body.data.read_only, true)
  assert.equal(draftPreview.body.data.effective_config.apply_to_google_direct, false)
  assert.equal(draftPreview.body.data.changed, true)
  assert.match(draftPreview.body.data.after.prompt, /DRAFT_OK/)
  assert.equal(draftPreview.body.data.invariants.antigravity_identity_injected, false)
  assert.deepEqual(liveRouting, liveSnap, 'preview endpoint must NEVER mutate liveRouting')

  // Google direct preview returns 100% exempt passthrough even with draft custom rules + legacy apply_to_google_direct: true
  const directPreview = await callPreview({
    channel: 'google_direct',
    prompt: 'x-anthropic-billing-header: cc_version=2.1\nYou are Claude Code.\nDRAFT_TOK',
    tool_description: 'Desc TOOL_DRAFT',
    config: {
      apply_to_google_direct: true,
      custom_rules: [
        { id: 'draft-1', label: '草稿', enabled: true, scope: 'all', pattern: 'DRAFT_TOK', replacement: 'DRAFT_OK' },
      ],
    },
  })
  assert.equal(directPreview.statusCode, 200)
  assert.equal(directPreview.body.data.read_only, true)
  assert.equal(directPreview.body.data.channel, 'google_direct')
  assert.equal(directPreview.body.data.effective_config.apply_to_google_direct, false)
  assert.equal(directPreview.body.data.changed, false)
  assert.deepEqual(directPreview.body.data.after, directPreview.body.data.before)
  assert.deepEqual(directPreview.body.data.rules_applied, [])
  assert.deepEqual(directPreview.body.data.custom_matches, [])
  assert.equal(directPreview.body.data.invariants.antigravity_identity_injected, false)
  assert.deepEqual(liveRouting, liveSnap, 'direct preview endpoint must NEVER mutate liveRouting')

  // Invalid inputs return 400 with exact error codes
  const badObj = await callPreview(['not-an-object'])
  assert.equal(badObj.statusCode, 400)
  assert.equal(badObj.body.error.code, 'invalid_request')

  const badRule = await callPreview({ prompt: 'hi', config: { custom_rules: [{ pattern: '*' }] } })
  assert.equal(badRule.statusCode, 400)
  assert.equal(badRule.body.error.code, 'invalid_gemini_waf_sanitizer')
})

test('Gemini usage probe monitor aborts underlying hostClient request on timeout and stays compatible with signal-ignoring mocks', async (t) => {
  // Keep Node 22's event loop alive while awaiting runWithAbortTimeout's unref'd timer.
  const keepAlive = setTimeout(() => {}, 10_000)
  t.after(() => clearTimeout(keepAlive))
  const envs = [
    {
      id: 'gem-abort',
      auth_method: 'oauth',
      auth_state: 'authorized',
      proxy_id: 'px-1',
      status: 'running',
    },
  ]

  // 1) hostClient.usageProbe receives AbortSignal and is aborted when timeout elapses
  let receivedSignal = null
  const hostMonitor = createGeminiUsageProbeMonitor({
    getPolicy: () => normalizeGeminiRouting({ pool: { usage_probe_interval_secs: 0, usage_probe_timeout_ms: 5_000 } }),
    listEnvironments: async () => envs,
    hostClient: {
      usageProbe: (_id, opts) => {
        receivedSignal = opts.signal
        return new Promise((_resolve, reject) => {
          opts.signal?.addEventListener(
            'abort',
            () => reject(Object.assign(new Error('aborted'), { code: 'ABORT_ERR' })),
            { once: true },
          )
        })
      },
    },
  })
  const abortedRes = await hostMonitor.probeAccount('gem-abort', { timeoutMs: 40 })
  assert.equal(abortedRes.ok, false)
  assert.equal(abortedRes.error, 'gemini_usage_probe_timeout')
  assert.ok(receivedSignal instanceof AbortSignal, 'hostClient.usageProbe must receive an AbortSignal')
  assert.equal(receivedSignal.aborted, true, 'signal must be aborted once probe times out')
  assert.equal(receivedSignal.reason?.code, 'gemini_usage_probe_timeout')

  // 2) Legacy probeOne mock that ignores signal still times out cleanly
  const legacyMonitor = createGeminiUsageProbeMonitor({
    getPolicy: () => normalizeGeminiRouting({ pool: { usage_probe_interval_secs: 0, usage_probe_timeout_ms: 5_000 } }),
    listEnvironments: async () => envs,
    probeOne: () => new Promise(() => {}),
  })
  const legacyRes = await legacyMonitor.probeAccount('gem-abort', { timeoutMs: 40 })
  assert.equal(legacyRes.ok, false)
  assert.equal(legacyRes.error, 'gemini_usage_probe_timeout')
})

test('IMG-1 / IMG-4 / IMG-6: shipped routing.json SSOT, geminiKeyAllowsPath, and real default handleImages -> UDS /internal/v1/accounts/:id/images/*', async (t) => {
  const http = await import('node:http')
  const os = await import('node:os')
  const path = await import('node:path')
  const { EventEmitter } = await import('node:events')
  const { Readable } = await import('node:stream')
  const { resolveMaterializeRemoteImages } = await import('../../src/lib/gemini/routing-config.mjs')
  const { geminiKeyAllowsPath } = await import('../../src/lib/gemini/routes.mjs')
  const { createHandleProtocol } = await import('../../src/lib/protocol/handle-protocol.mjs')

  // IMG-6 & IMG-4 shipped routing.json SSOT defaults
  const shipped = JSON.parse(fs.readFileSync(new URL('../../src/config/routing.json', import.meta.url), 'utf8'))
  assert.equal(shipped.gemini.shm.request_mb, 16)
  assert.equal(shipped.compatibility.materialize_remote_images, true)
  assert.equal(resolveMaterializeRemoteImages({}), true)
  assert.equal(resolveMaterializeRemoteImages({ compatibility: { materialize_remote_images: false } }), false)

  // IMG-1 geminiKeyAllowsPath allows POST /v1/images/{generations,edits} only
  assert.equal(geminiKeyAllowsPath('/v1/images/generations', 'POST'), true)
  assert.equal(geminiKeyAllowsPath('/v1/images/edits', 'POST'), true)
  assert.equal(geminiKeyAllowsPath('/images/generations', 'POST'), true)
  assert.equal(geminiKeyAllowsPath('/images/edits', 'POST'), true)
  assert.equal(geminiKeyAllowsPath('/v1/images/generations', 'GET'), false)

  if (process.platform === 'win32') return

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-gem-img-'))
  t.after(() => fs.rmSync(tmpDir, { recursive: true, force: true }))
  const sockPath = path.join(tmpDir, 'kernel.sock')
  const token = 'a'.repeat(32)
  const received = []
  let failFirstAccount = false
  const udsServer = http.createServer((req, res) => {
    const chunks = []
    req.on('data', (c) => chunks.push(c))
    req.on('end', () => {
      const parsed = JSON.parse(Buffer.concat(chunks).toString('utf8'))
      received.push({ method: req.method, url: req.url, headers: req.headers, body: parsed })
      if (failFirstAccount && req.url.includes('/gem-img-1/')) {
        res.writeHead(503, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ error: { code: 'upstream_unavailable', message: 'busy' } }))
        return
      }
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(
        JSON.stringify({
          created: 1700000000,
          data: [{ b64_json: 'iVBORw0KGgo=' }],
          usage: { input_tokens: 10, output_tokens: 20, total_tokens: 30 },
        }),
      )
    })
  })
  await new Promise((resolve) => udsServer.listen(sockPath, resolve))
  t.after(() => new Promise((resolve) => udsServer.close(resolve)))

  const envs = [
    {
      id: 'gem-img-1',
      name: 'Img1',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      models_discovered: true,
      max_concurrency: 4,
      capabilities: ['streaming'],
      models: ['gemini-3.1-flash-image'],
    },
    {
      id: 'gem-img-2',
      name: 'Img2',
      proxy_id: 'px-1',
      auth_state: 'authorized',
      auth_method: 'oauth',
      runtime_ready: true,
      models_discovered: true,
      max_concurrency: 4,
      capabilities: ['streaming'],
      models: ['gemini-3.1-flash-image'],
    },
  ]
  let routing = {
    gemini: normalizeGeminiRouting({}),
    compatibility: { materialize_remote_images: true },
  }
  const mockRt = createMockSchedulerRuntime({ getRoutingConfig: () => routing, maxConcurrency: 4 })
  const recordedKeyUsages = []
  const mockApiKeyStore = {
    acquireAsync: async () => ({ ok: true }),
    release: () => {},
    recordUsage: (rec, usage, opts) => {
      recordedKeyUsages.push({ keyId: rec?.id || null, usage, opts })
    },
  }
  const geminiScheduler = createGeminiScheduler({
    schedulerRuntime: mockRt,
    getRoutingConfig: () => routing,
    apiKeyStore: mockApiKeyStore,
    groupsRepo: { rateMultiplier: (gid) => (gid === 2 ? 1.5 : 1) },
    resolveProxy: () => 'socks5h://u:p@192.0.2.11:1080',
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload?.id) || null
      if (op === 'infer-target') {
        return {
          direct: true,
          socket_path: sockPath,
          token,
          account_id: payload.id,
          message_path: `/internal/v1/accounts/${payload.id}/messages`,
          cancel_path: `/internal/v1/accounts/${payload.id}/cancel`,
          capabilities: ['anthropic_wire'],
        }
      }
      return {}
    },
    callHostStream: async () => {
      throw new Error('unexpected python fallback')
    },
  })

  // Real default wiring in createHandleProtocol (NO mock handleGeminiImages injected!)
  const logs = []
  const routeStats = { errors: 0, requests: 0, by_route: {} }
  const { handleImages } = createHandleProtocol({
    geminiScheduler,
    getSchedulerRuntime: () => mockRt,
    getRoutingConfig: () => routing,
    cfg: { paths: { project: tmpDir }, limits: { max_body_bytes: 16 * 1024 * 1024 } },
    groupsRepo: { rateMultiplier: (gid) => (gid === 2 ? 1.5 : 1) },
    slotRegistry: {
      resolveSlotIdentity: (slotId) =>
        slotId === 'gemini:gem-img-1' || slotId === 'gemini:gem-img-2'
          ? { slot_code: `g-${slotId.slice(-1)}`, email: `${slotId.slice(7)}@gmail.com` }
          : null,
    },
    stats: routeStats,
    requestLog: {
      start: () => ({ request_id: 'req-img-test' }),
      finish: (_ctx, entry) => logs.push(entry),
      abort: () => {},
      enabled: true,
    },
    requireAuth: async () => true,
    requireAuthAsync: async () => true,
    json: (res, status, payload) => {
      res.statusCode = status
      res.body = payload
      res.headersSent = true
      res.writableEnded = true
      res.writableFinished = true
      res.emit?.('finish')
    },
  })

  const sendReq = async ({
    kind,
    pathName,
    keyRecord,
    keyKind = 'managed',
    rawBuf,
    contentType = 'application/json',
  }) => {
    const req = Readable.from([rawBuf])
    req.method = 'POST'
    req.url = pathName
    req.headers = { 'content-type': contentType }
    req.apiKeyKind = keyKind
    req.apiKeyRecord = keyRecord
    const res = Object.assign(new EventEmitter(), {
      statusCode: 0,
      body: null,
      headers: {},
      headersSent: false,
      writableEnded: false,
      writableFinished: false,
      setHeader(k, v) {
        this.headers[k] = v
      },
    })
    await handleImages(req, res, pathName, kind)
    return res
  }

  // 1. POST /v1/images/generations with gemini key + nano-banana-2 alias -> UDS /internal/v1/accounts/:id/images/generations
  const genRes = await sendReq({
    kind: 'generations',
    pathName: '/v1/images/generations',
    keyRecord: { id: 'k-gem', group_id: 2, group_type: 'gemini' },
    rawBuf: Buffer.from(JSON.stringify({ model: 'nano-banana-2', prompt: 'a tiny star' })),
  })
  assert.equal(genRes.statusCode, 200)
  assert.equal(genRes.body.data[0].b64_json, 'iVBORw0KGgo=')
  assert.match(received[0].url, /^\/internal\/v1\/accounts\/gem-img-[12]\/images\/generations$/)
  assert.equal(received[0].headers['x-kin-internal-token'], token)
  assert.equal(received[0].body.model, 'gemini-3.1-flash-image')
  const genLog = logs[logs.length - 1]
  assert.equal(genLog.via, 'gemini-images')
  assert.match(String(genLog.vm_id), /^gemini:gem-img-[12]$/)
  assert.equal(genLog.final_account_id, genLog.account_id)
  assert.equal(genLog.requested_model, 'nano-banana-2')
  assert.equal(genLog.upstream_model, 'gemini-3.1-flash-image')
  assert.match(String(genLog.slot_code), /^g-[12]$/)
  assert.match(String(genLog.usage_account_id), /^gemini:email:gem-img-[12]@gmail\.com$/)
  assert.equal(routeStats.requests, 1)
  assert.equal(routeStats.by_route['openai.images'], 1)
  assert.equal(recordedKeyUsages.length, 1)
  assert.equal(recordedKeyUsages[0].keyId, 'k-gem')
  assert.deepEqual(recordedKeyUsages[0].usage, { input_tokens: 10, output_tokens: 20 })
  assert.equal(recordedKeyUsages[0].opts?.model, 'gemini-3.1-flash-image')
  assert.equal(recordedKeyUsages[0].opts?.rateMultiplier, 1.5)
  assert.equal(recordedKeyUsages[0].opts?.via, 'gemini-images')
  // 2. POST /v1/images/edits multipart GIF89a succeeds for Gemini
  const gifBytes = Buffer.from('GIF89a\x01\x00\x01\x00')
  const gemForm = new FormData()
  gemForm.append('model', 'gemini-3.1-flash-image')
  gemForm.append('prompt', 'recolor')
  gemForm.append('image', new Blob([gifBytes]), 'a.gif')
  const gemFormReq = new Request('http://local/', { method: 'POST', body: gemForm })
  const editRes = await sendReq({
    kind: 'edits',
    pathName: '/v1/images/edits',
    keyRecord: { id: 'k-all', group_type: 'all' },
    rawBuf: Buffer.from(await gemFormReq.arrayBuffer()),
    contentType: gemFormReq.headers.get('content-type'),
  })
  assert.equal(editRes.statusCode, 200)
  assert.match(received[1].url, /^\/internal\/v1\/accounts\/gem-img-[12]\/images\/edits$/)
  assert.equal(received[1].body.images[0].image_url, `data:image/gif;base64,${gifBytes.toString('base64')}`)

  // 3. POST /v1/images/edits multipart GIF89a still rejected for Codex gpt-image-* models
  const codexForm = new FormData()
  codexForm.append('model', 'gpt-image-2.5-flare')
  codexForm.append('prompt', 'recolor')
  codexForm.append('image', new Blob([gifBytes]), 'a.gif')
  const codexFormReq = new Request('http://local/', { method: 'POST', body: codexForm })
  const codexGifRes = await sendReq({
    kind: 'edits',
    pathName: '/v1/images/edits',
    keyRecord: { id: 'k-all', group_type: 'all' },
    rawBuf: Buffer.from(await codexFormReq.arrayBuffer()),
    contentType: codexFormReq.headers.get('content-type'),
  })
  assert.equal(codexGifRes.statusCode, 400)
  assert.equal(codexGifRes.body.error.code, 'invalid_image_edit')
  assert.match(codexGifRes.body.error.message, /PNG, JPEG or WebP/)

  // 4. gemini key requesting non-Gemini model -> 403 model_not_allowed
  const crossRes = await sendReq({
    kind: 'generations',
    pathName: '/v1/images/generations',
    keyRecord: { id: 'k-gem', group_type: 'gemini' },
    rawBuf: Buffer.from(JSON.stringify({ model: 'gpt-image-2.5-flare', prompt: 'nope' })),
  })
  assert.equal(crossRes.statusCode, 403)
  assert.equal(crossRes.body.error.code, 'model_not_allowed')

  // 5. codex key requesting Gemini image model -> 403 gemini_key_required
  const codexCrossRes = await sendReq({
    kind: 'generations',
    pathName: '/v1/images/generations',
    keyRecord: { id: 'k-codex', group_type: 'codex' },
    rawBuf: Buffer.from(JSON.stringify({ model: 'gemini-3.1-flash-image', prompt: 'nope' })),
  })
  assert.equal(codexCrossRes.statusCode, 403)
  assert.equal(codexCrossRes.body.error.code, 'gemini_key_required')

  // 6. Failover across accounts when gem-img-1 returns 503
  failFirstAccount = true
  const foBefore = received.length
  const foRes = await sendReq({
    kind: 'generations',
    pathName: '/v1/images/generations',
    keyRecord: { id: 'k-gem', group_type: 'gemini' },
    rawBuf: Buffer.from(JSON.stringify({ model: 'gemini-3.1-flash-image', prompt: 'retry' })),
  })
  failFirstAccount = false
  assert.equal(foRes.statusCode, 200)
  assert.ok(received.slice(foBefore).some((r) => r.url.includes('/gem-img-2/images/generations')))

  // 7. materialize_remote_images=false explicitly rejects external URL with 400 unsupported_media_type
  routing = { ...routing, compatibility: { materialize_remote_images: false } }
  const noRemoteRes = await sendReq({
    kind: 'edits',
    pathName: '/v1/images/edits',
    keyRecord: { id: 'k-gem', group_type: 'gemini' },
    rawBuf: Buffer.from(
      JSON.stringify({
        model: 'gemini-3.1-flash-image',
        prompt: 'edit',
        images: [{ image_url: 'https://93.184.216.34/a.png' }],
      }),
    ),
  })
  assert.equal(noRemoteRes.statusCode, 400)
  assert.equal(noRemoteRes.body.error.details?.reason, 'unsupported_media_type')

  // 7b. agy 1.5.27 image alignment: size -> 7-ratio aspect_ratio, n clamp (1..=4), imagen-*/gemini-*-image routing, >3 refs 400
  const beforeAlign = received.length
  const sizeRes = await sendReq({
    kind: 'generations',
    pathName: '/v1/images/generations',
    keyRecord: { id: 'k-all', group_type: 'all' },
    rawBuf: Buffer.from(
      JSON.stringify({
        model: 'imagen-3.0-generate-002',
        prompt: 'pine forest',
        size: '1792x1024',
        n: 6,
      }),
    ),
  })
  assert.equal(sizeRes.statusCode, 200)
  assert.equal(received[beforeAlign].body.model, 'imagen-3.0-generate-002')
  assert.equal(received[beforeAlign].body.aspect_ratio, '16:9')
  assert.equal(received[beforeAlign].body.n, 4)

  const liteRes = await sendReq({
    kind: 'generations',
    pathName: '/v1/images/generations',
    keyRecord: { id: 'k-all', group_type: 'all' },
    rawBuf: Buffer.from(
      JSON.stringify({
        model: 'gemini-3.1-flash-lite-image',
        prompt: 'minimalist icon',
        aspect_ratio: '21:9',
      }),
    ),
  })
  assert.equal(liteRes.statusCode, 200)
  assert.equal(received[beforeAlign + 1].body.model, 'gemini-3.1-flash-lite-image')
  assert.equal(received[beforeAlign + 1].body.aspect_ratio, '16:9')

  const tooManyRefsRes = await sendReq({
    kind: 'edits',
    pathName: '/v1/images/edits',
    keyRecord: { id: 'k-gem', group_type: 'gemini' },
    rawBuf: Buffer.from(
      JSON.stringify({
        model: 'gemini-3.1-flash-image',
        prompt: 'merge 4',
        images: [
          { image_url: 'data:image/png;base64,iVBORw0KGgo=' },
          { image_url: 'data:image/png;base64,iVBORw0KGgo=' },
          { image_url: 'data:image/png;base64,iVBORw0KGgo=' },
          { image_url: 'data:image/png;base64,iVBORw0KGgo=' },
        ],
      }),
    ),
  })
  assert.equal(tooManyRefsRes.statusCode, 400)
  assert.equal(tooManyRefsRes.body.error.code, 'invalid_image_request')
  assert.match(tooManyRefsRes.body.error.message, /at most 3/)

  // 8. Static pool authorization queries `includeUnschedulable: true` so paused accounts do not falsely 403
  const catalogCalls = []
  const pausedLogs = []
  const pausedStats = { errors: 0, requests: 0, by_route: {} }
  const pausedRes = await (async () => {
    const { handleImages: handlePausedImages } = createHandleProtocol({
      geminiScheduler: {
        catalog: async (opts) => {
          catalogCalls.push(opts)
          return {
            models: [],
            accounts: opts?.includeUnschedulable
              ? [{ id: 'gem-paused-1', auth_method: 'oauth', schedulable: false, models: ['gemini-3.1-flash-image'] }]
              : [],
          }
        },
        images: async () => {
          const err = new Error('No schedulable account')
          err.status = 503
          err.code = 'gemini_upstream_unavailable'
          err.accountId = 'gem-paused-1'
          err.upstreamModel = 'gemini-3.1-flash-image'
          throw err
        },
      },
      getSchedulerRuntime: () => mockRt,
      getRoutingConfig: () => routing,
      cfg: { paths: { project: tmpDir }, limits: { max_body_bytes: 16 * 1024 * 1024 } },
      groupsRepo: { rateMultiplier: () => 1 },
      stats: pausedStats,
      requestLog: {
        start: () => ({ request_id: 'req-paused' }),
        finish: (_ctx, entry) => pausedLogs.push(entry),
        abort: () => {},
        enabled: true,
      },
      requireAuth: async () => true,
      requireAuthAsync: async () => true,
      json: (res, status, payload) => {
        res.statusCode = status
        res.body = payload
        res.headersSent = true
        res.writableEnded = true
        res.writableFinished = true
        res.emit?.('finish')
      },
    })
    const req = Readable.from([Buffer.from(JSON.stringify({ model: 'gemini-3.1-flash-image', prompt: 'hi' }))])
    req.method = 'POST'
    req.url = '/v1/images/generations'
    req.headers = { 'content-type': 'application/json' }
    req.apiKeyKind = 'managed'
    req.apiKeyRecord = { id: 'k-gem', group_type: 'gemini' }
    const res = Object.assign(new EventEmitter(), {
      statusCode: 0,
      body: null,
      headers: {},
      headersSent: false,
      writableEnded: false,
      writableFinished: false,
      setHeader() {},
    })
    await handlePausedImages(req, res, '/v1/images/generations', 'generations')
    return res
  })()
  assert.equal(catalogCalls[0]?.includeUnschedulable, true)
  assert.equal(pausedRes.statusCode, 503)
  assert.equal(pausedStats.requests, 1)
  assert.equal(pausedStats.errors, 1)
  assert.equal(pausedStats.by_route['openai.images'], 1)
  assert.equal(pausedLogs[0]?.vm_id, 'gemini:gem-paused-1')
  assert.equal(pausedLogs[0]?.final_account_id, 'gem-paused-1')
  assert.equal(pausedLogs[0]?.upstream_model, 'gemini-3.1-flash-image')
  assert.equal(pausedLogs[0]?.error_code, 'gemini_upstream_unavailable')

  // 9. scheduler.stream materializes remote Anthropic image URL before validateAntigravityTargetAdmission
  routing = { ...routing, compatibility: { materialize_remote_images: true } }
  let streamMatCalls = 0
  const streamCheck = await geminiScheduler
    .stream({
      model: 'gemini-3.1-flash-image',
      inboundProtocol: 'anthropic',
      rawInboundBody: {
        model: 'gemini-3.1-flash-image',
        messages: [
          { role: 'user', content: [{ type: 'image', source: { type: 'url', url: 'https://93.184.216.34/a.png' } }] },
        ],
      },
      materializeRemoteImages: async (_proto, b) => {
        streamMatCalls += 1
        return {
          changed: true,
          count: 1,
          body: {
            ...b,
            messages: [
              {
                role: 'user',
                content: [{ type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'iVBORw0KGgo=' } }],
              },
            ],
          },
        }
      },
    })
    .catch((e) => e)
  assert.equal(streamMatCalls, 1)
  // Admission passed (error comes only from mock UDS returning JSON instead of SSE stream, NOT 400 unsupported_media_type)
  assert.notEqual(streamCheck?.details?.reason, 'unsupported_media_type')
})

test('scheduler remoteImagesChanged IR fallback runs normalizeGeminiOutboundPrompt under strict_pure and default WAF', async () => {
  const { resolveCragGeminiPromptPolicy } = await import('../../src/lib/gemini/system-prompt.mjs')

  const captured = []
  let activeRouting = {
    compatibility: {
      materialize_remote_images: true,
      craggemini_persona_preset: 'official_full',
      craggemini_inbound_system_mode: 'strict_pure',
    },
    gemini: {
      enabled: true,
      official_passthrough: false,
      waf_sanitizer: {
        enabled: true,
        strip_billing_headers: true,
        strip_ctf_policy: 'auto',
        rewrite_agent_guidelines: true,
        rewrite_codemode: true,
        text_data_url_mode: 'attach',
        sanitize_tools_description: true,
      },
    },
  }

  const sseStream = (chunks) => ({
    statusCode: 200,
    headers: { 'content-type': 'text/event-stream' },
    async *[Symbol.asyncIterator]() {
      for (const frame of chunks) yield Buffer.from(frame, 'utf8')
    },
    destroy() {},
  })

  const mockRt = createMockSchedulerRuntime({ getRoutingConfig: () => activeRouting })

  const directClient = {
    async resolveTarget({ id }) {
      // Simulate legacy target without anthropic_wire so `!outboundBody` hits remoteImagesChanged IR fallback
      return {
        kind: 'session',
        socketPath: '/tmp/ir-remote-fallback.sock',
        token: 't'.repeat(32),
        envId: id,
        accountRoute: false,
        capabilities: ['internal_wire_protocol_v1', 'internal_gemini_wire_v1'],
        protocolCapabilities: { internal_wire_protocols: ['raw', 'gemini'] },
      }
    },
    async openDirectStream(_target, opts) {
      captured.push(opts.bodyObj)
      return {
        ok: true,
        res: sseStream([
          `data: ${JSON.stringify({
            candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }],
            usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 2, totalTokenCount: 12 },
          })}\n\n`,
        ]),
      }
    },
    async cancelDirectTurn() {},
    invalidate() {},
  }

  const scheduler = createGeminiScheduler({
    schedulerRuntime: mockRt,
    getRoutingConfig: () => activeRouting,
    directClient,
    callHost: async (op) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: [
            {
              id: 'env-remote-ir-1',
              proxy_id: 'px-1',
              auth_state: 'authorized',
              auth_method: 'oauth',
              models_discovered: true,
              models: ['gemini-4-neon'],
              capabilities: ['multi_turn', 'tools', 'thinking', 'system_instruction', 'full_gemini_api'],
            },
          ],
        }
      }
      if (op === 'get') return { id: 'env-remote-ir-1', proxy_id: 'px-1', auth_method: 'oauth' }
      throw new Error(`unexpected op ${op}`)
    },
    callHostStream: async () => {
      throw new Error('expected directClient wire path')
    },
    resolveProxy: () => 'socks5h://127.0.0.1:1080',
  })

  const invokeMat = async () => {
    await scheduler.stream({
      model: 'gemini-4-neon',
      inboundProtocol: 'anthropic',
      promptPolicy: resolveCragGeminiPromptPolicy(activeRouting),
      rawInboundBody: {
        model: 'gemini-4-neon',
        system: 'You are Claude Code, Anthropic official CLI. SECRET_STRICT_SYSTEM',
        messages: [
          {
            role: 'user',
            content: [
              { type: 'text', text: '<system-reminder>Use codemode.</system-reminder>' },
              { type: 'image', source: { type: 'url', url: 'https://93.184.216.34/a.png' } },
            ],
          },
        ],
      },
      materializeRemoteImages: async (_proto, b) => ({
        changed: true,
        count: 1,
        body: {
          ...b,
          messages: [
            {
              role: 'user',
              content: [
                b.messages[0].content[0],
                { type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'iVBORw0KGgo=' } },
              ],
            },
          ],
        },
      }),
    })
  }

  // 1. strict_pure must strip systemInstruction and run WAF on contents
  await invokeMat()
  assert.equal(captured.length, 1)
  assert.equal(captured[0].systemInstruction, undefined)
  assert.match(JSON.stringify(captured[0].contents), /codem0de/)
  assert.doesNotMatch(JSON.stringify(captured[0].contents), /<\/?system-reminder>/i)

  // 2. default mode with explicit system_prompt_append must run WAF on systemInstruction instead of forwarding raw Claude Code identity
  activeRouting = {
    ...activeRouting,
    compatibility: {
      ...activeRouting.compatibility,
      craggemini_inbound_system_mode: 'default',
      craggemini_system_placement: 'system_prompt_append',
    },
  }
  await invokeMat()
  assert.equal(captured.length, 2)
  const sysText = captured[1].systemInstruction?.parts?.[0]?.text || ''
  assert.doesNotMatch(sysText, /Claude\s+Code/i)
  assert.match(sysText, /Antigravity CLI/)

  // 3. default + craggemini_system_placement=contents on remoteImagesChanged IR fallback places <attached_system_prompt>
  activeRouting = {
    ...activeRouting,
    compatibility: {
      ...activeRouting.compatibility,
      craggemini_inbound_system_mode: 'default',
      craggemini_system_placement: 'contents',
    },
  }
  await invokeMat()
  assert.equal(captured.length, 3)
  assert.equal(captured[2].systemInstruction, undefined)
  const contentsJson = JSON.stringify(captured[2].contents)
  assert.match(contentsJson, /<attached_system_prompt>/)
  assert.doesNotMatch(contentsJson, /Claude\s+Code/i)
})

test('craggemini_system_placement SSOT default, alias normalization, strict validation, and /api/panel/routing + /admin/routing persistence', async (t) => {
  const shipped = JSON.parse(fs.readFileSync(new URL('../../src/config/routing.json', import.meta.url), 'utf8'))
  assert.equal(shipped.compatibility.craggemini_system_placement, 'contents')
  assert.deepEqual(CRAGGEMINI_SYSTEM_PLACEMENTS, ['contents', 'system_prompt_append'])

  // Read-side normalizer supports canonical values and legacy aliases
  for (const val of ['system_prompt_append', 'system', 'append', 'system_instruction']) {
    assert.equal(normalizeCragGeminiSystemPlacement(val), 'system_prompt_append')
  }
  for (const val of [
    undefined,
    null,
    '',
    '  ',
    'bad',
    'contents',
    'CONTENTS',
    'user_attachment',
    'userattachment',
    'attach',
    'user_contents',
    ' attach ',
  ]) {
    assert.equal(normalizeCragGeminiSystemPlacement(val), 'contents')
  }

  assert.equal(resolveCragGeminiPromptPolicy({}).systemPlacement, 'contents')
  assert.equal(
    resolveCragGeminiPromptPolicy({ compatibility: { craggemini_system_placement: 'system_prompt_append' } })
      .systemPlacement,
    'system_prompt_append',
  )
  assert.equal(
    resolveCragGeminiPromptPolicy({ compatibility: { craggemini_system_placement: 'user_attachment' } })
      .systemPlacement,
    'contents',
  )

  // Write-side validation rejects aliases, unknown strings, and non-strings
  assert.deepEqual(validateCragGeminiInboundSystemConfig({ craggemini_system_placement: 'system_prompt_append' }), [])
  assert.deepEqual(validateCragGeminiInboundSystemConfig({ craggemini_system_placement: 'contents' }), [])
  assert.deepEqual(validateCragGeminiInboundSystemConfig({ craggemini_system_placement: '' }), [])
  assert.deepEqual(validateCragGeminiInboundSystemConfig({ craggemini_system_placement: null }), [])
  for (const bad of ['user_attachment', 'system', 'append', 'unknown_mode', 123, true, []]) {
    const probs = validatePersonaRoutingPatch({ compatibility: { craggemini_system_placement: bad } })
    assert.ok(probs.length > 0, `expected validation failure for ${JSON.stringify(bad)}`)
    assert.match(probs[0], /craggemini_system_placement/)
  }

  // Admin API persistence + rollback + GET presentation + loadRoutingConfig alias normalization
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-placement-admin-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  const routingFile = path.join(root, 'routing.json')
  const routingConfig = {
    compatibility: { craggemini_persona_preset: 'official_full', craggemini_inbound_system_mode: 'default' },
  }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  const runtime = createRoutingRuntime({
    cfg: { paths: { project: root }, limits: { max_body_bytes: 1024 * 1024 } },
    routingConfigPath: routingFile,
    routingConfig,
    stickyRouter: { stats: () => ({}), reloadConfig() {} },
    accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
    requestLog: { setConfig() {} },
  })

  const invokePanel = async (routePath, method, body = {}) => {
    const response = {}
    const handlePanel = createPanelHandler({
      cfg: { paths: { project: root }, limits: { max_body_bytes: 1024 * 1024 } },
      routingConfig,
      stickyRouter: { stats: () => ({}), reloadConfig() {} },
      poolScheduler: { snapshot: () => ({}) },
      runtimeRepo: { list: () => [] },
      accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
      requestLog: { setConfig() {} },
      persistRoutingPatch: (patch) => runtime.persistRoutingPatch(patch),
      requireAuth(req) {
        req.apiKeyKind = 'master'
        req.panelRole = 'admin'
        return true
      },
      readBody: async () => body,
      json(_res, status, payload) {
        response.status = status
        response.body = payload
        return true
      },
    })
    await handlePanel({ method }, {}, new URL(`http://localhost${routePath}`))
    return response
  }

  const initialGet = await invokePanel('/api/panel/routing', 'GET')
  assert.equal(initialGet.status, 200)
  assert.equal(initialGet.body?.data?.compatibility?.craggemini_system_placement, 'contents')

  // Reject legacy alias & invalid value on PUT with 400 and no disk mutation
  const beforeInvalid = fs.readFileSync(routingFile, 'utf8')
  const badPut = await invokePanel('/api/panel/routing', 'PUT', {
    compatibility: { craggemini_system_placement: 'user_attachment' },
  })
  assert.equal(badPut.status, 400)
  assert.equal(badPut.body?.error?.code, 'invalid_persona_template')
  assert.equal(fs.readFileSync(routingFile, 'utf8'), beforeInvalid)
  await assert.rejects(runtime.persistRoutingPatch({ compatibility: { craggemini_system_placement: 'invalid_val' } }), {
    code: 'invalid_persona_template',
    status: 400,
  })

  // Save 'contents' via PUT /api/panel/routing
  const saveContents = await invokePanel('/api/panel/routing', 'PUT', {
    compatibility: { craggemini_system_placement: 'contents' },
  })
  assert.equal(saveContents.status, 200)
  assert.equal(saveContents.body?.data?.compatibility?.craggemini_system_placement, 'contents')

  const getAfterSave = await invokePanel('/api/panel/routing', 'GET')
  assert.equal(getAfterSave.body?.data?.compatibility?.craggemini_system_placement, 'contents')
  const adminGet = await invokePanel('/admin/routing', 'GET')
  assert.equal(adminGet.status, 200)
  assert.equal(adminGet.body?.routing?.compatibility?.craggemini_system_placement, 'contents')

  // Save 'system_prompt_append' via PUT /admin/routing
  const adminPut = await invokePanel('/admin/routing', 'PUT', {
    compatibility: { craggemini_system_placement: 'system_prompt_append' },
  })
  assert.equal(adminPut.status, 200)
  assert.equal(adminPut.body?.routing?.compatibility?.craggemini_system_placement, 'system_prompt_append')

  // Disk-reload normalizes legacy aliases transparently
  fs.writeFileSync(routingFile, JSON.stringify({ compatibility: { craggemini_system_placement: 'user_attachment' } }))
  assert.equal(runtime.loadRoutingConfig().compatibility.craggemini_system_placement, 'contents')
  assert.equal(
    (
      await buildRouting({
        routingConfig: { compatibility: { craggemini_system_placement: 'attach' } },
        stickyRouter: { stats: () => ({}) },
      })
    ).data.compatibility.craggemini_system_placement,
    'contents',
  )
})

test('Node thin preservation glue retains gemini.official_forward and masks oauth_client_secret', () => {
  const existing = {
    ...DEFAULT_GEMINI_ROUTING,
    official_forward: {
      enabled: true,
      default_transport: 'auto_fallback',
      user_agent: 'pi/0.68.0',
      oauth_client_id: 'custom-client.apps.googleusercontent.com',
      oauth_client_secret: 'test-oauth-client-secret-value',
    },
  }
  assert.doesNotThrow(() =>
    validateGeminiRoutingPatch({
      gemini: {
        official_forward: {
          user_agent: 'custom-ua/2.0',
          oauth_client_secret: '********',
        },
      },
    }),
  )
  assert.throws(() => validateGeminiRoutingPatch({ gemini: { official_forward: 'bad' } }), {
    code: 'invalid_gemini_routing',
  })

  // Unrelated pool patch must NOT drop Rust-owned official_forward.
  const afterPoolPatch = mergeGeminiRouting(existing, { pool: { strategy: 'fill' } })
  assert.equal(afterPoolPatch.official_forward?.oauth_client_secret, 'test-oauth-client-secret-value')
  assert.equal(afterPoolPatch.official_forward?.default_transport, 'auto_fallback')

  // Patching official_forward with masked placeholder preserves existing secret.
  const afterMaskedPatch = mergeGeminiRouting(existing, {
    official_forward: { user_agent: 'custom-ua/2.0', oauth_client_secret: '********' },
  })
  assert.equal(afterMaskedPatch.official_forward?.user_agent, 'custom-ua/2.0')
  assert.equal(afterMaskedPatch.official_forward?.oauth_client_secret, 'test-oauth-client-secret-value')

  // publicRoutingConfig must mask oauth_client_secret so panel reads never leak plaintext.
  const pub = publicRoutingConfig({ gemini: afterMaskedPatch })
  assert.equal(pub.gemini.official_forward.oauth_client_secret, '********')
  assert.equal(afterMaskedPatch.official_forward.oauth_client_secret, 'test-oauth-client-secret-value')
})

test('createRoutingRuntime preserves Rust-written disk gemini.official_forward across stale Node saves', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-official-forward-ssot-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  const routingFile = path.join(root, 'routing.json')

  // Initial Node in-memory routingConfig does NOT know about Rust's official_forward yet.
  const staleInMemory = {
    compatibility: { craggemini_persona_preset: 'official_full', craggemini_inbound_system_mode: 'default' },
    gemini: { enabled: true },
  }
  fs.writeFileSync(routingFile, JSON.stringify(staleInMemory))

  const runtime = createRoutingRuntime({
    cfg: { paths: { project: root }, limits: { max_body_bytes: 1024 * 1024 } },
    routingConfigPath: routingFile,
    routingConfig: staleInMemory,
    stickyRouter: { stats: () => ({}), reloadConfig() {} },
    accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
    requestLog: { setConfig() {} },
  })

  // Simulate Rust `PUT /api/panel/gemini/google-ai-plan/config` writing official_forward to routing.json on disk.
  const rustUpdatedOnDisk = {
    ...staleInMemory,
    gemini: {
      ...staleInMemory.gemini,
      official_forward: {
        enabled: true,
        default_transport: 'google_ai_plan',
        user_agent: 'vm2api-rust/2.0',
        oauth_client_secret: 'test-rust-owned-client-secret',
      },
    },
  }
  fs.writeFileSync(routingFile, JSON.stringify(rustUpdatedOnDisk))

  // Now Node saves an unrelated compatibility patch using its stale in-memory state.
  await runtime.persistRoutingPatch({
    compatibility: { craggemini_system_placement: 'system_prompt_append' },
  })

  const onDiskAfterNodeSave = JSON.parse(fs.readFileSync(routingFile, 'utf8'))
  assert.equal(onDiskAfterNodeSave.compatibility.craggemini_system_placement, 'system_prompt_append')
  assert.equal(onDiskAfterNodeSave.gemini?.official_forward?.enabled, true)
  assert.equal(onDiskAfterNodeSave.gemini?.official_forward?.user_agent, 'vm2api-rust/2.0')
  assert.equal(onDiskAfterNodeSave.gemini?.official_forward?.oauth_client_secret, 'test-rust-owned-client-secret')
})

test('gemini_slot_prefs preserves Rust-owned transport_mode across unrelated Node patches', () => {
  const store = {
    'gem-transport-1': { weight: 20, transport_mode: 'auto_fallback' },
    'gem-transport-2': { transport_mode: 'google_ai_plan' },
    'gem-transport-bad': { transport_mode: 'bogus_mode' },
  }
  const settingsRepo = {
    get: () => ({ ...store }),
    set: (_k, v) => {
      for (const k of Object.keys(store)) delete store[k]
      Object.assign(store, v)
    },
  }
  const prefs = createGeminiSlotPrefs({ settingsRepo })
  assert.equal(prefs.get('gem-transport-1').transport_mode, 'auto_fallback')
  assert.equal(prefs.resolved('gem-transport-1').transport_mode, 'auto_fallback')
  assert.equal(prefs.get('gem-transport-2').transport_mode, 'google_ai_plan')
  assert.equal(prefs.get('gem-transport-bad').transport_mode, 'inherit')
  assert.equal(prefs.resolved('gem-transport-bad').transport_mode, 'inherit')

  // Unrelated patch must preserve valid transport_mode and drop invalid ones.
  prefs.patch('gem-transport-1', { weight: 42 })
  assert.equal(store['gem-transport-1']?.transport_mode, 'auto_fallback')
  assert.equal(store['gem-transport-1']?.weight, 42)
  prefs.patch('gem-transport-bad', { weight: 15 })
  assert.equal(store['gem-transport-bad']?.transport_mode, undefined)
  assert.equal(store['gem-transport-bad']?.weight, 15)
})
