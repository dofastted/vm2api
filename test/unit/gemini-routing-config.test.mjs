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
