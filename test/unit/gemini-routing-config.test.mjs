import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { authorizePanelRoute } from '../../src/lib/admin/panel-acl.mjs'
import {
  DEFAULT_GEMINI_ROUTING,
  isGeminiProtocolAllowed,
  mergeGeminiRouting,
  normalizeGeminiRouting,
  validateGeminiRoutingPatch,
} from '../../src/lib/gemini/routing-config.mjs'
import { createGeminiPanelHandler, createGeminiPublicHandler } from '../../src/lib/gemini/routes.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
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
  assert.equal(def.pool.timeout_ms, 300_000)
  assert.equal(def.pool.idle_timeout_ms, 180_000)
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

  // Default routing.json ships aligned 180s idle / 300s turn timeouts (never legacy 15s / 120s).
  const shippedRouting = JSON.parse(fs.readFileSync(new URL('../../src/config/routing.json', import.meta.url), 'utf8'))
  assert.equal(shippedRouting.gemini.pool.idle_timeout_ms, 180_000)
  assert.equal(shippedRouting.gemini.pool.timeout_ms, 300_000)

  // Persisted legacy 15s idle_timeout_ms (and paired 120s timeout_ms) lift to SSOT defaults,
  // while explicit non-legacy values remain untouched.
  const liftedPair = normalizeGeminiRouting({ pool: { timeout_ms: 120_000, idle_timeout_ms: 15_000 } })
  assert.equal(liftedPair.pool.idle_timeout_ms, 180_000)
  assert.equal(liftedPair.pool.timeout_ms, 300_000)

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
