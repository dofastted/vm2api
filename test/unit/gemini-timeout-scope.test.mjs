import assert from 'node:assert/strict'
import { Readable } from 'node:stream'
import test from 'node:test'
import { classifyGeminiFailure, isTransientSameAccountRetryable } from '../../src/lib/gemini/error-policy.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import {
  ADAPTIVE_FIRST_BYTE,
  adaptiveFirstByteTimeoutMs,
  estimateGeminiInputTokens,
  isRequestScopedGeminiTimeout,
  toRequestScopedFailureReport,
  withAdaptiveFirstByteTimeout,
} from '../../src/lib/gemini/timeout-scope.mjs'
import { NATIVE_TUI_CAPABILITIES } from '../../src/lib/protocol/gemini-convert.mjs'
import { SchedulerApiError } from '../../src/lib/transport/scheduler-client.mjs'

test('estimateGeminiInputTokens counts text bytes and skips inline media', () => {
  assert.equal(estimateGeminiInputTokens(null), 0)
  assert.equal(estimateGeminiInputTokens('x'.repeat(400)), 100)
  const body = {
    contents: [
      { role: 'user', parts: [{ text: 'a'.repeat(4000) }] },
      { role: 'user', parts: [{ inlineData: { mimeType: 'image/png', data: 'B'.repeat(1_000_000) } }] },
      {
        role: 'user',
        content: [{ type: 'image_url', image_url: { url: `data:image/png;base64,${'C'.repeat(500_000)}` } }],
      },
    ],
  }
  const est = estimateGeminiInputTokens(body)
  assert.ok(est >= 1000 && est < 1100, `expected ~1000 tokens, got ${est}`)
})

test('estimateGeminiInputTokens skips binary attachments and counts decoded text attachments', () => {
  const data = 'QUFB'.repeat(250_000) // 1M base64 chars = 750k decoded bytes
  const shapes = (mime) => [
    { inlineData: { mimeType: mime, data } },
    { inline_data: { mime_type: mime, data } },
    { type: 'document', source: { type: 'base64', media_type: mime, data } },
    { type: 'input_file', file_data: `data:${mime};base64,${data}` },
  ]
  for (const part of shapes('image/png')) {
    assert.ok(estimateGeminiInputTokens({ parts: [part] }) < 100, JSON.stringify(Object.keys(part)))
  }
  for (const part of shapes('text/plain')) {
    const est = estimateGeminiInputTokens({ parts: [part] })
    assert.ok(est >= 187_500 && est < 187_600, `expected ~187.5k tokens, got ${est}`)
  }
})

test('adaptiveFirstByteTimeoutMs keeps the base for small inputs and scales with a cap', () => {
  assert.equal(adaptiveFirstByteTimeoutMs(90_000, 50_000), 90_000)
  assert.equal(adaptiveFirstByteTimeoutMs(90_000, 100_000), 90_000)
  assert.equal(adaptiveFirstByteTimeoutMs(90_000, 300_000), 120_000)
  assert.equal(adaptiveFirstByteTimeoutMs(90_000, 500_000), 150_000)
  assert.equal(adaptiveFirstByteTimeoutMs(90_000, 5_000_000), ADAPTIVE_FIRST_BYTE.maxMs)
  // A configured base above the cap is never lowered.
  assert.equal(adaptiveFirstByteTimeoutMs(300_000, 900_000), 300_000)
  assert.equal(adaptiveFirstByteTimeoutMs(undefined, 900_000), 0)

  const pool = { first_byte_timeout_ms: 90_000, idle_timeout_ms: 120_000 }
  assert.equal(withAdaptiveFirstByteTimeout(pool, 10_000), pool)
  assert.deepEqual(withAdaptiveFirstByteTimeout(pool, 300_000), {
    first_byte_timeout_ms: 120_000,
    idle_timeout_ms: 120_000,
  })
  assert.equal(pool.first_byte_timeout_ms, 90_000)
})

test('isRequestScopedGeminiTimeout only re-attributes timeouts with request evidence', () => {
  const timeout = { http_status: 504, error_class: 'timeout' }
  const now = 1_000_000
  assert.equal(isRequestScopedGeminiTimeout({ failureReport: timeout, now }), false)
  assert.equal(isRequestScopedGeminiTimeout({ failureReport: timeout, estimatedInputTokens: 250_000, now }), true)
  assert.equal(isRequestScopedGeminiTimeout({ failureReport: timeout, lastNodeSuccessAt: now - 30_000, now }), true)
  assert.equal(isRequestScopedGeminiTimeout({ failureReport: timeout, lastNodeSuccessAt: now - 600_000, now }), false)
  // Non-timeout failures and local bridge timeouts keep node attribution.
  assert.equal(
    isRequestScopedGeminiTimeout({
      failureReport: { http_status: 502, error_class: 'server5xx' },
      estimatedInputTokens: 900_000,
      now,
    }),
    false,
  )
  assert.equal(
    isRequestScopedGeminiTimeout({
      failureReport: timeout,
      failureCode: 'gemini_native_bridge_timeout',
      estimatedInputTokens: 900_000,
      now,
    }),
    false,
  )
  assert.deepEqual(toRequestScopedFailureReport({ ...timeout, error_signature: 'gemini_inference_timeout' }), {
    http_status: 408,
    error_class: 'client4xx',
    error_signature: 'gemini_inference_timeout',
  })
})

const ENV = {
  id: 'env-timeout-a',
  proxy_id: 'proxy-a',
  auth_state: 'authorized',
  auth_method: 'oauth',
  models_discovered: true,
  models: ['gemini-4-neon'],
  capabilities: [...NATIVE_TUI_CAPABILITIES],
}

function firstByteTimeout() {
  const stream = new Readable({ read() {} })
  stream.statusCode = 504
  stream.headers = { 'content-type': 'application/json' }
  process.nextTick(() => {
    stream.push(JSON.stringify({ code: 'first_byte_timeout', error: 'native first byte timed out', retryable: false }))
    stream.push(null)
  })
  return stream
}

function sseOk(text) {
  const stream = new Readable({ read() {} })
  stream.statusCode = 200
  stream.headers = { 'content-type': 'text/event-stream; charset=utf-8' }
  process.nextTick(() => {
    stream.push(
      `data: ${JSON.stringify({
        candidates: [{ content: { role: 'model', parts: [{ text }] }, finishReason: 'STOP' }],
        usageMetadata: { promptTokenCount: 8, candidatesTokenCount: 4, totalTokenCount: 12 },
      })}\n\n`,
    )
    stream.push(null)
  })
  return stream
}

function fixture(inferHandler) {
  const releases = []
  let seq = 0
  const runtime = {
    async acquireNode(params) {
      const excluded = new Set(params.excludeNodes || [])
      const key = (params.allowedNodeKeys || []).find((k) => !excluded.has(k))
      if (!key) throw new SchedulerApiError({ status: 429, code: 'pool_exhausted', message: 'none', retryAfterSec: 5 })
      return {
        lease_id: `lease-${++seq}`,
        lease_ttl_ms: 30_000,
        resolved_pool_id: '__default_gemini__',
        selected_node: { node_type: 'gemini_env', node_id: key.split(':').slice(1).join(':'), node_key: key },
        explain: { affinity: { why: 'balanced' } },
      }
    },
    async switchNode(body) {
      return this.acquireNode(body.next_attempt || {})
    },
    async commitLease() {},
    async releaseLease(leaseId, body) {
      releases.push({ leaseId, ...(body || {}) })
    },
  }
  const scheduler = createGeminiScheduler({
    schedulerRuntime: runtime,
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: [ENV] }
      if (op === 'get') return { id: payload.id, proxy_id: 'proxy-a', auth_method: 'oauth' }
      if (op === 'infer-cancel') return { cancelled: true }
      throw new Error(`unexpected op: ${op}`)
    },
    callHostStream: inferHandler,
    resolveProxy: () => 'socks5h://127.0.0.1:1080',
    getRoutingConfig: () => ({
      gemini: {
        sticky: { enabled: true, ttl_seconds: 3600 },
        pool: {
          strategy: 'balanced',
          max_concurrency_per_account: 4,
          timeout_ms: 120_000,
          first_byte_timeout_ms: 90_000,
        },
        failover: { max_account_switches: 0 },
      },
    }),
  })
  return { scheduler, releases }
}

function turn(scheduler, text, stickyKey) {
  return scheduler.stream({
    model: 'gemini-4-neon',
    geminiBody: { contents: [{ role: 'user', parts: [{ text }] }] },
    stickyKey,
    apiKeyRecord: { id: 'key-test', group_type: 'gemini' },
  })
}

test('small-input first-byte timeout on an idle account still reports a node timeout', async () => {
  const policies = []
  const { scheduler, releases } = fixture(async (_op, payload) => {
    policies.push(payload.gateway_policy)
    return firstByteTimeout()
  })
  await assert.rejects(turn(scheduler, 'hello', 'key:test:small'), { code: 'gemini_inference_timeout' })
  assert.equal(policies[0]?.first_byte_timeout_ms, 90_000)
  const last = releases.at(-1)
  assert.equal(last.error_class, 'timeout')
})

test('long-context first-byte timeout gets an adaptive deadline and is reported request-scoped', async () => {
  const policies = []
  const { scheduler, releases } = fixture(async (_op, payload) => {
    policies.push(payload.gateway_policy)
    return firstByteTimeout()
  })
  // ~300k estimated tokens.
  await assert.rejects(turn(scheduler, 'x'.repeat(1_200_000), 'key:test:large'), { code: 'gemini_inference_timeout' })
  const fb = policies[0]?.first_byte_timeout_ms
  assert.ok(fb >= 120_000 && fb <= 120_010, `expected ~120s adaptive first-byte deadline, got ${fb}`)
  const last = releases.at(-1)
  assert.equal(last.http_status, 408)
  assert.equal(last.error_class, 'client4xx')
})

test('a timeout right after a success on the same account is reported request-scoped', async () => {
  let call = 0
  const { scheduler, releases } = fixture(async () => {
    call += 1
    return call === 1 ? sseOk('ok') : firstByteTimeout()
  })
  const ok = await turn(scheduler, 'hello', 'key:test:recent-a')
  assert.equal(ok.text, 'ok')
  await assert.rejects(turn(scheduler, 'hello again', 'key:test:recent-b'), { code: 'gemini_inference_timeout' })
  const last = releases.at(-1)
  assert.equal(last.error_class, 'client4xx')
})

test('classifyGeminiFailure disables same-account retry for first_byte_timeout while keeping idle_timeout retryable (#2877)', () => {
  const fbt = { code: 'gemini_inference_timeout', workerCode: 'first_byte_timeout', upstreamStatus: 504 }
  const fbtPolicy = classifyGeminiFailure(fbt, { attemptUpstreamStatus: 504 })
  assert.equal(fbtPolicy.reason, 'provider_timeout')
  assert.equal(fbtPolicy.schedulerErrorClass, 'timeout')
  assert.equal(fbtPolicy.retrySameAccount, false)
  assert.equal(isTransientSameAccountRetryable(fbtPolicy, 'gemini_inference_timeout', 504), false)

  const idle = { code: 'gemini_inference_timeout', workerCode: 'idle_timeout', upstreamStatus: 504 }
  const idlePolicy = classifyGeminiFailure(idle, { attemptUpstreamStatus: 504 })
  assert.equal(idlePolicy.reason, 'provider_timeout')
  assert.equal(idlePolicy.retrySameAccount, true)
  assert.equal(isTransientSameAccountRetryable(idlePolicy, 'gemini_inference_timeout', 504), true)
})

test('pre-commit first_byte_timeout unbinds sticky session and avoids same-account retry loop (#2877)', async () => {
  const envB = { ...ENV, id: 'env-timeout-b' }
  const envs = [ENV, envB]
  const deleteStickyCalls = []
  const seen = []
  let stickyNode = 'gemini_env:env-timeout-a'
  let seq = 0

  const runtime = {
    async acquireNode(params) {
      const excluded = new Set(params.excludeNodes || [])
      const candidates = params.allowedNodeKeys || []
      const preferred = stickyNode && !excluded.has(stickyNode) && candidates.includes(stickyNode) ? stickyNode : null
      const key = preferred || candidates.find((k) => !excluded.has(k))
      if (!key) throw new SchedulerApiError({ status: 429, code: 'pool_exhausted', message: 'none', retryAfterSec: 5 })
      return {
        lease_id: `lease-${++seq}`,
        lease_ttl_ms: 30_000,
        resolved_pool_id: '__default_gemini__',
        selected_node: { node_type: 'gemini_env', node_id: key.split(':').slice(1).join(':'), node_key: key },
        explain: { affinity: { why: preferred ? 'session_hit' : 'balanced' } },
      }
    },
    async switchNode(body) {
      return this.acquireNode(body.next_attempt || {})
    },
    async commitLease() {},
    async releaseLease() {},
    async deleteSticky(params) {
      deleteStickyCalls.push(params)
      stickyNode = null
    },
  }

  const scheduler = createGeminiScheduler({
    schedulerRuntime: runtime,
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: envs }
      if (op === 'get') return envs.find((e) => e.id === payload.id)
      if (op === 'infer-cancel') return { cancelled: true }
      throw new Error(`unexpected op: ${op}`)
    },
    callHostStream: async (_op, payload) => {
      seen.push(payload.id)
      return payload.id === 'env-timeout-a' ? firstByteTimeout() : sseOk('ok-from-b')
    },
    resolveProxy: () => 'socks5h://127.0.0.1:1080',
    getRoutingConfig: () => ({
      gemini: {
        sticky: { enabled: true, ttl_seconds: 3600 },
        pool: {
          strategy: 'balanced',
          max_concurrency_per_account: 4,
          timeout_ms: 120_000,
          first_byte_timeout_ms: 90_000,
        },
        failover: { max_account_switches: 2 },
      },
    }),
    sameAccountRetryDelayMs: 0,
  })

  // Turn 1 hits pre-bound env-timeout-a -> first_byte_timeout -> unbinds sticky and fails over to env-timeout-b.
  const r1 = await turn(scheduler, 'hello', 'key:test:fbt-unbind')
  assert.equal(r1.text, 'ok-from-b')
  assert.deepEqual(seen, ['env-timeout-a', 'env-timeout-b'])
  assert.ok(deleteStickyCalls.length >= 1, 'first_byte_timeout must call deleteSticky to unbind stale session')

  // Single-account pool: first_byte_timeout must NOT perform a same-account retry even when max_account_switches > 0.
  const soloSeen = []
  const soloDeleteCalls = []
  const soloScheduler = createGeminiScheduler({
    schedulerRuntime: {
      ...runtime,
      async deleteSticky(params) {
        soloDeleteCalls.push(params)
      },
    },
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: [ENV] }
      if (op === 'get') return { id: payload.id, proxy_id: 'proxy-a', auth_method: 'oauth' }
      if (op === 'infer-cancel') return { cancelled: true }
      throw new Error(`unexpected op: ${op}`)
    },
    callHostStream: async (_op, payload) => {
      soloSeen.push(payload.id)
      return firstByteTimeout()
    },
    resolveProxy: () => 'socks5h://127.0.0.1:1080',
    getRoutingConfig: () => ({
      gemini: {
        sticky: { enabled: true, ttl_seconds: 3600 },
        pool: {
          strategy: 'balanced',
          max_concurrency_per_account: 4,
          timeout_ms: 120_000,
          first_byte_timeout_ms: 90_000,
        },
        failover: { max_account_switches: 2 },
      },
    }),
    sameAccountRetryDelayMs: 0,
  })

  await assert.rejects(turn(soloScheduler, 'hello solo', 'key:test:fbt-solo'), { code: 'gemini_inference_timeout' })
  assert.equal(soloSeen.length, 1, 'single-account first_byte_timeout must not retry on the same account')
  assert.ok(soloDeleteCalls.length >= 1, 'single-account first_byte_timeout must still unbind sticky session')
})

test('request-scoped first_byte_timeout keeps sticky session binding intact', async () => {
  let call = 0
  const deleteStickyCalls = []
  let seq = 0
  const scheduler = createGeminiScheduler({
    schedulerRuntime: {
      async acquireNode(params) {
        const key = (params.allowedNodeKeys || [])[0]
        return {
          lease_id: `lease-${++seq}`,
          lease_ttl_ms: 30_000,
          resolved_pool_id: '__default_gemini__',
          selected_node: { node_type: 'gemini_env', node_id: key.split(':').slice(1).join(':'), node_key: key },
          explain: { affinity: { why: 'balanced' } },
        }
      },
      async switchNode(body) {
        return this.acquireNode(body.next_attempt || {})
      },
      async commitLease() {},
      async releaseLease() {},
      async deleteSticky(params) {
        deleteStickyCalls.push(params)
      },
    },
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments: [ENV] }
      if (op === 'get') return { id: payload.id, proxy_id: 'proxy-a', auth_method: 'oauth' }
      if (op === 'infer-cancel') return { cancelled: true }
      throw new Error(`unexpected op: ${op}`)
    },
    callHostStream: async () => {
      call += 1
      return call === 1 ? sseOk('ok') : firstByteTimeout()
    },
    resolveProxy: () => 'socks5h://127.0.0.1:1080',
    getRoutingConfig: () => ({
      gemini: {
        sticky: { enabled: true, ttl_seconds: 3600 },
        pool: {
          strategy: 'balanced',
          max_concurrency_per_account: 4,
          timeout_ms: 120_000,
          first_byte_timeout_ms: 90_000,
        },
        failover: { max_account_switches: 0 },
      },
    }),
  })
  assert.equal((await turn(scheduler, 'hello', 'key:test:req-scoped')).text, 'ok')
  await assert.rejects(turn(scheduler, 'hello again', 'key:test:req-scoped'), { code: 'gemini_inference_timeout' })
  assert.equal(deleteStickyCalls.length, 0, 'request-scoped timeout must preserve sticky session binding')
})
