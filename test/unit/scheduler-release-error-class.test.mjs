import assert from 'node:assert/strict'
import test from 'node:test'

import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import {
  buildApiKeyScope,
  createSchedulerRuntime,
  normalizeSchedulerErrorClass,
  SchedulerRuntime,
  VALID_SCHEDULER_ERROR_CLASSES,
} from '../../src/lib/scheduler/scheduler-runtime.mjs'
import { SchedulerApiError } from '../../src/lib/transport/scheduler-client.mjs'

test('normalizeSchedulerErrorClass accepts canonical Rust ErrorClass variants/aliases and classifies raw application codes', () => {
  for (const cls of VALID_SCHEDULER_ERROR_CLASSES) {
    assert.equal(normalizeSchedulerErrorClass(cls), cls)
    assert.equal(normalizeSchedulerErrorClass(`  ${cls.toUpperCase()}  `), cls)
  }
  assert.equal(normalizeSchedulerErrorClass('rate_limit_429'), 'rate_limit429')
  assert.equal(normalizeSchedulerErrorClass('overloaded_529'), 'overloaded529')

  assert.equal(normalizeSchedulerErrorClass('gemini_quota_exhausted', { status: 429 }), 'quota_exhausted')
  assert.equal(normalizeSchedulerErrorClass('gemini_inference_timeout'), 'timeout')
  assert.equal(normalizeSchedulerErrorClass('gemini_inference_failed', { status: 502 }), 'server5xx')
  assert.equal(normalizeSchedulerErrorClass('runtime_queue_full', { status: 503 }), 'kernel_busy')
  assert.equal(normalizeSchedulerErrorClass('oauth_revoked', { status: 401 }), 'permanent_ban')
  assert.equal(normalizeSchedulerErrorClass('some_unrecognized_app_code'), 'unknown')
})

test('SchedulerRuntime.releaseLease and switchNode never emit unrecognized error_class strings to kin-scheduler IPC', async () => {
  const releasedPayloads = []
  const switchedPayloads = []

  const strictMockClient = {
    async release(payload) {
      if (payload.error_class !== undefined && !VALID_SCHEDULER_ERROR_CLASSES.has(payload.error_class)) {
        throw new SchedulerApiError({
          status: 422,
          code: 'invalid_release_payload',
          message: `unknown ErrorClass variant '${payload.error_class}'`,
        })
      }
      releasedPayloads.push(payload)
      return { ok: true, released: true }
    },
    async switchLease(payload) {
      if (!VALID_SCHEDULER_ERROR_CLASSES.has(payload.failure?.error_class)) {
        throw new SchedulerApiError({
          status: 422,
          code: 'invalid_switch_payload',
          message: `unknown ErrorClass variant '${payload.failure?.error_class}'`,
        })
      }
      switchedPayloads.push(payload)
      return {
        lease_id: 'lease-2',
        resolved_pool_id: '__virtual_gemini__',
        selected_node: { node_key: 'gemini_env:env-2', node_type: 'gemini_env', node_id: 'env-2' },
      }
    },
  }

  const rt = new SchedulerRuntime({
    client: strictMockClient,
    getVms: () => [],
    getRouting: () => ({}),
  })

  await rt.releaseLease('lease-img-429', {
    outcome: 'error',
    http_status: 429,
    error_class: 'gemini_quota_exhausted',
  })
  assert.equal(releasedPayloads.at(-1)?.error_class, 'quota_exhausted')

  await rt.releaseLease('lease-img-502', {
    outcome: 'error',
    error_class: 'gemini_inference_failed',
    http_status: 502,
  })
  assert.equal(releasedPayloads.at(-1)?.error_class, 'server5xx')

  await rt.releaseLease('lease-img-unknown', {
    outcome: 'error',
    error_class: 'gemini_inference_failed',
  })
  assert.equal(releasedPayloads.at(-1)?.error_class, 'unknown')

  await rt.releaseLease('lease-aborted', { outcome: 'aborted' })
  assert.equal(releasedPayloads.at(-1)?.outcome, 'aborted')
  assert.equal(releasedPayloads.at(-1)?.error_class, undefined)

  const sw = await rt.switchNode({
    release_lease_id: 'lease-1',
    failure: {
      http_status: 503,
      error_class: 'gemini_upstream_unavailable',
      error_signature: 'gemini_upstream_unavailable',
    },
    next_attempt: {
      requestId: 'req-switch-1',
      originPoolId: '__virtual_gemini__',
      model: 'gemini-3.1-flash-image',
      modelFamily: 'gemini',
      protocol: 'openai.images',
      sessionId: 'sess-1',
    },
  })
  assert.equal(sw.lease_id, 'lease-2')
  assert.equal(switchedPayloads[0]?.failure?.error_class, 'server5xx')
})

test('geminiScheduler.images releases failed leases with valid Rust ErrorClass and cooldown metadata instead of leaking on raw err.code', async () => {
  const activeLeases = new Set()
  const releaseLog = []
  let nextOutcome = null
  let unavailableTarget = null

  const strictRt = {
    async ensureNodes() {},
    async acquireNode({ excludeNodes = [] }) {
      const id = excludeNodes.includes('gemini_env:env-1') ? 'env-2' : 'env-1'
      const leaseId = `lease-${id}-${releaseLog.length + 1}`
      activeLeases.add(leaseId)
      return {
        lease_id: leaseId,
        resolved_pool_id: '__virtual_gemini__',
        selected_node: { node_key: `gemini_env:${id}`, node_type: 'gemini_env', node_id: id },
      }
    },
    async releaseLease(leaseId, payload = {}) {
      if (payload.error_class !== undefined && !VALID_SCHEDULER_ERROR_CLASSES.has(payload.error_class)) {
        throw new SchedulerApiError({
          status: 422,
          code: 'invalid_error_class',
          message: `unknown variant '${payload.error_class}'`,
        })
      }
      activeLeases.delete(leaseId)
      releaseLog.push({ leaseId, payload })
      return { ok: true, released: true }
    },
  }

  const scheduler = createGeminiScheduler({
    schedulerRuntime: strictRt,
    resolveProxy: () => 'socks5://127.0.0.1:1080',
    callHost: async (op, payload) => {
      const envs = [
        {
          id: 'env-1',
          name: 'Env 1',
          proxy_id: 'px_11111111',
          auth_state: 'authorized',
          auth_method: 'oauth',
          runtime_ready: true,
          models_discovered: true,
          max_concurrency: 4,
          capabilities: ['streaming'],
          models: ['gemini-3.1-flash-image'],
        },
        {
          id: 'env-2',
          name: 'Env 2',
          proxy_id: 'px_22222222',
          auth_state: 'authorized',
          auth_method: 'oauth',
          runtime_ready: true,
          models_discovered: true,
          max_concurrency: 4,
          capabilities: ['streaming'],
          models: ['gemini-3.1-flash-image'],
        },
      ]
      if (op === 'list') {
        return { payload_state: 'installed', environments: envs }
      }
      if (op === 'get') {
        return envs.find((e) => e.id === payload?.id) || null
      }
      return {}
    },
    directClient: {
      async resolveTarget({ id }) {
        if (id === unavailableTarget) return null
        return { id, socketPath: `/tmp/${id}.sock` }
      },
      async submitDirectImages({ target }) {
        return nextOutcome(target)
      },
    },
  })

  // 1. Upstream 429 quota exhaustion: must release with `quota_exhausted` + model cooldown_scope (not raw `gemini_quota_exhausted`) and leave 0 leaked leases.
  nextOutcome = () => {
    const err = new Error('Resource has been exhausted')
    err.status = 429
    err.upstreamStatus = 429
    err.code = 'gemini_quota_exhausted'
    err.retryAfter = 75
    return { ok: false, status: 429, error: err }
  }
  await assert.rejects(
    () =>
      scheduler.images({
        kind: 'generations',
        model: 'gemini-3.1-flash-image',
        body: { model: 'gemini-3.1-flash-image', prompt: 'draw a lighthouse' },
      }),
    (err) => err?.code === 'gemini_quota_exhausted',
  )
  assert.equal(activeLeases.size, 0, 'failed 429 image lease must not leak in kin-scheduler')
  assert.equal(releaseLog.length, 1)
  assert.equal(releaseLog[0].payload.outcome, 'error')
  assert.equal(releaseLog[0].payload.error_class, 'quota_exhausted')
  assert.equal(releaseLog[0].payload.http_status, 429)
  assert.equal(releaseLog[0].payload.retry_after_sec, 75)
  assert.equal(releaseLog[0].payload.cooldown_scope, 'group:gemini')

  // 2. Upstream 502 failover -> second account 200: first lease released with `server5xx`, second with `ok`, 0 leaked leases.
  releaseLog.length = 0
  nextOutcome = (target) => {
    if (target.id === 'env-1') {
      const err = new Error('Bad Gateway from CRAGGemini')
      err.status = 502
      err.upstreamStatus = 502
      err.code = 'gemini_inference_failed'
      return { ok: false, status: 502, error: err }
    }
    return { ok: true, status: 200, body: { created: 1, data: [{ b64_json: 'AA==' }] } }
  }
  const okRes = await scheduler.images({
    kind: 'generations',
    model: 'gemini-3.1-flash-image',
    body: { model: 'gemini-3.1-flash-image', prompt: 'draw a cat' },
  })
  assert.equal(okRes.account_id, 'env-2')
  assert.equal(activeLeases.size, 0)
  assert.equal(releaseLog.length, 2)
  assert.equal(releaseLog[0].payload.error_class, 'server5xx')
  assert.equal(releaseLog[0].payload.http_status, 502)
  assert.equal(releaseLog[1].payload.outcome, 'ok')

  // 3. Aborted signal: releases cleanly as `aborted` without bogus `error_class`.
  releaseLog.length = 0
  const ac = new AbortController()
  nextOutcome = () => {
    ac.abort()
    const err = new Error('The operation was aborted')
    err.name = 'AbortError'
    err.code = 'ABORT_ERR'
    throw err
  }
  await assert.rejects(
    () =>
      scheduler.images({
        kind: 'generations',
        model: 'gemini-3.1-flash-image',
        body: { model: 'gemini-3.1-flash-image', prompt: 'abort me' },
        signal: ac.signal,
      }),
    (err) => err?.name === 'AbortError',
  )
  assert.equal(activeLeases.size, 0)
  assert.equal(releaseLog.length, 1)
  assert.deepEqual(releaseLog[0].payload, { outcome: 'aborted' })

  // The first account's 529 must not impose an overload cooldown on a second account
  // whose direct target cannot be resolved and therefore never returned an HTTP status.
  releaseLog.length = 0
  unavailableTarget = 'env-2'
  nextOutcome = () => ({
    ok: false,
    status: 529,
    error: Object.assign(new Error('Provider overloaded'), { status: 529, code: 'gemini_upstream_unavailable' }),
  })
  let unavailableError
  await assert.rejects(
    scheduler.images({
      model: 'gemini-3.1-flash-image',
      body: { model: 'gemini-3.1-flash-image', prompt: 'draw a tree' },
    }),
    (err) => {
      unavailableError = err
      return err?.code === 'gemini_host_unavailable' && err.accountId === 'env-2'
    },
  )
  assert.equal(activeLeases.size, 0)
  assert.deepEqual(
    releaseLog.map(({ payload }) => payload.http_status),
    [529, 503],
  )
  assert.notEqual(releaseLog[1].payload.error_class, 'overloaded529')
  assert.equal(unavailableError.upstreamStatus, undefined)
})

function makeLegacyPoolRuntime({ vms, dbPools }) {
  const captured = []
  const client = {
    stopped: false,
    async syncConfig(payload) {
      return { ok: true, applied: true, config_version: payload.config_version }
    },
    async explain(req) {
      captured.push(req)
      return { ok: true, selected_node: { node_key: 'claude_vm:vm-a', node_id: 'vm-a', node_type: 'claude_vm' } }
    },
    async acquire(req) {
      captured.push(req)
      return {
        lease_id: 'lease-1',
        resolved_pool_id: req.origin_pool_id,
        selected_node: { node_key: 'claude_vm:vm-a', node_id: 'vm-a', node_type: 'claude_vm' },
      }
    },
    enqueueTelemetry() {},
  }
  const runtime = createSchedulerRuntime({
    client,
    getDb: () => null,
    getVms: () => vms,
    getRoutingConfig: () => ({}),
    telemetryIntervalMs: 0,
  })
  runtime.buildConfigSnapshot({ configVersion: 1, dbPools })
  return { runtime, captured }
}

test('buildApiKeyScope promotes legacy 8-hex vm_pool_id to default_pool_id and allowed_pool_ids except for gemini keys', () => {
  const anthropicScope = buildApiKeyScope({
    apiKeyKind: 'managed',
    apiKeyRecord: {
      id: 'k-claude',
      group_type: 'all',
      vm_pool_id: 'pool_a1b2c3d4',
    },
  })
  assert.equal(anthropicScope.default_pool_id, 'pool_a1b2c3d4')
  assert.deepEqual(anthropicScope.allowed_pool_ids, ['pool_a1b2c3d4'])

  const geminiScope = buildApiKeyScope({
    apiKeyKind: 'managed',
    apiKeyRecord: {
      id: 'k-gemini',
      group_type: 'gemini',
      vm_pool_id: 'pool_a1b2c3d4',
    },
  })
  assert.equal(geminiScope.default_pool_id, null)
  assert.deepEqual(geminiScope.allowed_pool_ids, [])
})

test('SchedulerRuntime expands legacy vm_pool_id from synced pools (including fallback chain) when poolAccess is omitted', async () => {
  const vms = [
    { id: 'vm-a', status: 'running', schedulable: true, claude: { account_uuid: 'acc-a', has_access: true } },
    { id: 'vm-b', status: 'running', schedulable: true, claude: { account_uuid: 'acc-b', has_access: true } },
    { id: 'vm-outside', status: 'running', schedulable: true, claude: { account_uuid: 'acc-c', has_access: true } },
  ]
  const dbPools = [
    {
      id: 'pool_1111aaaa',
      name: 'Pool A',
      enabled: true,
      provider_scope: 'anthropic',
      fallback_pool_id: 'pool_2222bbbb',
      members: [{ node_type: 'claude_vm', node_id: 'vm-a', enabled: true, weight: 10, priority: 0 }],
    },
    {
      id: 'pool_2222bbbb',
      name: 'Pool B',
      enabled: true,
      provider_scope: 'anthropic',
      fallback_pool_id: null,
      members: [{ node_type: 'claude_vm', node_id: 'vm-b', enabled: true, weight: 10, priority: 0 }],
    },
    {
      id: 'pool_3333cccc',
      name: 'Disabled Pool',
      enabled: false,
      provider_scope: 'anthropic',
      fallback_pool_id: null,
      members: [{ node_type: 'claude_vm', node_id: 'vm-a', enabled: true, weight: 10, priority: 0 }],
    },
    {
      id: 'pool_4444dddd',
      name: 'Empty Pool',
      enabled: true,
      provider_scope: 'anthropic',
      fallback_pool_id: null,
      members: [],
    },
  ]

  const { runtime, captured } = makeLegacyPoolRuntime({ vms, dbPools })

  await runtime.explainDispatch({
    apiKeyKind: 'managed',
    apiKeyRecord: {
      id: 'k-legacy-pool',
      group_type: 'all',
      vm_pool_id: 'pool_1111aaaa',
    },
    nodeTypes: ['claude_vm'],
    protocol: 'anthropic.messages',
  })
  assert.equal(captured.length, 1)
  assert.equal(captured[0].origin_pool_id, 'pool_1111aaaa')
  assert.equal(captured[0].api_key_scope.default_pool_id, 'pool_1111aaaa')
  assert.deepEqual(captured[0].api_key_scope.allowed_pool_ids, ['pool_1111aaaa', 'pool_2222bbbb'])
  assert.deepEqual(captured[0].api_key_scope.allowed_node_keys, ['claude_vm:vm-a', 'claude_vm:vm-b'])

  for (const badPoolId of ['pool_9999ffff', 'pool_3333cccc', 'pool_4444dddd']) {
    captured.length = 0
    await runtime.explainDispatch({
      apiKeyKind: 'managed',
      apiKeyRecord: {
        id: `k-${badPoolId}`,
        group_type: 'all',
        vm_pool_id: badPoolId,
      },
      nodeTypes: ['claude_vm'],
      protocol: 'anthropic.messages',
    })
    assert.equal(captured.length, 1)
    assert.equal(captured[0].origin_pool_id, badPoolId)
    assert.deepEqual(captured[0].api_key_scope.allowed_node_keys, ['__no_eligible_node__'])
  }
})
