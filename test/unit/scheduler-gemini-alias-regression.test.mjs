import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import test from 'node:test'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createSchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'

test('M3 admits Gemini base alias without widening model or owner scope', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'alias-regression-'))
  const environment = {
    id: 'synthetic-env',
    enabled: true,
    healthy: true,
    schedulable: true,
    proxy_ready: true,
    license_ok: true,
    models: ['gemini-4-hydrogen-high', 'gemini-4-hydrogen-medium'],
  }
  const runtime = createSchedulerRuntime({
    getDb: () => null,
    getVms: () => [],
    getRoutingConfig: () => ({}),
    geminiScheduler: { listEnvironments: () => [environment] },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: process.env.KIN_SCHEDULER_BIN,
      dataDir: dir,
      socketPath: path.join(dir, 'scheduler.sock'),
      tokenPath: path.join(dir, 'token'),
      capFile: path.join(dir, 'cap.json'),
    },
  })
  const params = {
    originPoolId: '__virtual_gemini__',
    apiKeyKind: 'managed',
    apiKeyRecord: { id: 'synthetic-key', group_type: 'gemini', pool_binding_mode: 'legacy_scope' },
    ownerScope: { type: 'platform' },
    nodeTypes: ['gemini_env'],
    allowedNodeKeys: ['gemini_env:synthetic-env'],
    modelFamily: 'gemini',
    protocol: 'google.gemini',
  }
  try {
    await runtime.start({ waitMs: 5000, startLoops: false })
    await runtime.pushTelemetryNow()
    for (const model of ['gemini-4-hydrogen-high', 'gemini-4-hydrogen']) {
      const lease = await runtime.acquireNode({ ...params, model, sessionId: crypto.randomUUID() })
      assert.equal(lease.selected_node.node_id, 'synthetic-env')
      await runtime.releaseLease(lease.lease_id, 'ok')
    }
    for (const extra of [
      { model: 'gemini-nonexistent' },
      { model: 'gemini-4-hydrogen', allowedNodeKeys: ['gemini_env:other'] },
      { model: 'gemini-4-hydrogen', ownerScope: { type: 'user', userId: 'other-tenant' } },
      {
        model: 'gemini-4-hydrogen',
        apiKeyRecord: { ...params.apiKeyRecord, allowed_models: '["gemini-4-hydrogen-high"]' },
      },
    ])
      await assert.rejects(runtime.acquireNode({ ...params, ...extra, sessionId: crypto.randomUUID() }), (error) =>
        ['pool_exhausted', 'model_not_allowed'].includes(error.code),
      )
    environment.models = ['gemini-4-hydrogen-high']
    await runtime.syncConfigNow('test-nondefault-effort')
    const explicit = await runtime.acquireNode({
      ...params,
      model: 'gemini-4-hydrogen',
      requestedEffort: 'high',
      noQueue: true,
      sessionId: crypto.randomUUID(),
    })
    assert.equal(explicit.selected_node.node_id, environment.id)
    await runtime.releaseLease(explicit.lease_id, 'aborted')
    const fallback = await runtime.acquireNode({
      ...params,
      model: 'gemini-4-hydrogen',
      noQueue: true,
      sessionId: crypto.randomUUID(),
    })
    assert.equal(fallback.selected_node.node_id, environment.id)
    await runtime.releaseLease(fallback.lease_id, 'aborted')
    await assert.rejects(
      runtime.acquireNode({ ...params, model: 'gemini-4-neon', noQueue: true, sessionId: crypto.randomUUID() }),
      { code: 'pool_exhausted' },
    )
  } finally {
    await runtime.shutdown({ drain: false, stopProcess: true })
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('Gemini turn bindings publish only resource digests to the Rust gateway', () => {
  const env = {
    id: 'synthetic-env',
    proxy_id: 'mock-proxy',
    email: ' Test@Example.ORG ',
    computer_profile: { egress: { bound_ip: '192.0.2.1' } },
  }
  const runtime = createSchedulerRuntime({
    getDb: () => null,
    getVms: () => [],
    getRoutingConfig: () => ({}),
    geminiScheduler: {
      listEnvironments: () => [env, { id: 'direct', auth_method: 'api_key' }],
      boundProxyIp: () => '192.0.2.2',
    },
    telemetryIntervalMs: 0,
  })
  const digest = (value) => crypto.createHash('sha256').update(value).digest('hex')
  const bindings = runtime.buildConfigSnapshot().gemini_turn_bindings
  assert.deepEqual(bindings['gemini_env:synthetic-env'].resources, [
    digest('proxy:mock-proxy'),
    digest('ip:192.0.2.2'),
    digest(`principal:${digest('test@example.org')}`),
  ])
  assert.deepEqual(bindings['gemini_env:direct'], { api_key: true })
})

test('Antigravity admits only one live lease per environment without limiting Google Direct', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-lease-'))
  const model = 'gemini-4-neon'
  const environment = {
    id: 'synthetic-oauth',
    auth_method: 'oauth',
    max_concurrency: 8,
    runtime_max_concurrency: 8,
    models: [model],
    healthy: true,
    schedulable: true,
    enabled: true,
  }
  const sibling = { ...environment, id: 'synthetic-sibling' }
  const direct = { ...environment, id: 'synthetic-direct', auth_method: 'api_key' }
  const runtime = createSchedulerRuntime({
    getDb: () => null,
    getVms: () => [],
    getRoutingConfig: () => ({}),
    geminiScheduler: { listEnvironments: () => [environment, sibling, direct] },
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: process.env.KIN_SCHEDULER_BIN,
      dataDir: dir,
      socketPath: path.join(dir, 'scheduler.sock'),
      tokenPath: path.join(dir, 'token'),
      capFile: path.join(dir, 'cap.json'),
    },
  })
  const acquire = (...envs) =>
    runtime.acquireNode({
      originPoolId: '__virtual_gemini__',
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'synthetic-key', group_type: 'gemini', pool_binding_mode: 'legacy_scope' },
      ownerScope: { type: 'platform' },
      nodeTypes: ['gemini_env'],
      allowedNodeKeys: envs.map((env) => `gemini_env:${env.id}`),
      modelFamily: 'gemini',
      protocol: 'google.gemini',
      model,
      sessionId: crypto.randomUUID(),
      noQueue: true,
    })
  try {
    await runtime.start({ waitMs: 5000, startLoops: false })
    await runtime.pushTelemetryNow()
    const first = await acquire(environment)
    await runtime.commitLease(first.lease_id)
    await assert.rejects(acquire(environment), { code: 'pool_exhausted' })
    const second = await acquire(environment, sibling)
    assert.equal(second.selected_node.node_id, sibling.id)
    await assert.rejects(acquire(environment, sibling), { code: 'pool_exhausted' })
    await runtime.releaseLease(first.lease_id, 'ok')
    const next = await acquire(environment, sibling)
    assert.equal(next.selected_node.node_id, environment.id)
    await runtime.releaseLease(next.lease_id, 'aborted')
    await runtime.releaseLease(second.lease_id, 'ok')
    const directLeases = await Promise.all([acquire(direct), acquire(direct)])
    for (const lease of directLeases) await runtime.releaseLease(lease.lease_id, 'ok')
  } finally {
    await runtime.shutdown({ drain: false, stopProcess: true })
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('Gemini nodes resolve auto weight tier from settings/pool reset_priority and inherit pool/sticky settings', () => {
  const now = Date.now()
  const resetSoonIso = new Date(now + 12 * 3600 * 1000).toISOString() // < 1 day -> auto level 7
  const resetLaterIso = new Date(now + 5 * 86400 * 1000 + 3600 * 1000).toISOString() // 5 days -> auto level 2
  const envs = [
    {
      id: 'gem-auto-soon',
      enabled: true,
      account: { quota: { reset_at: resetSoonIso } },
    },
    {
      id: 'gem-auto-later',
      enabled: true,
      account: { quota: { reset_at: resetLaterIso } },
    },
    {
      id: 'gem-manual-lock',
      enabled: true,
      account: { quota: { reset_at: resetLaterIso } },
    },
  ]
  const prefs = {
    'gem-manual-lock': { schedule_level: 9, weight: 20 },
  }

  let routing = {
    pool: {
      strategy: 'cache_first',
      reset_priority: true,
      queue_max: 77,
      fallback_wait_timeout_ms: 25_000,
      unbound_idle_first_window_seconds: 600,
      max_primary_sessions: 3,
      max_subagents_per_session: 2,
    },
    sticky: {
      enabled: true,
      ttl_seconds: 7200,
      machine_enabled: true,
    },
  }

  const runtime = createSchedulerRuntime({
    getDb: () => null,
    getVms: () => [],
    getRoutingConfig: () => routing,
    geminiScheduler: { listEnvironments: () => envs },
    geminiSlotPrefs: { all: () => prefs },
    telemetryIntervalMs: 0,
  })

  // 1. Auto weight tier with reset_priority=true + settings/pool inheritance
  const snapOn = runtime.buildConfigSnapshot({ configVersion: 1 })
  const soonNode = snapOn.nodes.find((n) => n.node_key === 'gemini_env:gem-auto-soon')
  const laterNode = snapOn.nodes.find((n) => n.node_key === 'gemini_env:gem-auto-later')
  const manualNode = snapOn.nodes.find((n) => n.node_key === 'gemini_env:gem-manual-lock')
  assert.equal(soonNode.weight_tier_mode, 'auto7d_reset')
  assert.equal(soonNode.auto_weight_tier, 7)
  assert.equal(soonNode.weight_tier, 7)
  assert.equal(laterNode.weight_tier_mode, 'auto7d_reset')
  assert.equal(laterNode.auto_weight_tier, 2)
  assert.equal(manualNode.weight_tier_mode, 'manual')
  assert.equal(manualNode.weight_tier, 9)
  assert.equal(manualNode.auto_weight_tier, null)
  assert.equal(soonNode.capacity.max_primary_sessions, 3)
  assert.equal(soonNode.capacity.max_subagents_per_session, 2)

  const gemPool = snapOn.pools.find((p) => p.id === '__virtual_gemini__')
  assert.equal(gemPool.intra_tier_strategy, 'cache_first')
  assert.equal(gemPool.queue_max, 77)
  assert.equal(gemPool.queue_wait_ms, 25_000)
  assert.equal(gemPool.session_sticky_enabled, true)
  assert.equal(gemPool.session_ttl_seconds, 7200)
  assert.equal(gemPool.machine_sticky_enabled, true)
  assert.equal(gemPool.unbound_idle_first_window_seconds, 600)

  // 2. reset_priority=false flattens all auto Gemini nodes to level 1 while preserving manual lock
  routing = {
    ...routing,
    pool: { ...routing.pool, reset_priority: false },
    gemini: {
      pool: { strategy: 'fill', max_queue: 12, queue_timeout_ms: 4000 },
      sticky: { enabled: false, ttl_seconds: 900, machine_enabled: false },
    },
  }
  const snapOff = runtime.buildConfigSnapshot({ configVersion: 2 })
  const soonOff = snapOff.nodes.find((n) => n.node_key === 'gemini_env:gem-auto-soon')
  const manualOff = snapOff.nodes.find((n) => n.node_key === 'gemini_env:gem-manual-lock')
  assert.equal(soonOff.weight_tier_mode, 'auto7d_reset')
  assert.equal(soonOff.auto_weight_tier, 1)
  assert.equal(soonOff.weight_tier, 1)
  assert.equal(manualOff.weight_tier_mode, 'manual')
  assert.equal(manualOff.weight_tier, 9)

  // Explicit routing.gemini.{pool,sticky} overrides still take precedence when set
  const gemPoolOverride = snapOff.pools.find((p) => p.id === '__virtual_gemini__')
  assert.equal(gemPoolOverride.intra_tier_strategy, 'fill')
  assert.equal(gemPoolOverride.queue_max, 12)
  assert.equal(gemPoolOverride.queue_wait_ms, 4000)
  assert.equal(gemPoolOverride.session_sticky_enabled, false)
  assert.equal(gemPoolOverride.machine_sticky_enabled, false)

  // An explicit routing.gemini.sticky.ttl_seconds of 0 switches session stickiness off, and the TTL that is
  // still reported falls back to the inherited global value (7200 here), not to a hard-coded constant.
  routing = { ...routing, gemini: { sticky: { enabled: true, ttl_seconds: 0 } } }
  const snapZeroTtl = runtime.buildConfigSnapshot({ configVersion: 3 })
  const gemPoolZeroTtl = snapZeroTtl.pools.find((p) => p.id === '__virtual_gemini__')
  assert.equal(gemPoolZeroTtl.session_sticky_enabled, false)
  assert.equal(gemPoolZeroTtl.session_ttl_seconds, 7200)
})
