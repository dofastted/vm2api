import assert from 'node:assert/strict'
import { Readable } from 'node:stream'
import test from 'node:test'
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
    fault_scope: 'request',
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
  assert.equal(last.fault_scope, undefined)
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
  assert.equal(last.fault_scope, 'request')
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
  assert.equal(last.fault_scope, 'request')
})
