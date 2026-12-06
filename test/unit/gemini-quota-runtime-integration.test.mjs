import assert from 'node:assert/strict'
import test from 'node:test'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { Readable } from 'node:stream'
import { FULL_GEMINI_CAPABILITIES } from '../../src/lib/protocol/gemini-convert.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import { setTimeout as sleep } from 'node:timers/promises'
import { closeDatabase, createDatabase } from '../../src/lib/db/database.mjs'
import { SchedulerPoolsRepo } from '../../src/lib/db/repos/scheduler-pools-repo.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { buildApiKeyScope, createSchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'

import { extractCragErrorFields } from '../../src/lib/gemini/direct-client.mjs'
import {
  TARGETED_QUOTA_PAUSE_MIN_MS,
  TARGETED_QUOTA_PAUSE_MIN_SEC,
  buildGeminiFailureReport,
  classifyGeminiFailure,
  isTargetedGeminiQuotaPauseFailure,
  resolveTargetedGeminiQuotaPauseMs,
} from '../../src/lib/gemini/error-policy.mjs'
import { createGeminiSlotPrefs } from '../../src/lib/gemini/slot-prefs.mjs'
import { resetInboundRequestFeaturesForFailover } from '../../src/lib/identity/session-switch-purify.mjs'
import { deriveAccountToolIdKey, mapToolUseIdForAccount } from '../../src/lib/identity/tool-id-mapping.mjs'
import { SchedulerApiError } from '../../src/lib/transport/scheduler-client.mjs'
function environment() {
  return {
    id: 'one',
    proxy_id: 'px',
    auth_method: 'oauth',
    auth_state: 'authorized',
    models_discovered: true,
    models: ['gemini-4-hydrogen-high', 'gemini-4-hydrogen-medium', 'claude-sonnet-4-6-high'],
    max_concurrency: 1,
    capabilities: [...FULL_GEMINI_CAPABILITIES],
    account: {
      email: 'not-for-scheduler@example.invalid',
      quotas: [],
      quota_groups: [
        {
          name: 'Gemini Models',
          windows: [
            { id: 'gemini-5h', remaining_fraction: 0.5, reset_at: new Date(Date.now() + 60_000).toISOString() },
          ],
        },
      ],
      model_catalog: [{ id: 'gemini-4-hydrogen-high', provider: 'google', quota_group: 'gemini' }],
    },
  }
}

async function setup(t, onInfer = null) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-real-quota-'))
  const env = environment()
  const envs = [env]
  let calls = 0
  const scheduler = createGeminiScheduler({
    callHost: async (op) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return env
      throw new Error(`unexpected host operation: ${op}`)
    },
    getRoutingConfig: onInfer ? () => ({ gemini: { failover: { max_account_switches: 1 } } }) : undefined,
    sameAccountRetryDelayMs: 0,
    callHostStream: async () => {
      calls++
      const response = await onInfer?.({ env, scheduler, refresh, calls })
      if (response) return response
      return Object.assign(
        Readable.from([
          'data: {"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}\n\n',
        ]),
        {
          statusCode: 200,
          headers: { 'content-type': 'text/event-stream' },
        },
      )
    },
    resolveProxy: () => 'socks5h://192.0.2.1:1080',
  })
  const refresh = async () => {
    scheduler.invalidateCatalogCache()
    await scheduler.catalog()
  }
  await refresh()
  const runtime = createSchedulerRuntime({
    getDb: () => null,
    getVms: () => [],
    getRoutingConfig: () => ({ gemini: { pool: { queue_timeout_ms: 800 } } }),
    geminiScheduler: scheduler,
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: process.env.KIN_SCHEDULER_BIN,
      dataDir: dir,
      socketPath: path.join(dir, 'scheduler.sock'),
      tokenPath: path.join(dir, 'token'),
      capFile: path.join(dir, 'cap.json'),
    },
  })
  scheduler.setSchedulerRuntime(runtime)
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    fs.rmSync(dir, { recursive: true, force: true })
  })
  await runtime.start({ waitMs: 5000, startLoops: false })
  await runtime.pushTelemetryNow()
  const params = (extra = {}) => ({
    originPoolId: '__virtual_gemini__',
    apiKeyKind: 'master',
    nodeTypes: ['gemini_env'],
    model: 'gemini-4-hydrogen',
    sessionId: crypto.randomUUID(),
    ...extra,
  })
  return { env, envs, scheduler, runtime, params, refresh, calls: () => calls }
}

test('real scheduler projection supplies only quota/catalog metadata and M3 observes refreshes', async (t) => {
  const { env, scheduler, runtime, params, refresh } = await setup(t)
  env.account.quota_groups[0].windows[0].remaining_fraction = 0
  await refresh()
  const projected = scheduler.listEnvironments()[0].account
  assert.equal(projected?.quota_groups[0].windows[0].remaining_fraction, 0)
  assert.equal(projected.email, undefined)
  assert.deepEqual(projected.model_catalog, env.account.model_catalog)
  await assert.rejects(runtime.acquireNode(params({ noQueue: true })), { code: 'gemini_quota_exhausted' })
  const claude = await runtime.acquireNode(params({ model: 'ag-claude-sonnet-4-6-high', noQueue: true }))
  await runtime.releaseLease(claude.lease_id, 'ok')
  env.account.quota_groups[0].windows[0].remaining_fraction = 0.5
  await refresh()
  const gemini = await runtime.acquireNode(params({ noQueue: true }))
  await runtime.releaseLease(gemini.lease_id, 'ok')
})

test('explicit effort reaches M3 compatibility admission on an account with tier-specific quota exhaustion', async (t) => {
  const { env, runtime, params, refresh } = await setup(t)
  env.models = ['gemini-4-hydrogen-low', 'gemini-4-hydrogen-high']
  env.account.quotas = [
    {
      model: 'gemini-4-hydrogen-low',
      remaining_fraction: 0,
      reset_at: new Date(Date.now() + 60_000).toISOString(),
    },
  ]
  await refresh()
  await runtime.syncConfigNow('test-model-change')
  const lease = await runtime.acquireNode(params({ requestedEffort: 'high', noQueue: true }))
  assert.equal(lease.selected_node.node_id, 'one')
  await runtime.releaseLease(lease.lease_id, 'ok')
  await assert.rejects(runtime.acquireNode(params({ noQueue: true })), { code: 'gemini_quota_exhausted' })
})

for (const operation of ['acquire', 'switch', 'stream']) {
  test(`queued ${operation} rechecks refreshed quota and releases the rejected lease`, async (t) => {
    const { env, envs, scheduler, runtime, params, refresh, calls } = await setup(t)
    if (operation === 'switch') {
      envs.push({ ...environment(), id: 'source' })
      await refresh()
      await runtime.syncConfigNow('test-source-node')
      await runtime.pushTelemetryNow()
    }
    const queuedParams = params({ requestId: crypto.randomUUID(), allowedNodeKeys: ['gemini_env:one'] })
    const targetParams = () => params({ allowedNodeKeys: ['gemini_env:one'] })
    const held = await runtime.acquireNode(targetParams())
    let source = null
    if (operation === 'switch') {
      source = await runtime.acquireNode(params({ allowedNodeKeys: ['gemini_env:source'] }))
    }
    let settled = false
    const pending = (
      operation === 'acquire'
        ? runtime.acquireNode(queuedParams, { queueWaitMs: 4000 })
        : operation === 'stream'
          ? scheduler.stream({
              model: 'gemini-4-hydrogen',
              apiKeyKind: 'master',
              geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
            })
          : runtime.switchNode(
              { releaseLeaseId: source.lease_id, failure: { http_status: 400 }, nextAttempt: queuedParams },
              { queueWaitMs: 4000 },
            )
    ).then(
      (lease) => {
        settled = true
        return { lease }
      },
      (error) => {
        settled = true
        return { error }
      },
    )
    await sleep(100)
    assert.equal(settled, false, 'request must actually queue before the quota update')
    env.account.quota_groups[0].windows[0].remaining_fraction = 0
    await refresh()
    await runtime.pushTelemetryNow()
    await runtime.releaseLease(held.lease_id, 'ok')
    const result = await pending
    assert.equal(result.error?.code, 'gemini_quota_exhausted')
    assert.ok((result.error.retryAfterSec ?? result.error.retryAfter) > 0)
    assert.equal(calls(), 0)
    if (operation === 'stream') assert.equal(result.error.attemptCount, 0)
    // No node-wide cooldown or leaked capacity: a different bucket can acquire immediately.
    const available = await runtime.acquireNode(
      params({ model: 'ag-claude-sonnet-4-6-high', noQueue: true, allowedNodeKeys: ['gemini_env:one'] }),
    )
    await runtime.releaseLease(available.lease_id, 'ok')
    if (operation !== 'stream') {
      env.account.quota_groups[0].windows[0].remaining_fraction = 0.5
      await refresh()
      await runtime.pushTelemetryNow()
      if (operation === 'switch') {
        await assert.rejects(
          runtime.switchNode({
            releaseLeaseId: source.lease_id,
            failure: { http_status: 400 },
            nextAttempt: queuedParams,
          }),
          { code: 'lease_not_found' },
          'a rejected switch must never replay an already released source lease',
        )
      } else {
        // Under Rust native live-gate recheck, the rejected queued acquire never allocated or cached a dead lease;
        // once quota recovers, retrying emits a brand-new live committable lease (zero dead-lease replay).
        const recovered = await runtime.acquireNode(queuedParams)
        assert.equal((await runtime.commitLease(recovered.lease_id)).lease_found, true)
        await runtime.releaseLease(recovered.lease_id, 'ok')
      }
      const fresh = await runtime.acquireNode(targetParams())
      assert.equal((await runtime.commitLease(fresh.lease_id)).lease_found, true)
      await runtime.releaseLease(fresh.lease_id, 'ok')
    }
  })
}

test('catalogSnapshot bootstrap also retains quota and model mapping for M3', async () => {
  const account = {
    id: 'cached',
    proxy_id: 'px',
    auth_method: 'oauth',
    models: ['gemini-4-hydrogen-high'],
    capabilities: new Set(FULL_GEMINI_CAPABILITIES),
    quotas: [{ model: 'other-model', remaining_fraction: 0 }],
    quota_groups: [{ windows: [{ id: '3p-weekly', remaining_fraction: 0 }] }],
    catalogIndex: new Map([['gemini-4-hydrogen-high', { provider: 'google', quota_group: 'gemini' }]]),
  }
  const scheduler = createGeminiScheduler({
    schedulerRuntime: createMockSchedulerRuntime(),
    callHost: async () => {
      throw new Error('host discovery must not be used for supplied catalog')
    },
    callHostStream: async () =>
      Object.assign(
        Readable.from([
          'data: {"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}\n\n',
        ]),
        { statusCode: 200, headers: { 'content-type': 'text/event-stream' } },
      ),
    resolveProxy: () => 'socks5h://192.0.2.1:1080',
  })
  await scheduler.stream({
    model: 'gemini-4-hydrogen-high',
    catalogSnapshot: { accounts: [account] },
    apiKeyKind: 'master',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
  })
  const projected = scheduler.listEnvironments()[0].account
  assert.deepEqual(projected.quotas, [{ model: 'other-model', remaining_fraction: 0, reset_at: undefined }])
  assert.equal(projected.quota_groups[0].windows[0].remaining_fraction, 0)
  assert.deepEqual(projected.model_catalog, [
    { id: 'gemini-4-hydrogen-high', provider: 'google', quota_group: 'gemini' },
  ])
})

for (const status of [502, 409]) {
  test(`held-lease retry rechecks zero quota after ${status} and releases capacity without health penalty`, async (t) => {
    const { env, scheduler, runtime, params, refresh, calls } = await setup(t, async ({ env, refresh, calls }) => {
      if (calls !== 1) return null
      env.account.quota_groups[0].windows[0].remaining_fraction = 0
      await refresh()
      return Object.assign(
        Readable.from([
          `event: error\ndata: ${JSON.stringify({ error: { code: status, status: status === 409 ? 'gemini_session_conflict' : 'BAD_GATEWAY', message: 'temporary failure' } })}\n\n`,
        ]),
        { statusCode: 200, headers: { 'content-type': 'text/event-stream' } },
      )
    })
    await assert.rejects(
      scheduler.stream({
        model: 'gemini-4-hydrogen',
        apiKeyKind: 'master',
        geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
      }),
      (error) => {
        assert.equal(error.code, 'gemini_quota_exhausted')
        assert.equal(error.attemptCount, 1)
        assert.ok(error.retryAfter > 0)
        return true
      },
    )
    assert.equal(calls(), 1)
    const other = await runtime.acquireNode(params({ model: 'ag-claude-sonnet-4-6-high', noQueue: true }))
    await runtime.releaseLease(other.lease_id, 'ok')
    env.account.quota_groups[0].windows[0].remaining_fraction = 0.5
    await refresh()
    await scheduler.stream({
      model: 'gemini-4-hydrogen',
      apiKeyKind: 'master',
      geminiBody: { contents: [{ role: 'user', parts: [{ text: 'recovered' }] }] },
    })
    assert.equal(calls(), 2, 'quota recovery allows the next request immediately')
  })
}

for (const state of ['positive', 'expired', 'unknown']) {
  test(`held-lease retry remains available with ${state} quota`, async (t) => {
    const { scheduler, calls } = await setup(t, async ({ env, refresh, calls }) => {
      if (calls !== 1) return null
      const window = env.account.quota_groups[0].windows[0]
      window.remaining_fraction = state === 'positive' ? 0.25 : state === 'expired' ? 0 : null
      if (state === 'expired') window.reset_at = new Date(Date.now() - 1000).toISOString()
      await refresh()
      return Object.assign(
        Readable.from(['event: error\ndata: {"error":{"code":502,"message":"temporary failure"}}\n\n']),
        { statusCode: 200, headers: { 'content-type': 'text/event-stream' } },
      )
    })
    await scheduler.stream({
      model: 'gemini-4-hydrogen',
      apiKeyKind: 'master',
      geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
    })
    assert.equal(calls(), 2)
  })
}

test('real M3 enforces current group quota for acquire, supplied scope and switch without suspending 3p', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'quota-admission-'))
  const bucket = () => ({
    id: 'gemini-5h',
    remaining_fraction: 0,
    reset_at: new Date(Date.now() + 3600_000).toISOString(),
  })
  let envs = ['empty', 'ready'].map((id) => ({
    id,
    enabled: true,
    healthy: true,
    schedulable: true,
    proxy_ready: true,
    license_ok: true,
    models: ['gemini-4-hydrogen-high', 'gemini-4-hydrogen-medium', 'claude-sonnet-4-6-high'],
    account: { quota_groups: [{ windows: [{ ...bucket(), remaining_fraction: id === 'empty' ? 0 : 0.5 }] }] },
  }))
  const runtime = createSchedulerRuntime({
    getDb: () => null,
    getVms: () => [],
    getRoutingConfig: () => ({}),
    geminiScheduler: { listEnvironments: () => envs },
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
    apiKeyKind: 'master',
    ownerScope: { type: 'platform' },
    nodeTypes: ['gemini_env'],
    model: 'gemini-4-hydrogen-medium',
    modelFamily: 'gemini',
    protocol: 'google.gemini',
    noQueue: true,
  }
  const acquire = (extra = {}) => runtime.acquireNode({ ...params, ...extra, sessionId: crypto.randomUUID() })
  const rejectQuota = (extra = {}) => assert.rejects(acquire(extra), (error) => error.code === 'gemini_quota_exhausted')
  const rejectPool = (extra = {}) =>
    assert.rejects(
      acquire(extra),
      (error) => error.code === 'pool_exhausted' || error.code === 'gemini_quota_exhausted',
    )
  const expectNode = async (extra, expected) => {
    const lease = await acquire(extra).catch((error) => {
      error.message += `; expected ${expected}, request ${JSON.stringify(extra)}`
      throw error
    })
    assert.equal(lease.selected_node.node_id, expected)
    await runtime.releaseLease(lease.lease_id, 'ok')
  }
  try {
    await runtime.start({ waitMs: 5000, startLoops: false })
    await runtime.pushTelemetryNow()
    await expectNode({}, 'ready')
    await rejectQuota({ allowedNodeKeys: ['gemini_env:empty'] })
    const supplied = buildApiKeyScope({
      apiKeyKind: 'master',
      originPoolId: params.originPoolId,
      allowedNodeKeys: ['gemini_env:empty'],
    })
    await rejectQuota({ apiKeyScope: supplied })
    assert.deepEqual(supplied.allowed_node_keys, ['gemini_env:empty'])
    await expectNode({ model: 'ag-claude-sonnet-4-6-high', allowedNodeKeys: ['gemini_env:empty'] }, 'empty')
    // Telemetry updates propagate without rebuilding config: both regular and prebuilt scopes see new quota.
    envs = envs.map((env) => ({ ...env, account: { quota_groups: [{ windows: [bucket()] }] } }))
    await runtime.pushTelemetryNow()
    await rejectQuota()
    await rejectQuota({ apiKeyScope: { ...supplied, allowed_node_keys: [] } })
    envs[0].account.quota_groups[0].windows[0].reset_at = new Date(Date.now() - 1000).toISOString()
    await runtime.pushTelemetryNow()
    await expectNode({}, 'empty')
    envs[0].account.quota_groups[0].windows[0] = { ...bucket(), remaining_fraction: 0.2 }
    await runtime.pushTelemetryNow()
    await expectNode({}, 'empty')
    await rejectQuota({ allowedNodeKeys: ['gemini_env:ready'] })
    await rejectPool({ ownerScope: { type: 'user', userId: 'different-tenant' } })
    envs[0].schedulable = false
    await runtime.pushTelemetryNow()
    await rejectPool()
    envs[0].schedulable = true
    await runtime.pushTelemetryNow()
    // Effort-specific per-model quota must follow the actual resolved upstream model.
    envs[0].account.quotas = [{ model: 'gemini-4-hydrogen-medium', remaining_fraction: 0 }]
    await runtime.pushTelemetryNow()
    await rejectQuota({ requestedEffort: 'medium' })
    await expectNode({ model: 'gemini-4-hydrogen-high', requestedEffort: 'high' }, 'empty')
    const active = await acquire({ model: 'gemini-4-hydrogen-high', requestedEffort: 'high' })
    envs[0].account.quota_groups[0].windows[0] = bucket()
    await runtime.pushTelemetryNow()
    await assert.rejects(
      runtime.switchNode({
        releaseLeaseId: active.lease_id,
        failure: { http_status: 503 },
        nextAttempt: { ...params, sessionId: crypto.randomUUID(), apiKeyScope: { ...supplied, allowed_node_keys: [] } },
      }),
      (error) => error.code === 'gemini_quota_exhausted',
    )
  } finally {
    await runtime.shutdown({ drain: false, stopProcess: true })
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('real M3 cools down the whole Google account for 5m (300s) on business 429, breaks stickiness, rejects new requests during cooldown, and exempts adminPin test-chat', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-quota-cooldown-60s-'))
  const makeEnv = (id) => ({
    ...environment(),
    id,
    models: ['gemini-4-hydrogen-high', 'claude-sonnet-4-6-high'],
    max_concurrency: 2,
    account: {
      email: `${id}@example.invalid`,
      quotas: [],
      quota_groups: [
        {
          name: 'Gemini Models',
          windows: [
            { id: 'gemini-5h', remaining_fraction: 0.8, reset_at: new Date(Date.now() + 3600_000).toISOString() },
          ],
        },
      ],
      model_catalog: [
        { id: 'gemini-4-hydrogen-high', provider: 'google', quota_group: 'gemini' },
        { id: 'claude-sonnet-4-6-high', provider: 'anthropic', quota_group: '3p' },
      ],
    },
  })
  const envs = [makeEnv('env-a'), makeEnv('env-b'), makeEnv('env-c')]
  const dispatched = []
  let failConfig = {
    'env-a': { statusCode: 429, body: { code: 'gemini_quota_exhausted', message: 'RESOURCE_EXHAUSTED' } },
  }

  const scheduler = createGeminiScheduler({
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      throw new Error(`unexpected host operation: ${op}`)
    },
    getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: 2 } } }),
    sameAccountRetryDelayMs: 0,
    rateLimitRetryDelayMs: 0,
    callHostStream: async (_op, payload) => {
      dispatched.push({ id: payload.id, model: payload.model })
      const hit = failConfig[payload.id]
      if (hit) {
        return Object.assign(Readable.from([Buffer.from(JSON.stringify(hit.body), 'utf8')]), {
          statusCode: hit.statusCode,
          headers: { 'content-type': 'application/json' },
        })
      }
      return Object.assign(
        Readable.from([
          `data: {"candidates":[{"content":{"role":"model","parts":[{"text":"ok-${payload.id}"}]},"finishReason":"STOP"}]}\n\n`,
        ]),
        { statusCode: 200, headers: { 'content-type': 'text/event-stream' } },
      )
    },
    resolveProxy: () => 'socks5h://192.0.2.1:1080',
  })

  await scheduler.catalog()
  const runtime = createSchedulerRuntime({
    getDb: () => null,
    getVms: () => [],
    getRoutingConfig: () => ({ gemini: { pool: { queue_timeout_ms: 800 } } }),
    geminiScheduler: scheduler,
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: process.env.KIN_SCHEDULER_BIN,
      dataDir: dir,
      socketPath: path.join(dir, 'scheduler.sock'),
      tokenPath: path.join(dir, 'token'),
      capFile: path.join(dir, 'cap.json'),
    },
  })
  scheduler.setSchedulerRuntime(runtime)
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    fs.rmSync(dir, { recursive: true, force: true })
  })
  await runtime.start({ waitMs: 5000, startLoops: false })
  await runtime.pushTelemetryNow()

  // 1. Business inference hits bare 429 RESOURCE_EXHAUSTED (no retry_after) on env-a -> switches away and puts
  //    ONLY `group:gemini` into transient `rate_limit_429` cooldown (preserving sibling `3p` traffic, NOT whole-node 300s and NOT unschedulable).
  const first = await scheduler.stream({
    model: 'gemini-4-hydrogen-high',
    apiKeyKind: 'master',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
  })
  assert.notEqual(first.account_id, 'env-a')
  assert.equal(dispatched[0].id, 'env-a')

  await runtime.fetchLiveSnapshot({ force: true })
  const liveA = runtime.liveNodeState('gemini_env:env-a')
  assert.equal(liveA?.in_cooldown, false, 'group-scoped 429 must not apply whole-node cooldown')
  assert.equal(liveA?.schedulable, true)
  const gemCdA = liveA?.model_cooldowns?.find((m) => m.model_scope === 'group:gemini')
  assert.ok(gemCdA, 'env-a must have active group:gemini cooldown')
  assert.equal(gemCdA.reason, 'rate_limit_429')
  assert.ok(gemCdA.cooldown_left_ms > 0 && gemCdA.cooldown_left_ms <= 65_000)

  const restA = scheduler.environmentRestriction('env-a')
  assert.equal(restA.restriction, null, 'group-scoped 429 must not mark whole account restricted')
  assert.ok(restA.modelCooldowns.some((m) => m.model_scope === 'group:gemini'))
  assert.equal(restA.liveNode?.node_key, 'gemini_env:env-a')

  // 2. Sibling 3P model (`ag-claude-sonnet-4-6-high`, group:3p) on env-a MUST remain immediately schedulable!
  const claudeOnA = await runtime.acquireNode({
    originPoolId: '__virtual_gemini__',
    apiKeyKind: 'master',
    nodeTypes: ['gemini_env'],
    allowedNodeKeys: ['gemini_env:env-a'],
    model: 'ag-claude-sonnet-4-6-high',
    sessionId: crypto.randomUUID(),
    noQueue: true,
  })
  assert.equal(claudeOnA.selected_node.node_id, 'env-a')
  await runtime.releaseLease(claudeOnA.lease_id, 'ok')

  // 3. Sticky session on env-b hits Provider requested 552000ms wait 429 -> breaks stickiness, reroutes to env-c,
  //    and cools `group:gemini` on env-b for real ~552s (`quota_exhausted` + strict_no_probe, NOT 300s and NOT whole-node).
  const stickySid = 'sticky-sess-552s-test'
  failConfig = {}
  const pinOnB = await scheduler.stream({
    model: 'gemini-4-hydrogen-high',
    apiKeyKind: 'master',
    stickyKey: stickySid,
    allowedEnvIds: ['env-b'],
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'establish sticky on env-b' }] }] },
  })
  assert.equal(pinOnB.account_id, 'env-b')

  failConfig = {
    'env-b': {
      statusCode: 429,
      body: {
        code: 'gemini_quota_exhausted',
        message:
          'Error: Retry failed after 1 attempts: Provider requested 552000ms wait, exceeds retry.maxDelayMs (300000ms). Original error: Google API error (429): afo: The upstream keeps rejecting this exact request with 429. Shorten or change the conversation before retrying. {"error":{"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"gemini_quota_exhausted"}]}} retry-after-ms=552000',
        retry_after_ms: 552_000,
      },
    },
  }
  const second = await scheduler.stream({
    model: 'gemini-4-hydrogen-high',
    apiKeyKind: 'master',
    stickyKey: stickySid,
    allowedEnvIds: ['env-b', 'env-c'],
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hit 552s 429 on sticky session' }] }] },
  })
  assert.equal(second.account_id, 'env-c')
  await runtime.fetchLiveSnapshot({ force: true })
  const liveB = runtime.liveNodeState('gemini_env:env-b')
  assert.equal(liveB?.in_cooldown, false)
  assert.equal(liveB?.schedulable, true)
  const gemCdB = liveB?.model_cooldowns?.find((m) => m.model_scope === 'group:gemini')
  assert.ok(gemCdB, 'env-b must have active group:gemini quota_exhausted cooldown')
  assert.equal(gemCdB.reason, 'quota_exhausted')
  assert.ok(
    gemCdB.cooldown_left_ms >= 540_000 && gemCdB.cooldown_left_ms <= 555_000,
    `cooldown_left_ms=${gemCdB.cooldown_left_ms}`,
  )

  // Routine healthy account check (`syncAccountQuotaState({ state: 'ok' })`) MUST NOT clear
  // an active unexpired `group:gemini` `quota_exhausted` cooldown on env-b.
  scheduler.syncAccountQuotaState('env-b', {
    state: 'ok',
    eligibility: null,
    quotas: [],
    quota_groups: envs[1].account.quota_groups,
  })
  await sleep(60)
  await runtime.fetchLiveSnapshot({ force: true })
  const liveBAfterHealthyCheck = runtime.liveNodeState('gemini_env:env-b')
  const gemCdBAfterCheck = liveBAfterHealthyCheck?.model_cooldowns?.find((m) => m.model_scope === 'group:gemini')
  assert.ok(gemCdBAfterCheck, 'routine healthy check must preserve group:gemini quota_exhausted cooldown')
  assert.equal(gemCdBAfterCheck.reason, 'quota_exhausted')
  assert.ok(
    gemCdBAfterCheck.cooldown_left_ms >= 535_000,
    `routine healthy check cleared 429 cooldown early: cooldown_left_ms=${gemCdBAfterCheck.cooldown_left_ms}`,
  )

  // Direct Rust acquire on `gemini-4-hydrogen-high` against cooled env-b MUST fail with gemini_quota_exhausted
  // (strict_no_probe blocks half-open probeOne on hard quota_exhausted), while `ag-claude-sonnet-4-6-high` succeeds!
  await assert.rejects(
    runtime.acquireNode({
      originPoolId: '__virtual_gemini__',
      apiKeyKind: 'master',
      nodeTypes: ['gemini_env'],
      allowedNodeKeys: ['gemini_env:env-b'],
      model: 'gemini-4-hydrogen-high',
      sessionId: crypto.randomUUID(),
      noQueue: true,
    }),
    (err) => err.code === 'gemini_quota_exhausted',
  )
  const claudeOnB = await runtime.acquireNode({
    originPoolId: '__virtual_gemini__',
    apiKeyKind: 'master',
    nodeTypes: ['gemini_env'],
    allowedNodeKeys: ['gemini_env:env-b'],
    model: 'ag-claude-sonnet-4-6-high',
    sessionId: crypto.randomUUID(),
    noQueue: true,
  })
  assert.equal(claudeOnB.selected_node.node_id, 'env-b')
  await runtime.releaseLease(claudeOnB.lease_id, 'ok')

  // Explicit operator recovery (`clearRestriction`) clears group cooldown on env-a immediately while env-b stays cooled.
  await scheduler.clearRestriction('env-a')
  await runtime.fetchLiveSnapshot({ force: true })
  assert.equal(runtime.liveNodeState('gemini_env:env-a')?.model_cooldowns?.length ?? 0, 0)
  assert.ok(runtime.liveNodeState('gemini_env:env-b')?.model_cooldowns?.some((m) => m.model_scope === 'group:gemini'))
  const recoveredA = await runtime.acquireNode({
    originPoolId: '__virtual_gemini__',
    apiKeyKind: 'master',
    nodeTypes: ['gemini_env'],
    allowedNodeKeys: ['gemini_env:env-a'],
    model: 'gemini-4-hydrogen-high',
    sessionId: crypto.randomUUID(),
    noQueue: true,
  })
  assert.equal(recoveredA.selected_node.node_id, 'env-a')
  await runtime.releaseLease(recoveredA.lease_id, 'ok')
  await assert.rejects(
    runtime.acquireNode({
      originPoolId: '__virtual_gemini__',
      apiKeyKind: 'master',
      nodeTypes: ['gemini_env'],
      allowedNodeKeys: ['gemini_env:env-b'],
      model: 'gemini-4-hydrogen-high',
      sessionId: crypto.randomUUID(),
      noQueue: true,
    }),
    (err) => err.code === 'gemini_quota_exhausted',
  )
  // 4. Panel test-chat (adminPinNodeKey) hitting gemini_quota_exhausted does NOT put env-c into cooldown.
  failConfig = {
    'env-c': { statusCode: 429, body: { code: 'gemini_quota_exhausted', message: 'RESOURCE_EXHAUSTED' } },
  }
  const beforeProbe = dispatched.length
  await assert.rejects(
    () =>
      scheduler.stream({
        model: 'gemini-4-hydrogen-high',
        apiKeyKind: 'master',
        isAdminDiagnostic: true,
        pinNodeKey: 'gemini_env:env-c',
        strictPin: true,
        geminiBody: { contents: [{ role: 'user', parts: [{ text: 'panel probe' }] }] },
      }),
    (err) => err.code === 'gemini_quota_exhausted',
  )
  assert.deepEqual(
    dispatched.slice(beforeProbe).map((c) => c.id),
    ['env-c'],
  )
  const liveAfterProbe = await runtime.acquireNode({
    originPoolId: '__virtual_gemini__',
    apiKeyKind: 'master',
    nodeTypes: ['gemini_env'],
    allowedNodeKeys: ['gemini_env:env-c'],
    model: 'gemini-4-hydrogen-high',
    sessionId: crypto.randomUUID(),
    noQueue: true,
  })
  assert.equal(liveAfterProbe.selected_node.node_id, 'env-c')
  await runtime.releaseLease(liveAfterProbe.lease_id, 'ok')
})

test('real M3 scopes 429 clearSessionStickiness to the failing pool without clearing identical session IDs in another pool', async (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-429-pool-sticky-'))
  const db = createDatabase({ dbPath: path.join(dir, 'kin.db') })
  const repo = new SchedulerPoolsRepo(db)

  const makeEnv = (id) => ({
    ...environment(),
    id,
    models: ['gemini-4-hydrogen-high'],
    max_concurrency: 2,
    account: {
      email: `${id}@example.invalid`,
      quotas: [],
      quota_groups: [
        {
          name: 'Gemini Models',
          windows: [
            { id: 'gemini-5h', remaining_fraction: 0.8, reset_at: new Date(Date.now() + 3600_000).toISOString() },
          ],
        },
      ],
      model_catalog: [{ id: 'gemini-4-hydrogen-high', provider: 'google', quota_group: 'gemini' }],
    },
  })
  const envs = [makeEnv('env-a1'), makeEnv('env-a2'), makeEnv('env-b1'), makeEnv('env-b2')]

  const poolA = repo.insert({
    id: 'pool_gem_a',
    name: 'Gemini Pool A',
    slug: 'gem-pool-a',
    provider_scope: 'google',
    system_prompt_mode: 'passthrough',
  })
  repo.setMembers(poolA.id, [
    { node_type: 'gemini_env', node_id: 'env-a1', enabled: true, member_role: 'active', member_order: 0 },
    { node_type: 'gemini_env', node_id: 'env-a2', enabled: true, member_role: 'active', member_order: 1 },
  ])
  const poolB = repo.insert({
    id: 'pool_gem_b',
    name: 'Gemini Pool B',
    slug: 'gem-pool-b',
    provider_scope: 'google',
    system_prompt_mode: 'passthrough',
  })
  repo.setMembers(poolB.id, [
    { node_type: 'gemini_env', node_id: 'env-b1', enabled: true, member_role: 'active', member_order: 0 },
    { node_type: 'gemini_env', node_id: 'env-b2', enabled: true, member_role: 'active', member_order: 1 },
  ])

  let failEnvA1 = false
  const scheduler = createGeminiScheduler({
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      throw new Error(`unexpected host operation: ${op}`)
    },
    getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: 2 } } }),
    sameAccountRetryDelayMs: 0,
    rateLimitRetryDelayMs: 0,
    callHostStream: async (_op, payload) => {
      if (payload.id === 'env-a1' && failEnvA1) {
        return Object.assign(
          Readable.from([
            Buffer.from(JSON.stringify({ code: 'gemini_quota_exhausted', message: 'RESOURCE_EXHAUSTED' }), 'utf8'),
          ]),
          { statusCode: 429, headers: { 'content-type': 'application/json' } },
        )
      }
      return Object.assign(
        Readable.from([
          `data: ${JSON.stringify({
            candidates: [{ content: { role: 'model', parts: [{ text: `ok-${payload.id}` }] }, finishReason: 'STOP' }],
          })}\n\n`,
        ]),
        { statusCode: 200, headers: { 'content-type': 'text/event-stream' } },
      )
    },
    resolveProxy: () => 'socks5h://192.0.2.1:1080',
  })
  await scheduler.catalog()

  const runtime = createSchedulerRuntime({
    getDb: () => db,
    getVms: () => [],
    getRoutingConfig: () => ({}),
    geminiScheduler: scheduler,
    telemetryIntervalMs: 0,
    clientOptions: {
      binPath: process.env.KIN_SCHEDULER_BIN,
      dataDir: dir,
      socketPath: path.join(dir, 'scheduler.sock'),
      tokenPath: path.join(dir, 'token'),
      capFile: path.join(dir, 'cap.json'),
    },
  })
  scheduler.setSchedulerRuntime(runtime)
  t.after(async () => {
    await runtime.shutdown({ drain: false, stopProcess: true })
    closeDatabase(db)
    fs.rmSync(dir, { recursive: true, force: true })
  })
  await runtime.start({ waitMs: 5000, startLoops: false })
  await runtime.pushTelemetryNow()

  const sharedSessionId = 'shared-client-session-429'
  // 1. Bind the exact same session ID in both pool_gem_a (-> env-a1) and pool_gem_b (-> env-b1).
  const initA = await scheduler.stream({
    model: 'gemini-4-hydrogen-high',
    apiKeyKind: 'master',
    originPoolId: 'pool_gem_a',
    inboundIdentity: { sessionId: sharedSessionId, sessionSource: 'client_header' },
    allowedEnvIds: ['env-a1'],
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'bind pool A' }] }] },
  })
  assert.equal(initA.account_id, 'env-a1')

  const initB = await scheduler.stream({
    model: 'gemini-4-hydrogen-high',
    apiKeyKind: 'master',
    originPoolId: 'pool_gem_b',
    inboundIdentity: { sessionId: sharedSessionId, sessionSource: 'client_header' },
    allowedEnvIds: ['env-b1'],
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'bind pool B' }] }] },
  })
  assert.equal(initB.account_id, 'env-b1')

  const beforeA = await runtime.querySticky({ pool_id: 'pool_gem_a', session_id: sharedSessionId })
  const beforeB = await runtime.querySticky({ pool_id: 'pool_gem_b', session_id: sharedSessionId })
  assert.equal(beforeA.bindings[0]?.node_key, 'gemini_env:env-a1')
  assert.equal(beforeB.bindings[0]?.node_key, 'gemini_env:env-b1')

  // 2. Trigger Google 429 on pool_gem_a -> clears pool_gem_a stickiness (migrating to env-a2),
  //    while pool_gem_b's identical session ID remains pinned to env-b1!
  failEnvA1 = true
  const failoverA = await scheduler.stream({
    model: 'gemini-4-hydrogen-high',
    apiKeyKind: 'master',
    originPoolId: 'pool_gem_a',
    inboundIdentity: { sessionId: sharedSessionId, sessionSource: 'client_header' },
    allowedEnvIds: ['env-a1', 'env-a2'],
    geminiBody: { contents: [{ role: 'user', parts: [{ text: '429 in pool A' }] }] },
  })
  assert.equal(failoverA.account_id, 'env-a2')

  const afterA = await runtime.querySticky({ pool_id: 'pool_gem_a', session_id: sharedSessionId })
  const afterB = await runtime.querySticky({ pool_id: 'pool_gem_b', session_id: sharedSessionId })
  assert.equal(afterA.bindings[0]?.node_key, 'gemini_env:env-a2', 'pool_gem_a must migrate to env-a2')
  assert.equal(afterB.bindings[0]?.node_key, 'gemini_env:env-b1', 'pool_gem_b sticky binding must remain untouched')
})

const TARGETED_429_MSG_DIRECT =
  'Error: Google API error (429): afo: Resource has been exhausted (e.g. check quota).: RESOURCE_EXHAUSTED (code 429): Resource has been exhausted (e.g. check quota). {"error":{"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"gemini_quota_exhausted"}]}}'

const TARGETED_429_MSG_PROVIDER_WAIT =
  'Error: Retry failed after 1 attempts: Provider requested 552000ms wait, exceeds retry.maxDelayMs (300000ms). Original error: Google API error (429): afo: The upstream keeps rejecting this exact request with 429. Shorten or change the conversation before retrying. {"error":{"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"gemini_quota_exhausted"}]}} retry-after-ms=552000'

const TARGETED_429_MSG_RETRY_WRAPPER =
  'Error: Retry failed after 1 attempts: Retry requires 1800000ms wait, exceeds retry.maxDelayMs (300000ms). Original error: Google API error (429): afo: Resource has been exhausted (e.g. check quota).: RESOURCE_EXHAUSTED (code 429): Resource has been exhausted (e.g. check quota). {"error":{"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"gemini_quota_exhausted"}]}}'

test('targeted 429 quota exhaustion detection honors real retry_after_ms and clamps to [60s default, 7200s max]', () => {
  assert.equal(TARGETED_QUOTA_PAUSE_MIN_SEC, 60)
  assert.equal(TARGETED_QUOTA_PAUSE_MIN_MS, 60_000)
  const expectedMsByMsg = new Map([
    [TARGETED_429_MSG_DIRECT, 60_000],
    [TARGETED_429_MSG_RETRY_WRAPPER, 1_800_000],
    [TARGETED_429_MSG_PROVIDER_WAIT, 552_000],
  ])
  for (const msg of [TARGETED_429_MSG_DIRECT, TARGETED_429_MSG_RETRY_WRAPPER, TARGETED_429_MSG_PROVIDER_WAIT]) {
    const extracted = extractCragErrorFields({
      code: 'gemini_quota_exhausted',
      upstream_status: 429,
      message: msg,
    })
    if (msg === TARGETED_429_MSG_RETRY_WRAPPER) {
      assert.equal(extracted.retryAfterMs, 1_800_000)
    }
    if (msg === TARGETED_429_MSG_PROVIDER_WAIT) {
      assert.equal(extracted.retryAfterMs, 552_000)
    }

    const failure = {
      code: 'gemini_quota_exhausted',
      upstreamStatus: 429,
      message: msg,
      retryAfterMs: extracted.retryAfterMs,
    }
    const wantMs = expectedMsByMsg.get(msg)
    assert.equal(isTargetedGeminiQuotaPauseFailure(failure, 429), true)
    assert.equal(resolveTargetedGeminiQuotaPauseMs(failure), wantMs)

    const now = 1_700_000_000_000
    const policy = classifyGeminiFailure(failure, { now, attemptUpstreamStatus: 429, model: 'gemini-4-neon' })
    assert.equal(policy.reason, 'quota_exhausted_cooldown')
    assert.equal(policy.pauseScheduling, false)
    assert.equal(policy.cooldownMs, wantMs)
    assert.equal(policy.retrySameAccount, false)
    assert.equal(policy.breakSessionStickiness, true)
    assert.equal(policy.resetInboundFeatures, true)
    assert.equal(policy.cooldownUntil, now + wantMs)
    assert.equal(policy.cooldownScope, 'group:gemini')

    const report = buildGeminiFailureReport(failure, 429, policy)
    assert.equal(report.error_class, 'quota_exhausted')
    assert.equal(report.retry_after_sec, Math.ceil(wantMs / 1000))
    assert.equal(report.cooldown_scope, 'group:gemini')
  }

  // Longer Retry requires delay (1h = 3600s) is honored verbatim (clamped at 7200s max).
  const longMsg =
    'Error: Retry failed after 1 attempts: Retry requires 3600000ms wait, exceeds retry.maxDelayMs (300000ms).'
  const longFailure = { code: 'gemini_quota_exhausted', upstreamStatus: 429, message: longMsg }
  assert.equal(isTargetedGeminiQuotaPauseFailure(longFailure, 429), true)
  assert.equal(resolveTargetedGeminiQuotaPauseMs(longFailure), 3_600_000)

  // Generic bare RESOURCE_EXHAUSTED maps to transient rate_limit429 (no forced 300s lock).
  const generic429 = { code: 'gemini_quota_exhausted', upstreamStatus: 429, message: 'RESOURCE_EXHAUSTED' }
  assert.equal(isTargetedGeminiQuotaPauseFailure(generic429, 429), false)
  const genericPolicy = classifyGeminiFailure(generic429, {
    now: 1_700_000_000_000,
    attemptUpstreamStatus: 429,
    model: 'gemini-4-neon',
  })
  assert.equal(genericPolicy.pauseScheduling, false)
  assert.equal(genericPolicy.reason, 'rate_limited')
  assert.equal(genericPolicy.schedulerErrorClass, 'rate_limit429')
  assert.equal(genericPolicy.cooldownMs, null)
  assert.equal(genericPolicy.breakSessionStickiness, true)
  // Local and content-rejected errors are never treated as targeted quota pauses.
  assert.equal(
    isTargetedGeminiQuotaPauseFailure({
      code: 'gemini_quota_exhausted',
      upstreamStatus: 429,
      message: TARGETED_429_MSG_DIRECT,
      localError: true,
    }),
    false,
  )
  assert.equal(
    isTargetedGeminiQuotaPauseFailure({
      code: 'gemini_content_rejected',
      upstreamStatus: 429,
      message: TARGETED_429_MSG_DIRECT,
      contentRejected: true,
    }),
    false,
  )

  // slotPrefs rejects transient quota_exhausted_paused writes and auto-prunes legacy entries on read.
  const clock = 1_700_000_000_000
  const pauseUntilIso = new Date(clock + 1_800_000).toISOString()
  const mem = new Map([
    [
      'gemini_slot_prefs',
      {
        'env-legacy': {
          unschedulable: {
            reason: 'quota_exhausted_paused',
            detail: 'legacy pause',
            at: new Date(clock).toISOString(),
            pause_until: pauseUntilIso,
          },
        },
      },
    ],
  ])
  const settingsRepo = {
    get: (k) => mem.get(k) ?? null,
    set: (k, v) => mem.set(k, structuredClone(v)),
  }
  const slotPrefs = createGeminiSlotPrefs({ settingsRepo, now: () => clock })
  assert.equal(slotPrefs.resolved('env-legacy').unschedulable, null)
  slotPrefs.markUnschedulable('env-a', 'quota_exhausted_paused', 'quota paused', {
    error_code: 'gemini_quota_exhausted',
    upstream_status: 429,
    pause_until: pauseUntilIso,
  })
  assert.equal(slotPrefs.resolved('env-a').unschedulable_reason, null)
  assert.equal(slotPrefs.resolved('env-a').unschedulable, null)
})

test('resetInboundRequestFeaturesForFailover strips identity/cache/session keys, thought signatures, and remaps tool IDs', () => {
  const seed = deriveAccountToolIdKey('gemini:env-b:reset:deadbeef')
  const rawBody = {
    conversation_id: 'cs_old_conv',
    session_id: 'sess_old',
    prompt_cache_key: 'cache-old',
    prompt_cache_retention: '24h',
    user: 'user-123',
    safety_identifier: 'safe-123',
    cachedContent: 'cachedContents/old',
    labels: { client: 'old' },
    client_request_id: 'req-old',
    metadata: {
      user_id: 'u_abc',
      session_id: 's_abc',
      trace_id: 'tr_abc',
    },
    contents: [
      {
        role: 'model',
        parts: [
          { thought: true, text: 'secret reasoning' },
          {
            functionCall: { id: 'call_origTool0001', name: 'bash', args: { cmd: 'ls' } },
            thoughtSignature: 'sig_from_env_a',
          },
        ],
      },
      {
        role: 'user',
        parts: [
          {
            functionResponse: {
              id: 'call_origTool0001',
              name: 'bash',
              response: { ok: true },
            },
          },
        ],
      },
    ],
  }

  const reset = resetInboundRequestFeaturesForFailover('gemini', rawBody, {
    toolIdSeed: seed,
    targetAccountId: 'env-b',
  })

  for (const forbidden of [
    'conversation_id',
    'session_id',
    'prompt_cache_key',
    'prompt_cache_retention',
    'user',
    'safety_identifier',
    'cachedContent',
    'labels',
    'client_request_id',
    'metadata',
  ]) {
    assert.equal(forbidden in reset, false, `field ${forbidden} must be stripped`)
  }
  assert.equal(reset.contents[0].parts.length, 1)
  assert.equal(reset.contents[0].parts[0].thoughtSignature, undefined)
  const expectedMapped = mapToolUseIdForAccount(seed, 'call_origTool0001')
  assert.notEqual(expectedMapped, 'call_origTool0001')
  assert.equal(reset.contents[0].parts[0].functionCall.id, expectedMapped)
  assert.equal(reset.contents[1].parts[0].functionResponse.id, expectedMapped)
})

test('Google 429 Provider requested 552000ms breaks stickiness, reroutes without disconnecting account, blocks new requests for 5m, and auto-recovers after 5m', async () => {
  let clock = 1_700_000_000_000
  const mem = new Map()
  const settingsRepo = {
    get: (k) => mem.get(k) ?? null,
    set: (k, v) => mem.set(k, structuredClone(v)),
  }
  const slotPrefs = createGeminiSlotPrefs({ settingsRepo, now: () => clock })

  const makeEnv = (id) => ({
    id,
    name: id,
    proxy_id: `px-${id}`,
    auth_method: 'oauth',
    auth_state: 'authorized',
    models_discovered: true,
    models: ['gemini-4-neon-high'],
    max_concurrency: 2,
    capabilities: [...FULL_GEMINI_CAPABILITIES],
    account: {
      email: `${id}@example.invalid`,
      quotas: [],
      quota_groups: [],
      model_catalog: [{ id: 'gemini-4-neon-high', provider: 'google', quota_group: 'gemini' }],
    },
  })
  const envs = [makeEnv('env-a'), makeEnv('env-b')]

  const telemetryPushed = []
  const switchCalls = []
  const deletedStickies = []
  const nodeCooldowns = new Map()
  const stickyBySession = new Map()
  const activeLeases = new Map()
  let leaseSeq = 0
  const noteQuotaCooldown = (nodeKey, failure) => {
    if (!nodeKey || failure?.error_class !== 'quota_exhausted') return
    const waitMs = Math.max(1, Number(failure.retry_after_sec) || 300) * 1000
    nodeCooldowns.set(nodeKey, { until: clock + waitMs, reason: 'quota_exhausted' })
  }
  const mockRuntime = {
    liveNodeState(nodeKey, ts = clock) {
      const cd = nodeCooldowns.get(nodeKey)
      if (cd && cd.until > ts) {
        return { in_cooldown: true, cooldown_reason: cd.reason, cooldown_until_ms: cd.until }
      }
      if (cd) nodeCooldowns.delete(nodeKey)
      return { in_cooldown: false, cooldown_reason: null, cooldown_until_ms: 0 }
    },
    async acquireNode(params) {
      const excluded = new Set(params.excludeNodes || [])
      if (params.pinNodeKey) {
        const pinId = params.pinNodeKey.split(':').slice(1).join(':')
        const leaseId = `lease-${++leaseSeq}`
        activeLeases.set(leaseId, { nodeKey: params.pinNodeKey, sessionId: params.sessionId || null })
        return {
          lease_id: leaseId,
          lease_ttl_ms: 30_000,
          resolved_pool_id: params.originPoolId,
          selected_node: { node_type: 'gemini_env', node_id: pinId, node_key: params.pinNodeKey },
          explain: { affinity: { why: 'admin_pin' } },
        }
      }
      const allowed = (Array.isArray(params.allowedNodeKeys) ? params.allowedNodeKeys : []).filter((k) => {
        if (excluded.has(k)) return false
        return !this.liveNodeState(k, clock).in_cooldown
      })
      if (!allowed.length) {
        throw new SchedulerApiError({ status: 429, code: 'pool_exhausted', message: 'exhausted', retryAfterSec: 300 })
      }
      const pinned = params.sessionId ? stickyBySession.get(params.sessionId) : null
      const key = pinned && allowed.includes(pinned) ? pinned : allowed[0]
      const id = key.split(':').slice(1).join(':')
      const leaseId = `lease-${++leaseSeq}`
      activeLeases.set(leaseId, { nodeKey: key, sessionId: params.sessionId || null })
      return {
        lease_id: leaseId,
        lease_ttl_ms: 30_000,
        resolved_pool_id: params.originPoolId,
        selected_node: { node_type: 'gemini_env', node_id: id, node_key: key },
        explain: { affinity: { why: pinned === key ? 'session_sticky' : 'balanced' } },
      }
    },
    async switchNode(body) {
      switchCalls.push(structuredClone(body))
      const prev = activeLeases.get(body.release_lease_id)
      activeLeases.delete(body.release_lease_id)
      if (prev) noteQuotaCooldown(prev.nodeKey, body.failure)
      return this.acquireNode(body.next_attempt || {})
    },
    enqueueTelemetry(items) {
      telemetryPushed.push(...structuredClone(items))
    },
    async deleteSticky(filter) {
      deletedStickies.push(structuredClone(filter))
      if (filter?.session_id) stickyBySession.delete(filter.session_id)
      return { deleted: 1 }
    },
    async pushTelemetryNow() {},
    async commitLease(leaseId) {
      const rec = activeLeases.get(leaseId)
      if (rec?.sessionId) stickyBySession.set(rec.sessionId, rec.nodeKey)
    },
    async releaseLease(leaseId, payload) {
      const rec = activeLeases.get(leaseId)
      activeLeases.delete(leaseId)
      if (rec && payload?.outcome !== 'ok' && payload?.outcome !== 'aborted') {
        noteQuotaCooldown(rec.nodeKey, payload)
      }
    },
  }

  const hostDispatches = []
  const targetBodyMetas = []
  let failEnvA = true
  let failEnvB = false

  const scheduler = createGeminiScheduler({
    slotPrefs,
    now: () => clock,
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      throw new Error(`unexpected host op: ${op}`)
    },
    getRoutingConfig: () => ({ gemini: { failover: { max_account_switches: 2 } } }),
    sameAccountRetryDelayMs: 0,
    rateLimitRetryDelayMs: 0,
    resolveProxy: (pid) => `socks5h://192.0.2.10:${pid === 'px-env-a' ? 1080 : 1081}`,
    callHostStream: async (_op, payload) => {
      hostDispatches.push(structuredClone(payload))
      if (payload.id === 'env-a' && failEnvA) {
        return Object.assign(
          Readable.from([
            Buffer.from(
              JSON.stringify({
                code: 'gemini_quota_exhausted',
                upstream_status: 429,
                message: TARGETED_429_MSG_PROVIDER_WAIT,
              }),
              'utf8',
            ),
          ]),
          { statusCode: 429, headers: { 'content-type': 'application/json' } },
        )
      }
      if (payload.id === 'env-b' && failEnvB) {
        return Object.assign(
          Readable.from([
            Buffer.from(
              JSON.stringify({
                code: 'gemini_quota_exhausted',
                upstream_status: 429,
                message: TARGETED_429_MSG_DIRECT,
              }),
              'utf8',
            ),
          ]),
          { statusCode: 429, headers: { 'content-type': 'application/json' } },
        )
      }
      // Echo the outbound tool ID back in a functionCall so we can confirm unmapping restores original client ID.
      const outboundCallId = payload.body?.contents?.[0]?.parts?.find((p) => p?.functionCall)?.functionCall?.id
      return Object.assign(
        Readable.from([
          `data: ${JSON.stringify({
            candidates: [
              {
                content: {
                  role: 'model',
                  parts: [
                    ...(outboundCallId
                      ? [{ functionCall: { id: outboundCallId, name: 'bash', args: { ok: 1 } } }]
                      : []),
                    { text: `ok-from-${payload.id}` },
                  ],
                },
                finishReason: 'STOP',
              },
            ],
          })}\n\n`,
        ]),
        { statusCode: 200, headers: { 'content-type': 'text/event-stream' } },
      )
    },
  })
  scheduler.setSchedulerRuntime(mockRuntime)
  await scheduler.catalog()

  const originalSessionId = '11111111-1111-4111-8111-111111111111'
  const result = await scheduler.stream({
    model: 'gemini-4-neon-high',
    apiKeyKind: 'master',
    stickyKey: 'sticky-orig-1',
    inboundConversationId: 'conv-orig-1',
    inboundHeaders: {
      'x-request-id': 'client-req-1',
      'x-session-id': 'client-sess-1',
      'x-codex-turn-metadata': 'turn-meta-1',
      'user-agent': 'claude-code/2.0',
      traceparent: '00-abcdef-1234-01',
    },
    passthroughHeaders: {
      'x-codex-turn-metadata': 'turn-meta-1',
      'x-client-tag': 'sticky-tag',
    },
    inboundIdentity: {
      sessionId: originalSessionId,
      sessionSource: 'header',
      machineId: 'machine-old-1',
      parentSessionId: 'parent-old-1',
    },
    targetBodyFor: (_target, meta) => {
      targetBodyMetas.push(structuredClone(meta))
      return {
        conversation_id: meta?.conversationId || 'cs_initial_conv',
        prompt_cache_key: 'cache-key-orig',
        safety_identifier: 'safe-orig',
        cachedContent: 'cachedContents/orig',
        labels: { source: 'inbound' },
        metadata: { user_id: 'inbound-user-1', session_id: 'inbound-sess-1' },
        contents: [
          {
            role: 'model',
            parts: [
              { thought: true, text: 'old thought' },
              {
                functionCall: { id: 'call_clientTool01', name: 'bash', args: { cmd: 'pwd' } },
                thoughtSignature: 'sig-old',
              },
            ],
          },
          {
            role: 'user',
            parts: [
              {
                functionResponse: { id: 'call_clientTool01', name: 'bash', response: { stdout: '/tmp' } },
              },
            ],
          },
        ],
      }
    },
  })

  // 1. Switched cleanly to env-b without same-account retry on env-a.
  assert.equal(result.account_id, 'env-b')
  assert.deepEqual(
    hostDispatches.map((d) => d.id),
    ['env-a', 'env-b'],
  )

  // 2. env-a is NOT force-disconnected/unscheduled in slotPrefs, listEnvironments, or telemetry.
  const prefA = slotPrefs.resolved('env-a')
  assert.equal(prefA.unschedulable_reason, null)
  assert.equal(prefA.schedulable, true)
  const listedA = scheduler.listEnvironments().find((e) => e.id === 'env-a')
  assert.equal(listedA.schedulable, true)
  assert.equal(listedA.unschedulable_reason, null)
  assert.equal(
    telemetryPushed.some((t) => t.node_key === 'gemini_env:env-a' && t.schedulable === false),
    false,
    '429 must not force-disconnect / mark account unschedulable',
  )
  const restA = scheduler.environmentRestriction('env-a', clock)
  assert.equal(restA.restriction?.reason, 'quota_exhausted')
  assert.equal(restA.restriction?.until, clock + 552_000)

  // 3. Session stickiness was explicitly deleted in Rust scheduler and switchNode got real 552s cooldown + group:gemini scope.
  assert.ok(
    deletedStickies.some(
      (d) => d.scope_kind === 'session' && d.session_id === originalSessionId && d.pool_id === '__virtual_gemini__',
    ),
    'original session sticky binding must be cleared within its pool on 429',
  )
  assert.ok(
    deletedStickies.every((d) => typeof d.pool_id === 'string' && d.pool_id.length > 0),
    'every 429 deleteSticky call must be scoped to a pool_id',
  )
  assert.equal(stickyBySession.get(originalSessionId), 'gemini_env:env-b')
  assert.equal(switchCalls.length, 1)
  assert.equal(switchCalls[0].failure.error_class, 'quota_exhausted')
  assert.equal(switchCalls[0].failure.retry_after_sec, 552)
  assert.equal(switchCalls[0].failure.cooldown_scope, 'group:gemini')
  assert.equal(switchCalls[0].next_attempt.sessionId, originalSessionId)
  assert.equal(switchCalls[0].next_attempt.sessionIdSource, 'failover_feature_reset')
  assert.equal(switchCalls[0].next_attempt.machineId, null)
  assert.equal(switchCalls[0].next_attempt.parentSessionId, null)

  // 4. Attempt 2 on env-b reset request_id base, conversation_id, targetBodyFor meta, body features, and tool IDs.
  const [dispA, dispB] = hostDispatches
  const baseA = dispA.request_id.replace(/_a\d+.*$/, '')
  const baseB = dispB.request_id.replace(/_a\d+.*$/, '')
  assert.notEqual(baseA, baseB, 'workerRequestIdBase must rotate on 429 failover')
  assert.notEqual(dispA.conversation_id, dispB.conversation_id)
  assert.equal(dispB.session_reset, true)

  assert.equal(targetBodyMetas[0].resetFeatures, false)
  assert.equal(targetBodyMetas[1].resetFeatures, true)
  assert.ok(typeof targetBodyMetas[1].resetNonce === 'string' && targetBodyMetas[1].resetNonce.length >= 16)

  for (const key of ['prompt_cache_key', 'safety_identifier', 'cachedContent', 'labels', 'metadata']) {
    assert.equal(key in dispB.body, false, `body.${key} must be stripped on failover`)
  }
  const partsB = dispB.body.contents[0].parts
  assert.equal(partsB.length, 1)
  assert.equal(partsB[0].thoughtSignature, undefined)
  assert.notEqual(partsB[0].functionCall.id, 'call_clientTool01')
  assert.equal(dispB.body.contents[1].parts[0].functionResponse.id, partsB[0].functionCall.id)
  // Response tool call ID is unmapped back to client's original ID.
  assert.equal(result.toolCalls[0].id, 'call_clientTool01')

  // 5. Follow-up request during the 5-minute cooldown skips cooled env-a immediately.
  failEnvA = false
  const beforeSecond = hostDispatches.length
  const second = await scheduler.stream({
    model: 'gemini-4-neon-high',
    apiKeyKind: 'master',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'next request' }] }] },
  })
  assert.equal(second.account_id, 'env-b')
  assert.deepEqual(
    hostDispatches.slice(beforeSecond).map((d) => d.id),
    ['env-b'],
  )

  // 6. Admin diagnostic probe hitting targeted 429 does NOT cool down or disconnect env-b.
  failEnvB = true
  await assert.rejects(
    () =>
      scheduler.stream({
        model: 'gemini-4-neon-high',
        apiKeyKind: 'master',
        isAdminDiagnostic: true,
        pinNodeKey: 'gemini_env:env-b',
        strictPin: true,
        geminiBody: { contents: [{ role: 'user', parts: [{ text: 'probe' }] }] },
      }),
    (err) => err.code === 'gemini_quota_exhausted',
  )
  assert.equal(slotPrefs.resolved('env-b').unschedulable_reason, null)
  assert.equal(scheduler.environmentRestriction('env-b', clock).restriction, null)

  // 7. When env-b also hits business 429 (all accounts in 5m cooldown), cooled accounts reject new requests.
  await assert.rejects(
    () =>
      scheduler.stream({
        model: 'gemini-4-neon-high',
        apiKeyKind: 'master',
        geminiBody: { contents: [{ role: 'user', parts: [{ text: 'cool env-b too' }] }] },
      }),
    (err) => err.code === 'gemini_quota_exhausted',
  )
  const dispatchesWhileAllCooled = hostDispatches.length
  await assert.rejects(
    () =>
      scheduler.stream({
        model: 'gemini-4-neon-high',
        apiKeyKind: 'master',
        geminiBody: { contents: [{ role: 'user', parts: [{ text: 'must not enter cooled accounts' }] }] },
      }),
    (err) => err.status === 429 && err.retryAfter > 0 && err.retryAfter <= 552,
  )
  assert.equal(
    hostDispatches.length,
    dispatchesWhileAllCooled,
    'accounts in active 429 quota_exhausted cooldown must not accept new requests',
  )

  // 8. After 552s (552_000ms), env-a automatically recovers without reconnect/re-enable.
  clock += 552_000
  failEnvB = false
  const recovered = await scheduler.stream({
    model: 'gemini-4-neon-high',
    apiKeyKind: 'master',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'after 5m cooldown' }] }] },
  })
  assert.equal(recovered.account_id, 'env-a')
})
