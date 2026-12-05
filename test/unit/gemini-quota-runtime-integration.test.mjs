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
  await assert.rejects(runtime.acquireNode(params({ noQueue: true })), { code: 'pool_exhausted' })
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
  await assert.rejects(runtime.acquireNode(params({ noQueue: true })), { code: 'pool_exhausted' })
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
      const replay =
        operation === 'acquire'
          ? runtime.acquireNode(queuedParams)
          : runtime.switchNode({
              releaseLeaseId: source.lease_id,
              failure: { http_status: 400 },
              nextAttempt: queuedParams,
            })
      await assert.rejects(
        replay,
        { code: 'lease_not_found' },
        'a rejected attempt must never replay an already released lease',
      )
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
  const reject = (extra = {}) => assert.rejects(acquire(extra), (error) => error.code === 'pool_exhausted')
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
    await reject({ allowedNodeKeys: ['gemini_env:empty'] })
    const supplied = buildApiKeyScope({
      apiKeyKind: 'master',
      originPoolId: params.originPoolId,
      allowedNodeKeys: ['gemini_env:empty'],
    })
    await reject({ apiKeyScope: supplied })
    assert.deepEqual(supplied.allowed_node_keys, ['gemini_env:empty'])
    await expectNode({ model: 'ag-claude-sonnet-4-6-high', allowedNodeKeys: ['gemini_env:empty'] }, 'empty')
    // Replace snapshots without rebuilding config: both regular and prebuilt scopes must see new quota.
    envs = envs.map((env) => ({ ...env, account: { quota_groups: [{ windows: [bucket()] }] } }))
    await reject()
    await reject({ apiKeyScope: { ...supplied, allowed_node_keys: [] } })
    envs[0].account.quota_groups[0].windows[0].reset_at = new Date(Date.now() - 1000).toISOString()
    await expectNode({}, 'empty')
    envs[0].account.quota_groups[0].windows[0] = { ...bucket(), remaining_fraction: 0.2 }
    await expectNode({}, 'empty')
    await reject({ allowedNodeKeys: ['gemini_env:ready'] })
    await reject({ ownerScope: { type: 'user', userId: 'different-tenant' } })
    envs[0].schedulable = false
    await runtime.pushTelemetryNow()
    await reject()
    envs[0].schedulable = true
    await runtime.pushTelemetryNow()
    // Effort-specific per-model quota must follow the actual resolved upstream model.
    envs[0].account.quotas = [{ model: 'gemini-4-hydrogen-medium', remaining_fraction: 0 }]
    await reject({ requestedEffort: 'medium' })
    await expectNode({ model: 'gemini-4-hydrogen-high', requestedEffort: 'high' }, 'empty')
    const active = await acquire({ model: 'gemini-4-hydrogen-high', requestedEffort: 'high' })
    envs[0].account.quota_groups[0].windows[0] = bucket()
    await assert.rejects(
      runtime.switchNode({
        releaseLeaseId: active.lease_id,
        failure: { http_status: 503 },
        nextAttempt: { ...params, sessionId: crypto.randomUUID(), apiKeyScope: { ...supplied, allowed_node_keys: [] } },
      }),
      (error) => error.code === 'pool_exhausted',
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
    fs.rmSync(dir, { recursive: true, force: true })
  })
  await runtime.start({ waitMs: 5000, startLoops: false })
  await runtime.pushTelemetryNow()

  // 1. Business inference hits 429 RESOURCE_EXHAUSTED (no retry_after) on env-a -> switches away and puts whole env-a into ~300s node cooldown (NOT unschedulable).
  const first = await scheduler.stream({
    model: 'gemini-4-hydrogen-high',
    apiKeyKind: 'master',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
  })
  assert.notEqual(first.account_id, 'env-a')
  assert.equal(dispatched[0].id, 'env-a')

  await runtime.fetchLiveSnapshot({ force: true })
  const liveA = runtime.liveNodeState('gemini_env:env-a')
  assert.equal(liveA?.in_cooldown, true)
  assert.equal(liveA?.cooldown_reason, 'quota_exhausted')
  assert.equal(liveA?.schedulable, true)
  assert.ok(
    liveA.cooldown_left_ms >= 290_000 && liveA.cooldown_left_ms <= 302_000,
    `cooldown_left_ms=${liveA.cooldown_left_ms}`,
  )

  const restA = scheduler.environmentRestriction('env-a')
  assert.equal(restA.restriction?.reason, 'quota_exhausted')
  assert.equal(restA.restriction?.text, '额度冷却')
  assert.ok(restA.restriction?.until > Date.now())

  // 2. Sibling model on env-a must also be skipped during the 5m account-wide cooldown.
  const beforeSibling = dispatched.length
  const sibling = await scheduler.stream({
    model: 'ag-claude-sonnet-4-6-high',
    apiKeyKind: 'master',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'sibling' }] }] },
  })
  assert.notEqual(sibling.account_id, 'env-a')
  assert.ok(dispatched.slice(beforeSibling).every((c) => c.id !== 'env-a'))

  // 3. Sticky session on env-b hits Provider requested 552000ms wait 429 -> breaks stickiness, reroutes to env-c,
  //    and cools env-b for fixed ~300s (NOT 552s and NOT disconnected/unschedulable).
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
  assert.equal(liveB?.in_cooldown, true)
  assert.equal(liveB?.cooldown_reason, 'quota_exhausted')
  assert.equal(liveB?.schedulable, true)
  assert.ok(
    liveB.cooldown_left_ms >= 290_000 && liveB.cooldown_left_ms <= 302_000,
    `cooldown_left_ms=${liveB.cooldown_left_ms}`,
  )

  // Routine healthy account check (`syncAccountQuotaState({ state: 'ok' })`) MUST NOT clear
  // an active unexpired 429 `quota_exhausted` cooldown on env-b.
  scheduler.syncAccountQuotaState('env-b', {
    state: 'ok',
    eligibility: null,
    quotas: [],
    quota_groups: envs[1].account.quota_groups,
  })
  await sleep(60)
  await runtime.fetchLiveSnapshot({ force: true })
  const liveBAfterHealthyCheck = runtime.liveNodeState('gemini_env:env-b')
  assert.equal(liveBAfterHealthyCheck?.in_cooldown, true)
  assert.equal(liveBAfterHealthyCheck?.cooldown_reason, 'quota_exhausted')
  assert.ok(
    liveBAfterHealthyCheck.cooldown_left_ms >= 285_000,
    `routine healthy check cleared 429 cooldown early: cooldown_left_ms=${liveBAfterHealthyCheck.cooldown_left_ms}`,
  )

  // Direct Rust acquire against only cooled env-a/env-b must STILL fail with pool_exhausted
  // after the routine healthy account check (no early clear, no probeOne during 429 cooldown).
  await assert.rejects(
    runtime.acquireNode({
      originPoolId: '__virtual_gemini__',
      apiKeyKind: 'master',
      nodeTypes: ['gemini_env'],
      allowedNodeKeys: ['gemini_env:env-a', 'gemini_env:env-b'],
      model: 'gemini-4-hydrogen-high',
      sessionId: crypto.randomUUID(),
      noQueue: true,
    }),
    (err) => err.code === 'pool_exhausted',
  )

  // Explicit operator recovery (`clearRestriction`) still clears cooldown immediately when requested.
  scheduler.clearRestriction('env-a')
  await sleep(60)
  await runtime.fetchLiveSnapshot({ force: true })
  assert.equal(runtime.liveNodeState('gemini_env:env-a')?.in_cooldown, false)
  assert.equal(runtime.liveNodeState('gemini_env:env-b')?.in_cooldown, true)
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
  await runtime.fetchLiveSnapshot({ force: true })
  const liveC = runtime.liveNodeState('gemini_env:env-c')
  assert.equal(liveC?.in_cooldown, false)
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
