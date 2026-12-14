import assert from 'node:assert/strict'
import test from 'node:test'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'

function makeImageEnv(id) {
  return {
    id,
    name: `env-${id}`,
    proxy_id: 'px-1',
    auth_method: 'oauth',
    auth_state: 'authorized',
    runtime_ready: true,
    billing_ready: true,
    models_discovered: true,
    models: ['gemini-4-hydrogen', 'gemini-3.1-flash-image', 'gemini-nano-banana-3'],
    call_models: ['gemini-4-hydrogen', 'gemini-3.1-flash-image', 'gemini-nano-banana-3'],
    max_concurrency: 4,
    account: { email: `${id}@example.com` },
  }
}

function makeMultiNodeRuntime(envIds) {
  const acquires = []
  const releases = []
  let leaseSeq = 0
  return {
    acquires,
    releases,
    async acquireNode(req) {
      acquires.push(req)
      const excluded = new Set(req.excludeNodes || [])
      const nextId = envIds.find((id) => !excluded.has(`gemini_env:${id}`))
      if (!nextId) {
        throw new Error('no remaining node')
      }
      leaseSeq += 1
      return {
        lease_id: `lease-${leaseSeq}`,
        resolved_pool_id: 'gemini',
        selected_node: { node_id: nextId, node_key: `gemini_env:${nextId}` },
        explain: null,
      }
    },
    async syncEnvironments() {},
    async commitLease() {},
    async releaseLease(leaseId, payload) {
      releases.push({ leaseId, payload })
    },
  }
}

function makeDirectClient(handler) {
  const calls = []
  return {
    calls,
    async resolveTarget({ id, model }) {
      return {
        accountId: id,
        socketPath: `/tmp/fake-${id}.sock`,
        token: 'tok',
        model,
      }
    },
    async submitDirectImages(req) {
      calls.push({ accountId: req.target.accountId, model: req.bodyObj.model })
      return handler(req)
    },
  }
}

test('scheduler.images fails over on failoverable 404 gemini_model_unavailable to healthy account', async () => {
  const env1 = 'gemini-111111111111111111111111'
  const env2 = 'gemini-222222222222222222222222'
  const rt = makeMultiNodeRuntime([env1, env2])
  const directClient = makeDirectClient(async ({ target }) => {
    if (target.accountId === env1) {
      const err = new Error('Unknown model ID: gemini-nano-banana-3')
      err.status = 404
      err.upstreamStatus = 404
      err.code = 'gemini_model_unavailable'
      err.workerCode = 'model_not_found'
      err.failoverable = true
      err.retryable = false
      return { ok: false, status: 404, error: err }
    }
    return {
      ok: true,
      status: 200,
      body: { created: 1700000000, data: [{ b64_json: 'RkFLRV9KUEVH' }] },
    }
  })

  const scheduler = createGeminiScheduler({
    callHost: async (op) =>
      op === 'list' ? { payload_state: 'installed', environments: [makeImageEnv(env1), makeImageEnv(env2)] } : {},
    directClient,
    resolveProxy: () => 'http://127.0.0.1:8080',
  })

  const res = await scheduler.images({
    kind: 'generations',
    model: 'gemini-nano-banana-3',
    body: { model: 'gemini-nano-banana-3', prompt: 'yellow star', n: 1, response_format: 'b64_json' },
    schedulerRuntime: rt,
  })

  assert.equal(res.ok, true)
  assert.equal(res.status, 200)
  assert.equal(res.account_id, env2)
  assert.equal(res.attempt_count, 2)
  assert.deepEqual(
    directClient.calls.map((c) => c.accountId),
    [env1, env2],
  )
  assert.deepEqual(rt.acquires[1].excludeNodes, [`gemini_env:${env1}`])
})

test('scheduler.images does NOT fail over on non-failoverable 404 gemini_model_unavailable', async () => {
  const env1 = 'gemini-111111111111111111111111'
  const env2 = 'gemini-222222222222222222222222'
  const rt = makeMultiNodeRuntime([env1, env2])
  const directClient = makeDirectClient(async () => {
    const err = new Error('Unknown model ID: gemini-nano-banana-3')
    err.status = 404
    err.upstreamStatus = 404
    err.code = 'gemini_model_unavailable'
    err.failoverable = false
    return { ok: false, status: 404, error: err }
  })

  const scheduler = createGeminiScheduler({
    callHost: async (op) =>
      op === 'list' ? { payload_state: 'installed', environments: [makeImageEnv(env1), makeImageEnv(env2)] } : {},
    directClient,
    resolveProxy: () => 'http://127.0.0.1:8080',
  })

  await assert.rejects(
    () =>
      scheduler.images({
        kind: 'generations',
        model: 'gemini-nano-banana-3',
        body: { model: 'gemini-nano-banana-3', prompt: 'yellow star', n: 1, response_format: 'b64_json' },
        schedulerRuntime: rt,
      }),
    (err) => err?.status === 404 && err?.code === 'gemini_model_unavailable' && err?.attemptCount === 1,
  )
  assert.deepEqual(
    directClient.calls.map((c) => c.accountId),
    [env1],
  )
})

test('scheduler.images fails over on 403 ToS-banned account and reports permanent_ban', async () => {
  const env1 = 'gemini-111111111111111111111111'
  const env2 = 'gemini-222222222222222222222222'
  const rt = makeMultiNodeRuntime([env1, env2])
  const directClient = makeDirectClient(async ({ target }) => {
    if (target.accountId === env1) {
      const err = new Error('This service has been disabled in this account for violation of Terms of Service.')
      err.status = 403
      err.upstreamStatus = 403
      err.code = 'gemini_account_suspended'
      err.failoverable = true
      return { ok: false, status: 403, error: err }
    }
    return {
      ok: true,
      status: 200,
      body: { created: 1700000000, data: [{ b64_json: 'RkFLRV9KUEVH' }] },
    }
  })

  const scheduler = createGeminiScheduler({
    callHost: async (op) =>
      op === 'list' ? { payload_state: 'installed', environments: [makeImageEnv(env1), makeImageEnv(env2)] } : {},
    directClient,
    resolveProxy: () => 'http://127.0.0.1:8080',
  })

  const res = await scheduler.images({
    kind: 'generations',
    model: 'gemini-nano-banana-3',
    body: { model: 'gemini-nano-banana-3', prompt: 'yellow star', n: 1, response_format: 'b64_json' },
    schedulerRuntime: rt,
  })

  assert.equal(res.ok, true)
  assert.equal(res.account_id, env2)
  assert.equal(res.attempt_count, 2)
  assert.equal(rt.releases[0].payload.error_class, 'permanent_ban')
})

test('scheduler.images blocks same-request failover on standard upstream 429 quota_exhausted per SSOT policy', async () => {
  const env1 = 'gemini-111111111111111111111111'
  const env2 = 'gemini-222222222222222222222222'
  const rt = makeMultiNodeRuntime([env1, env2])
  const directClient = makeDirectClient(async () => {
    const err = new Error('You have exhausted your capacity on this model. Your quota will reset after 1h43m15s.')
    err.status = 429
    err.upstreamStatus = 429
    err.code = 'gemini_quota_exhausted'
    err.failoverable = true
    return { ok: false, status: 429, error: err }
  })

  const scheduler = createGeminiScheduler({
    callHost: async (op) =>
      op === 'list' ? { payload_state: 'installed', environments: [makeImageEnv(env1), makeImageEnv(env2)] } : {},
    directClient,
    resolveProxy: () => 'http://127.0.0.1:8080',
  })

  await assert.rejects(
    () =>
      scheduler.images({
        kind: 'generations',
        model: 'gemini-nano-banana-3',
        body: { model: 'gemini-nano-banana-3', prompt: 'yellow star', n: 1, response_format: 'b64_json' },
        schedulerRuntime: rt,
      }),
    (err) => err?.status === 429 && err?.code === 'gemini_quota_exhausted' && err?.attemptCount === 1,
  )
  assert.deepEqual(
    directClient.calls.map((c) => c.accountId),
    [env1],
  )
})
