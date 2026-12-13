import assert from 'node:assert/strict'
import { execFile, execFileSync } from 'node:child_process'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { Readable } from 'node:stream'
import test from 'node:test'
import { promisify } from 'node:util'
import { MultiTierCacheClient } from '../../src/lib/cache/cache-client.mjs'
import { createDirectCragClient, mapCragWorkerError } from '../../src/lib/gemini/direct-client.mjs'
import { createGeminiPublicHandler } from '../../src/lib/gemini/routes.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
import { createTurnGuard } from '../../src/lib/gemini/turn-lease.mjs'
import { deriveAccountToolIdKey, mapToolUseIdForAccount } from '../../src/lib/identity/tool-id-mapping.mjs'
import { NATIVE_TUI_CAPABILITIES } from '../../src/lib/protocol/gemini-convert.mjs'
import { SchedulerApiError } from '../../src/lib/transport/scheduler-client.mjs'

const OAUTH_ENV = {
  id: 'env-sticky-a',
  proxy_id: 'proxy-a',
  auth_state: 'authorized',
  auth_method: 'oauth',
  models_discovered: true,
  models: ['gemini-4-neon'],
  capabilities: [...NATIVE_TUI_CAPABILITIES],
}

function jsonInferError(statusCode, body) {
  const stream = new Readable({ read() {} })
  stream.statusCode = statusCode
  stream.headers = { 'content-type': 'application/json' }
  process.nextTick(() => {
    stream.push(JSON.stringify(body))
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

const TOOL_CONT_CONV = 'conv_tool_cont_stuck_42'
const TOOL_CONT_CALL = 'call_tool_cont_probe_1'

function sseAwaitingToolCall(convId = TOOL_CONT_CONV, callId = TOOL_CONT_CALL) {
  const stream = new Readable({ read() {} })
  stream.statusCode = 200
  stream.headers = { 'content-type': 'text/event-stream; charset=utf-8' }
  process.nextTick(() => {
    stream.push(
      `data: ${JSON.stringify({
        craggeminiMeta: { conversation_id: convId, awaiting_tool_results: true },
        candidates: [
          {
            content: {
              role: 'model',
              parts: [{ functionCall: { id: callId, name: 'probe_tool', args: {} } }],
            },
            finishReason: 'STOP',
          },
        ],
        usageMetadata: { promptTokenCount: 8, candidatesTokenCount: 4, totalTokenCount: 12 },
      })}\n\n`,
    )
    stream.push(null)
  })
  return stream
}

function makeCircuitPool() {
  const calls = { success: [], failure: [], probe: [] }
  const accountId = `gemini:${OAUTH_ENV.id}`
  const pool = {
    unitCircuit: {
      recordSuccess: (id) => calls.success.push(id),
      recordFailure: (id) => calls.failure.push(id),
      releaseProbe: (id) => calls.probe.push(id),
    },
    lastUsed: new Map(),
    reserveExternalCandidates(candidates, { excluded }) {
      const found = candidates.find((c) => !excluded.has(c.accountId))
      if (!found) return null
      return { selected: found, reservation: { release() {} } }
    },
  }
  return { pool, accountId, calls }
}

function makeMockGeminiRuntime() {
  let seq = 0
  return {
    async acquireNode(params) {
      const excluded = new Set(params.excludeNodes || [])
      const allowed = Array.isArray(params.allowedNodeKeys) ? params.allowedNodeKeys : []
      const key = allowed.find((k) => !excluded.has(k))
      if (!key) {
        throw new SchedulerApiError({
          status: 429,
          code: 'pool_exhausted',
          message: 'No gemini environment available',
          retryAfterSec: 5,
        })
      }
      const id = key.split(':').slice(1).join(':')
      return {
        lease_id: `gem-lease-${++seq}`,
        lease_ttl_ms: 30_000,
        resolved_pool_id: params.originPoolId || '__default_gemini__',
        selected_node: { node_type: 'gemini_env', node_id: id, node_key: key },
        explain: { affinity: { why: 'balanced' } },
      }
    },
    async switchNode(body) {
      return this.acquireNode(body.next_attempt || {})
    },
    async commitLease() {},
    async releaseLease() {},
  }
}

function hostStub(environments, inferHandler) {
  return {
    schedulerRuntime: makeMockGeminiRuntime(),
    callHost: async (op, payload) => {
      if (op === 'list') return { payload_state: 'installed', environments }
      if (op === 'get') {
        return { id: payload.id, proxy_id: payload.id === OAUTH_ENV.id ? 'proxy-a' : 'proxy-b', auth_method: 'oauth' }
      }
      if (op === 'infer-cancel') return { cancelled: true }
      throw new Error(`unexpected op: ${op}`)
    },
    callHostStream: inferHandler,
    resolveProxy: () => 'socks5h://127.0.0.1:1080',
    getRoutingConfig: () => ({
      gemini: {
        sticky: { enabled: true, ttl_seconds: 3600 },
        pool: { strategy: 'balanced', max_concurrency_per_account: 4, timeout_ms: 120_000 },
        failover: { max_account_switches: 3 },
      },
    }),
  }
}

test('two gateway processes exclude overlapping turns without locking unrelated work', {
  skip: !process.env.VM2API_TEST_REDIS_STATE_URL,
  timeout: 45_000,
}, async () => {
  const keyPrefix = `test-turn:${crypto.randomUUID()}:`
  const state = new MultiTierCacheClient({
    redisConfig: { url: process.env.VM2API_TEST_REDIS_STATE_URL, keyPrefix },
    enablePubSub: false,
  })
  const peer = async () => {
    const fixture = fileURLToPath(new URL('../fixtures/gemini-turn-peer.mjs', import.meta.url))
    const result = await promisify(execFile)(process.execPath, [fixture, keyPrefix], { timeout: 18_000 })
    return result.stdout.trim().split(/\r?\n/)
  }
  const started = Promise.withResolvers()
  const finish = Promise.withResolvers()
  const scheduler = createGeminiScheduler({
    ...hostStub([OAUTH_ENV], async () => {
      started.resolve()
      await finish.promise
      return sseOk('first')
    }),
    turnStateClient: state,
  })
  try {
    await state.connect()
    assert.equal(state.hasRedis, true)
    const first = scheduler.complete({
      model: 'gemini-4-neon',
      text: 'sample',
      inboundIdentity: { sessionId: 'shared-session' },
    })
    try {
      await Promise.race([started.promise, first])
      assert.deepEqual(await peer(), ['gemini_operation_busy', 'ok', '1'])
    } finally {
      finish.resolve()
      assert.equal((await first).text, 'first')
    }
    assert.deepEqual(await peer(), ['ok', 'ok', '2'])
  } finally {
    await state.close()
  }
})

test('shared turn ownership renews, expires after loss, and never releases a newer owner', {
  skip: !process.env.VM2API_TEST_REDIS_STATE_URL,
  timeout: 10_000,
}, async () => {
  const state = new MultiTierCacheClient({
    redisConfig: { url: process.env.VM2API_TEST_REDIS_STATE_URL, keyPrefix: `test-turn:${crypto.randomUUID()}:` },
    enablePubSub: false,
  })
  let reachable = true
  const resources = ['env:private-fixture', 'proxy:private-fixture']
  const acquire = createTurnGuard(
    {
      evalLua: (script, keys, args) => {
        assert.equal(
          keys.some((key) => key.includes('private-fixture')),
          false,
        )
        return reachable ? state.evalLua(script, keys, args) : null
      },
    },
    { ttlMs: 900 },
  )
  const peer = createTurnGuard(state)
  let original
  let replacement
  try {
    await state.connect()
    original = await acquire(resources)
    assert.ok(original)
    await new Promise((resolve) => setTimeout(resolve, 1100))
    assert.equal(original.signal.aborted, false)
    assert.equal(await peer(resources), false)
    reachable = false
    await new Promise((resolve) => setTimeout(resolve, 1050))
    assert.equal(original.signal.aborted, true)
    replacement = await peer(resources)
    assert.ok(replacement)
    reachable = true
    await original.release()
    assert.equal(await peer(resources), false)
  } finally {
    if (original) await original.release()
    if (replacement) await replacement.release()
    await state.close()
  }
})

test('unavailable shared turn state fails closed without inference or account failure', async () => {
  let sent = 0
  const outcomes = []
  const stub = hostStub([OAUTH_ENV], async () => {
    sent += 1
    return sseOk('unexpected')
  })
  stub.schedulerRuntime.releaseLease = async (_id, result) => outcomes.push(result.outcome)
  const scheduler = createGeminiScheduler({ ...stub, turnStateClient: { evalLua: async () => null } })
  await assert.rejects(scheduler.complete({ model: 'gemini-4-neon', text: 'sample' }), {
    code: 'gemini_turn_state_unavailable',
    status: 503,
    failoverable: false,
  })
  assert.equal(sent, 0)
  assert.deepEqual(outcomes, ['aborted'])
})

test('unconfirmed cancellation after ambiguous submission must not replay on the host', async () => {
  let sent = 0
  const stub = hostStub([OAUTH_ENV], async () => {
    sent += 1
    return sseOk('unexpected')
  })
  const scheduler = createGeminiScheduler({
    ...stub,
    directClient: {
      resolveTarget: async () => ({}),
      openDirectStream: async () => ({ ok: false, fallback: true, mayHaveSubmitted: true }),
      cancelDirectTurn: async () => false,
      invalidate() {},
    },
  })
  await assert.rejects(scheduler.complete({ model: 'gemini-4-neon', text: 'sample' }), {
    code: 'gemini_cancellation_unconfirmed',
    retryable: false,
    failoverable: false,
  })
  assert.equal(sent, 0)
})

test('a missing cancel response cannot hang the lease or immediately reopen the seat', { timeout: 6000 }, async () => {
  const stub = hostStub([OAUTH_ENV], async () => sseOk('alpha ### tail'))
  const callHost = stub.callHost
  let cancellations = 0
  stub.callHost = async (op, payload) => {
    if (op !== 'infer-cancel') return callHost(op, payload)
    cancellations += 1
    return new Promise(() => {})
  }
  const scheduler = createGeminiScheduler(stub)
  const result = await scheduler.stream({
    model: 'gemini-4-neon',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
    restoreContext: { stopSequences: ['###'] },
  })
  assert.equal(result.text.trim(), 'alpha')
  assert.equal(cancellations, 1)
  assert.equal(scheduler.inflightOf(OAUTH_ENV.id), 0)
  await assert.rejects(scheduler.complete({ model: 'gemini-4-neon', text: 'sample' }), {
    code: 'gemini_operation_busy',
  })
})

test('direct cancel requires a positive acknowledgement, not just HTTP 200', async () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-cancel-'))
  const socketPath = path.join(directory, 'test.sock')
  const client = createDirectCragClient({})
  const server = http.createServer((request, response) => {
    request.resume()
    response.writeHead(200, { 'content-type': 'application/json' })
    response.end(JSON.stringify({ cancelled: false }))
  })
  try {
    await new Promise((resolve, reject) => server.once('error', reject).listen(socketPath, resolve))
    const result = await client.cancelDirectTurn({ socketPath, token: 'fixture', cancelPath: '/cancel' }, 'mock-turn')
    assert.equal(result, false)
  } finally {
    client.close()
    if (server.listening) await new Promise((resolve) => server.close(resolve))
    fs.rmdirSync(directory)
  }
})

test('Antigravity rejects overlapping leases without touching the active SSE turn', { timeout: 5000 }, async () => {
  const primary = { ...OAUTH_ENV, email: 'primary@example.invalid' }
  const other = { ...OAUTH_ENV, id: 'env-sticky-b', proxy_id: 'proxy-b' }
  const sameAccount = { ...other, id: 'env-same-account', email: 'Primary@example.invalid' }
  const sameProxy = { ...OAUTH_ENV, id: 'env-same-proxy' }
  const sameIp = { ...other, id: 'env-same-ip', proxy_id: 'proxy-c' }
  const pending = new Readable({ read() {} })
  pending.statusCode = 200
  pending.headers = { 'content-type': 'text/event-stream' }
  const started = Promise.withResolvers()
  const sent = []
  const released = []
  const stub = hostStub([primary, other, sameAccount, sameProxy, sameIp], async (_op, payload) => {
    sent.push(payload)
    if (sent.length !== 1) return sseOk('next')
    started.resolve()
    return pending
  })
  stub.resolveProxyIp = (proxyId) => (proxyId === 'proxy-b' ? '192.0.2.2' : '192.0.2.1')
  stub.schedulerRuntime.releaseLease = async (id, result) => released.push([id, result.outcome])
  const scheduler = createGeminiScheduler(stub)
  const run = (env, sessionId) =>
    scheduler.stream({
      model: 'gemini-4-neon',
      geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
      inboundIdentity: { sessionId },
      stickyKey: sessionId,
      allowedEnvIds: [env.id],
      apiKeyRecord: { id: 'test-key', group_type: 'gemini' },
    })
  const first = run(primary, 'session-a')
  try {
    await started.promise
    await assert.rejects(run(primary, 'session-b'), { code: 'gemini_operation_busy' })
    await assert.rejects(run(other, 'session-a'), { code: 'gemini_operation_busy' })
    await assert.rejects(run(sameAccount, 'session-b'), { code: 'gemini_operation_busy' })
    await assert.rejects(run(sameProxy, 'session-b'), { code: 'gemini_operation_busy' })
    await assert.rejects(run(sameIp, 'session-b'), { code: 'gemini_operation_busy' })
    assert.equal(sent.length, 1)
    assert.deepEqual(released, [
      ['gem-lease-2', 'aborted'],
      ['gem-lease-3', 'aborted'],
      ['gem-lease-4', 'aborted'],
      ['gem-lease-5', 'aborted'],
      ['gem-lease-6', 'aborted'],
    ])
    assert.equal((await run(other, 'session-b')).text, 'next')
    assert.equal(scheduler.inflightOf(primary.id), 1)
  } finally {
    for await (const chunk of sseOk('original')) pending.push(chunk)
    pending.push(null)
    assert.equal((await first).text, 'original')
  }
  assert.equal(scheduler.inflightOf(primary.id), 0)
  assert.equal((await run(primary, 'session-a')).text, 'next')
  assert.equal(sent.at(-1).conversation_id, sent[0].conversation_id)
  assert.notEqual(sent.at(-1).request_id, sent[0].request_id)
  assert.equal(sent.at(-1).session_reset, undefined)
})

test('disconnecting one Antigravity stream cancels only its request and frees its seat', {
  timeout: 5000,
}, async () => {
  const other = { ...OAUTH_ENV, id: 'env-sticky-b', proxy_id: 'proxy-b' }
  const streams = new Map()
  const cancelled = []
  const ready = Promise.withResolvers()
  const stub = hostStub([OAUTH_ENV, other], async (_op, payload) => {
    if (streams.has(payload.id)) return sseOk('fresh')
    const stream = new Readable({ read() {} })
    stream.statusCode = 200
    stream.headers = { 'content-type': 'text/event-stream' }
    streams.set(payload.id, { stream, requestId: payload.request_id })
    if (streams.size === 2) ready.resolve()
    return stream
  })
  const callHost = stub.callHost
  stub.callHost = async (op, payload) => {
    if (op !== 'infer-cancel') return callHost(op, payload)
    cancelled.push(payload.request_id)
    return { cancelled: true }
  }
  const scheduler = createGeminiScheduler(stub)
  const run = (env, signal) =>
    scheduler.stream({
      model: 'gemini-4-neon',
      geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
      allowedEnvIds: [env.id],
      stickyKey: `session:${env.id}`,
      requestId: 'same-client-request-id',
      signal,
    })
  const controller = new AbortController()
  const first = run(OAUTH_ENV, controller.signal)
  const sibling = run(other)
  await ready.promise
  const { stream, requestId } = streams.get(other.id)
  try {
    controller.abort()
    await assert.rejects(first)
    assert.deepEqual(cancelled, [streams.get(OAUTH_ENV.id).requestId])
    assert.notEqual(cancelled[0], requestId)
    assert.equal(scheduler.inflightOf(other.id), 1)
    assert.equal((await run(OAUTH_ENV)).text, 'fresh')
  } finally {
    for await (const chunk of sseOk('untouched')) stream.push(chunk)
    stream.push(null)
    assert.equal((await sibling).text, 'untouched')
  }
  assert.equal(cancelled.length, 1)
})

test('Antigravity holds the lease until the early-stop cancellation returns', { timeout: 5000 }, async () => {
  const cancelling = Promise.withResolvers()
  const acknowledged = Promise.withResolvers()
  const released = []
  let requestId
  const stub = hostStub([OAUTH_ENV], async (_op, payload) => {
    requestId = payload.request_id
    return sseOk('alpha ### tail')
  })
  const callHost = stub.callHost
  stub.callHost = async (op, payload) => {
    if (op !== 'infer-cancel') return callHost(op, payload)
    cancelling.resolve(payload.request_id)
    return acknowledged.promise
  }
  stub.schedulerRuntime.releaseLease = async (id) => released.push(id)
  const scheduler = createGeminiScheduler(stub)
  const first = scheduler.stream({
    model: 'gemini-4-neon',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
    restoreContext: { stopSequences: ['###'] },
  })
  try {
    assert.equal(await cancelling.promise, requestId)
    await new Promise((resolve) => setImmediate(resolve))
    assert.deepEqual(released, [])
    assert.equal(scheduler.inflightOf(OAUTH_ENV.id), 1)
  } finally {
    acknowledged.resolve({ cancelled: true })
    assert.equal((await first).text.trim(), 'alpha')
  }
  assert.deepEqual(released, ['gem-lease-1'])
  assert.equal(scheduler.inflightOf(OAUTH_ENV.id), 0)
})

test('Antigravity fails closed before inference when prompt sanitization is disabled', async () => {
  let sent = 0
  const stub = hostStub([OAUTH_ENV], async () => {
    sent += 1
    return sseOk('unexpected')
  })
  let enabled = true
  stub.getRoutingConfig = () => ({ gemini: { waf_sanitizer: { enabled } } })
  const scheduler = createGeminiScheduler(stub)
  const request = {
    model: 'gemini-4-neon',
    inboundProtocol: 'gemini',
    rawInboundBody: { model: 'gemini-4-neon', contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
  }
  const denied = { code: 'gemini_waf_required', status: 503, retryable: false, failoverable: false }
  await assert.rejects(scheduler.stream({ ...request, promptPolicy: { wafSanitizer: { enabled: false } } }), denied)
  enabled = false
  await assert.rejects(scheduler.stream(request), denied)
  assert.equal(sent, 0)
  assert.equal(scheduler.inflightOf(OAUTH_ENV.id), 0)
})

test('mapCragWorkerError maps upstream 403 by upstream_reason (TOS, region, bare)', () => {
  const tos = mapCragWorkerError(502, {
    code: 'upstream_http',
    upstream_status: 403,
    upstream_reason: 'TOS_VIOLATION',
  })
  assert.equal(tos.code, 'gemini_account_ineligible')
  assert.equal(tos.status, 403)

  const region = mapCragWorkerError(502, {
    code: 'upstream_http',
    upstream_status: 403,
    upstream_reason: 'UNSUPPORTED_REGION',
  })
  assert.equal(region.code, 'gemini_location_unsupported')

  const bare = mapCragWorkerError(502, { code: 'upstream_http', upstream_status: 403 })
  assert.equal(bare.code, 'gemini_location_unsupported')

  const multi = mapCragWorkerError(502, {
    code: 'upstream_http',
    upstream_status: 403,
    message: '403 UNSUPPORTED_REGION and TOS_VIOLATION',
  })
  assert.equal(multi.code, 'gemini_account_ineligible')
})

test('mapCragWorkerError maps tool_continuation_aborted to gemini_session_conflict (409)', () => {
  const mapped = mapCragWorkerError(409, {
    code: 'tool_continuation_aborted',
    error: 'suspended tool slot cannot accept prompt turn',
    upstream_status: 409,
  })
  assert.equal(mapped.code, 'gemini_session_conflict')
  assert.equal(mapped.status, 409)
  assert.equal(mapped.upstreamStatus, 409)
})

test('gemini_session_conflict recovers on the same account without touching the JS unit circuit', async () => {
  const { pool, calls } = makeCircuitPool()
  const inferCalls = []
  let attempt = 0

  const scheduler = createGeminiScheduler({
    ...hostStub([OAUTH_ENV], async (_op, payload) => {
      inferCalls.push(payload)
      attempt += 1
      if (attempt === 1) {
        return jsonInferError(409, { code: 'tool_continuation_aborted', message: 'aborted', error: 'aborted' })
      }
      return sseOk('recovered marker')
    }),
    poolScheduler: pool,
  })

  const turn = await scheduler.stream({
    model: 'gemini-4-neon',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'continue after tool' }] }] },
    stickyKey: 'key:test:session-409',
    apiKeyRecord: { id: 'key-test', group_type: 'gemini' },
  })

  assert.equal(turn.text, 'recovered marker')
  assert.equal(inferCalls.length, 2)
  // Gemini no longer drives the JS unit circuit (#2461); the conflict is retried on the same account and nothing is recorded there.
  assert.deepEqual(calls.failure, [])
  assert.deepEqual(calls.probe, [])
  assert.deepEqual(calls.success, [])
  assert.equal(turn.attempt_count, 2)
})

test('converted SSE preserves nested retry controls and their precedence', async () => {
  for (const controls of [
    { error: { details: { retryable: false, failoverable: false } } },
    { details: { retryable: false, failoverable: false } },
    { retryable: false, failoverable: false, error: { retryable: true, failoverable: true } },
    { error: { retryable: false, failoverable: false, details: { retryable: true, failoverable: true } } },
  ]) {
    const seen = []
    const scheduler = createGeminiScheduler({
      ...hostStub([OAUTH_ENV, { ...OAUTH_ENV, id: 'env-flags-b' }], async (_op, payload) => {
        seen.push(payload.id)
        if (seen.length > 1) return sseOk('unexpected replay')
        const body = {
          ...controls,
          status: 502,
          error: { code: 'acp_process_failed', message: 'failed', ...controls.error },
        }
        const response = Readable.from([`event: error\ndata: ${JSON.stringify(body)}\n\n`])
        response.statusCode = 200
        response.headers = { 'content-type': 'text/event-stream' }
        return response
      }),
    })
    await assert.rejects(
      () => scheduler.complete({ model: 'gemini-4-neon', text: 'continue', stickyKey: 'nested-no-replay' }),
      (err) => err.code === 'gemini_inference_invalid_output' && err.retryable === false && err.failoverable === false,
    )
    assert.deepEqual(seen, [OAUTH_ENV.id])
  }
})

test('gemini_session_conflict retries on same account with fresh conversation_id, without account switch', async () => {
  const envB = { ...OAUTH_ENV, id: 'env-sticky-b', proxy_id: 'proxy-b' }
  const inferCalls = []
  let attempt = 0

  const scheduler = createGeminiScheduler({
    ...hostStub([OAUTH_ENV, envB], async (_op, payload) => {
      inferCalls.push({ id: payload.id, convId: payload.body?.conversation_id })
      attempt += 1
      if (attempt === 1) {
        return jsonInferError(409, { code: 'tool_continuation_aborted', error: 'aborted' })
      }
      return sseOk('OK409')
    }),
  })

  const sticky = 'key:test:paired-1837'
  const turn = await scheduler.stream({
    model: 'gemini-4-neon',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'print marker' }] }] },
    stickyKey: sticky,
    apiKeyRecord: { id: 'key-test', group_type: 'gemini' },
  })

  assert.equal(turn.text, 'OK409')
  assert.equal(inferCalls.length, 2)
  assert.equal(inferCalls[0].id, OAUTH_ENV.id)
  assert.equal(inferCalls[1].id, OAUTH_ENV.id, 'session conflict retry must stay on the same account')
  assert.ok(inferCalls[0].convId)
  assert.ok(inferCalls[1].convId)
  assert.notEqual(inferCalls[1].convId, inferCalls[0].convId, 'retry must mint a fresh outbound conversation_id')
  assert.equal(turn.attempts?.[0]?.action, 'session_retry')
})

test('gemini_session_conflict on tool continuation retries with new conv (mas=3)', async () => {
  const inferCalls = []
  let inferNo = 0

  const scheduler = createGeminiScheduler({
    ...hostStub([OAUTH_ENV], async (_op, payload) => {
      inferNo += 1
      inferCalls.push({ n: inferNo, convId: payload.body?.conversation_id })
      if (inferNo === 1) return sseAwaitingToolCall()
      if (inferNo === 2) {
        return jsonInferError(409, { code: 'tool_continuation_aborted', error: 'aborted' })
      }
      return sseOk('continuation recovered')
    }),
  })

  const apiKey = { id: 'key-test', group_type: 'gemini' }
  const userBody = { contents: [{ role: 'user', parts: [{ text: 'after tool' }] }] }

  await scheduler.stream({
    model: 'gemini-4-neon',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'emit tool' }] }] },
    stickyKey: 'key:test:tool-cont-mas3',
    apiKeyRecord: apiKey,
  })

  const turn = await scheduler.stream({
    model: 'gemini-4-neon',
    geminiBody: userBody,
    stickyKey: 'key:test:tool-cont-mas3',
    continuationCallIds: [TOOL_CONT_CALL],
    apiKeyRecord: apiKey,
  })

  assert.equal(turn.text, 'continuation recovered')
  assert.equal(inferCalls.length, 3)
  assert.equal(inferCalls[1].convId, TOOL_CONT_CONV)
  assert.notEqual(inferCalls[2].convId, TOOL_CONT_CONV, 'session conflict retry must not reuse continuation conv id')
})

test('gemini_session_conflict on tool continuation clears binding when mas=0', async () => {
  const inferCalls = []
  let inferNo = 0

  const scheduler = createGeminiScheduler({
    ...hostStub([OAUTH_ENV], async (_op, payload) => {
      inferNo += 1
      inferCalls.push({ convId: payload.body?.conversation_id })
      if (inferNo === 1) return sseAwaitingToolCall()
      if (inferNo === 2) {
        return jsonInferError(409, { code: 'tool_continuation_aborted', error: 'aborted' })
      }
      return sseOk('fresh binding')
    }),
    getRoutingConfig: () => ({
      gemini: {
        sticky: { enabled: true, ttl_seconds: 3600 },
        pool: { strategy: 'balanced', max_concurrency_per_account: 4, timeout_ms: 120_000 },
        failover: { max_account_switches: 0 },
      },
    }),
  })

  const apiKey = { id: 'key-test', group_type: 'gemini' }
  const userBody = { contents: [{ role: 'user', parts: [{ text: 'after tool' }] }] }

  await scheduler.stream({
    model: 'gemini-4-neon',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'emit tool' }] }] },
    stickyKey: 'key:test:tool-cont-mas0',
    apiKeyRecord: apiKey,
  })

  try {
    await scheduler.stream({
      model: 'gemini-4-neon',
      geminiBody: userBody,
      stickyKey: 'key:test:tool-cont-mas0',
      continuationCallIds: [TOOL_CONT_CALL],
      apiKeyRecord: apiKey,
    })
    assert.fail('expected gemini_session_conflict')
  } catch (err) {
    assert.equal(err.code, 'gemini_session_conflict')
    assert.equal(err.attemptCount, 1)
  }
  assert.equal(inferCalls[1].convId, TOOL_CONT_CONV)

  const third = await scheduler.stream({
    model: 'gemini-4-neon',
    geminiBody: userBody,
    stickyKey: 'key:test:tool-cont-mas0',
    continuationCallIds: [TOOL_CONT_CALL],
    apiKeyRecord: apiKey,
  })
  assert.equal(third.text, 'fresh binding')
  assert.notEqual(inferCalls[2].convId, TOOL_CONT_CONV, 'cleared tool continuation must not reuse stuck conv id')
})

test('gemini_session_conflict clears sticky when max_account_switches is 0 (no retry)', async () => {
  const inferCalls = []
  let attempt = 0
  const sticky = 'key:test:mas0-sticky-clear'

  const scheduler = createGeminiScheduler({
    ...hostStub([OAUTH_ENV], async (_op, payload) => {
      inferCalls.push({ convId: payload.body?.conversation_id })
      attempt += 1
      if (attempt === 1) return sseOk('seed sticky')
      if (attempt === 2) {
        return jsonInferError(409, { code: 'tool_continuation_aborted', error: 'aborted' })
      }
      return sseOk('after clear')
    }),
    getRoutingConfig: () => ({
      gemini: {
        sticky: { enabled: true, ttl_seconds: 3600 },
        pool: { strategy: 'balanced', max_concurrency_per_account: 4, timeout_ms: 120_000 },
        failover: { max_account_switches: 0 },
      },
    }),
  })

  const apiKey = { id: 'key-test', group_type: 'gemini' }
  const body = { contents: [{ role: 'user', parts: [{ text: 'x' }] }] }

  const first = await scheduler.stream({
    model: 'gemini-4-neon',
    geminiBody: body,
    stickyKey: sticky,
    apiKeyRecord: apiKey,
  })
  assert.equal(first.text, 'seed sticky')
  const boundConv = inferCalls[0].convId
  assert.ok(boundConv)

  try {
    await scheduler.stream({
      model: 'gemini-4-neon',
      geminiBody: body,
      stickyKey: sticky,
      apiKeyRecord: apiKey,
    })
    assert.fail('expected gemini_session_conflict')
  } catch (err) {
    assert.equal(err.code, 'gemini_session_conflict')
    assert.equal(err.attemptCount, 1)
  }
  assert.equal(inferCalls[1].convId, boundConv)

  const third = await scheduler.stream({
    model: 'gemini-4-neon',
    geminiBody: body,
    stickyKey: sticky,
    apiKeyRecord: apiKey,
  })
  assert.equal(third.text, 'after clear')
  assert.notEqual(inferCalls[2].convId, boundConv, 'sticky clear must drop bound conversation after session conflict')
})

test('an explicit non-retryable session conflict is not replayed on the same account', async () => {
  const inferCalls = []
  const scheduler = createGeminiScheduler({
    ...hostStub([OAUTH_ENV], async (_op, payload) => {
      inferCalls.push(payload)
      return jsonInferError(409, {
        code: 'tool_continuation_aborted',
        message: 'do not replay this turn',
        retryable: false,
        failoverable: false,
      })
    }),
  })
  await assert.rejects(
    () => scheduler.complete({ model: 'gemini-4-neon', text: 'continue', stickyKey: 'no-conflict-replay' }),
    (err) => err.code === 'gemini_session_conflict' && err.retryable === false,
  )
  assert.equal(inferCalls.length, 1, 'retryable:false must also disable the special conflict recovery')
})

test('gemini_session_conflict is only retried once (no infinite retry)', async () => {
  const inferCalls = []

  const scheduler = createGeminiScheduler({
    ...hostStub([OAUTH_ENV], async (_op, payload) => {
      inferCalls.push(payload.id)
      return jsonInferError(409, { code: 'tool_continuation_aborted', error: 'aborted' })
    }),
  })

  try {
    await scheduler.stream({
      model: 'gemini-4-neon',
      geminiBody: { contents: [{ role: 'user', parts: [{ text: 'fail twice' }] }] },
      stickyKey: 'key:test:no-infinite',
      apiKeyRecord: { id: 'key-test', group_type: 'gemini' },
    })
    assert.fail('expected gemini_session_conflict')
  } catch (err) {
    assert.equal(err.code, 'gemini_session_conflict')
    assert.equal(err.status, 409)
    assert.equal(err.attemptCount, 2)
  }
  assert.equal(inferCalls.length, 2)
  assert.equal(inferCalls[0], inferCalls[1])
})

test('real host resident/shard error envelopes stop replay and invalidate damaged conversations', async () => {
  const fixtures = JSON.parse(
    execFileSync(
      'python3',
      ['-B', fileURLToPath(new URL('../fixtures/gemini-host-error-envelope.py', import.meta.url))],
      { encoding: 'utf8' },
    ),
  )
  for (const { mode, status, body, stream } of fixtures.flatMap((item) => [item, { ...item, stream: true }])) {
    assert.equal(status, 502, mode)
    assert.equal(body.worker_code, 'partial_output_nonretryable', mode)
    assert.equal(body.retryable, false, mode)
    assert.equal(body.failoverable, false, mode)
    assert.equal(body.upstream_status, 409, mode)
    const seen = []
    const scheduler = createGeminiScheduler({
      ...hostStub([OAUTH_ENV, { ...OAUTH_ENV, id: 'env-host-error-b' }], async (_op, payload) => {
        seen.push(payload.body?.conversation_id)
        if (seen.length !== 2) return sseOk('ok')
        if (!stream) return jsonInferError(status, body)
        const response = Readable.from([`event: error\ndata: ${JSON.stringify({ error: body })}\n\n`])
        response.statusCode = 200
        response.headers = { 'content-type': 'text/event-stream' }
        return response
      }),
    })
    const params = { model: 'gemini-4-neon', text: 'continue', stickyKey: `host-${mode}` }
    await scheduler.complete(params)
    await assert.rejects(
      () => scheduler.complete(params),
      (err) =>
        err.code === 'gemini_inference_invalid_output' &&
        err.workerCode === 'partial_output_nonretryable' &&
        err.attemptCount === 1,
    )
    assert.equal(seen.length, 2, mode)
    await scheduler.complete(params)
    assert.notEqual(seen[2], seen[0], `${mode}: caller retry must not reuse the damaged binding`)
  }
})

test('Step 2: partial_output_nonretryable maps to non-retryable 502 without _r1 auto-retry while invalidating damaged session binding', async () => {
  const mapped = mapCragWorkerError(409, {
    code: 'partial_output_nonretryable',
    error: 'partial tool side effect emitted before abort',
  })
  assert.equal(mapped.status, 502)
  assert.equal(mapped.code, 'gemini_inference_invalid_output')
  assert.equal(mapped.workerCode, 'partial_output_nonretryable')
  assert.equal(mapped.retryable, false)
  assert.equal(mapped.failoverable, false)

  const seenConvs = []
  let callNo = 0
  const { pool, calls } = makeCircuitPool()
  const scheduler = createGeminiScheduler({
    ...hostStub([OAUTH_ENV, { ...OAUTH_ENV, id: 'env-oauth-2' }], async (_op, payload) => {
      seenConvs.push({ id: payload.id, convId: payload.conversation_id || payload.body?.conversation_id })
      callNo += 1
      if (callNo === 1) return sseOk('turn 1 ok')
      if (callNo === 2) {
        return jsonInferError(409, {
          code: 'partial_output_nonretryable',
          error: 'partial output already emitted',
        })
      }
      return sseOk('turn 3 fresh conv')
    }),
    poolScheduler: pool,
  })
  const apiKey = { id: 'key-partial', group_type: 'gemini' }
  const body = { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] }
  const sticky = 'key:partial:sticky'

  await scheduler.stream({ model: 'gemini-4-neon', geminiBody: body, stickyKey: sticky, apiKeyRecord: apiKey })
  assert.equal(seenConvs.length, 1)
  const firstConv = seenConvs[0].convId
  assert.ok(firstConv)

  await assert.rejects(
    () => scheduler.stream({ model: 'gemini-4-neon', geminiBody: body, stickyKey: sticky, apiKeyRecord: apiKey }),
    (err) => err?.status === 502 && err?.code === 'gemini_inference_invalid_output' && err?.attemptCount === 1,
  )
  // Must NOT auto-retry with _r1 or switch to env-oauth-2, and must NOT increment unitCircuit
  assert.equal(seenConvs.length, 2)
  assert.equal(calls.failure.length, 0)

  // Subsequent caller retry gets a fresh conversation_id (damaged binding was invalidated)
  await scheduler.stream({ model: 'gemini-4-neon', geminiBody: body, stickyKey: sticky, apiKeyRecord: apiKey })
  assert.equal(seenConvs.length, 3)
  assert.notEqual(seenConvs[2].convId, firstConv)
})

test('Step 2: 1800s rolling conversation memory TTL refresh + true LRU eviction without Map.clear()', async () => {
  let nowMs = 1_700_000_000_000
  let conflictNext = false
  const scheduler = createGeminiScheduler({
    now: () => nowMs,
    ...hostStub([OAUTH_ENV], async () => {
      if (conflictNext) {
        conflictNext = false
        return jsonInferError(409, { code: 'session_conflict', error: 'concurrent turn' })
      }
      return sseOk('ok')
    }),
  })
  const apiKey = { id: 'key-lru', group_type: 'gemini' }
  const body = { contents: [{ role: 'user', parts: [{ text: 'ping' }] }] }

  const sendTurn = (stickyKey) =>
    scheduler.stream({
      model: 'gemini-4-neon',
      geminiBody: body,
      conversationId: stickyKey,
      stickyKey,
      apiKeyRecord: apiKey,
    })

  const rotateToR1 = async (stickyKey) => {
    conflictNext = true
    const res = await sendTurn(stickyKey)
    assert.match(res.conversation_id, /^cs_[a-f0-9]{24}_r1$/, `${stickyKey} must rotate to _r1`)
    return {
      r1Conv: res.conversation_id,
      baseConv: res.conversation_id.replace(/_r1$/, ''),
    }
  }

  // 1. Rolling 1800s TTL: hit at +1200s extends life past +2400s (retains _r1); idle >1800s expires back to base cs_<24hex>
  const expiryCheck = await rotateToR1('sticky-expiry-check')

  nowMs += 1200 * 1000 // +20m (< 30m): hits & refreshes expiresAt to +30m from now
  assert.equal((await sendTurn('sticky-expiry-check')).conversation_id, expiryCheck.r1Conv)

  nowMs += 1200 * 1000 // +40m from start, +20m from last hit: MUST still remember _r1 thanks to rolling refresh!
  assert.equal((await sendTurn('sticky-expiry-check')).conversation_id, expiryCheck.r1Conv)

  nowMs += 1801 * 1000 // +30m 1s idle (> 1800s): outboundConversationMemory entry expires -> falls back to base cs_<24hex>
  assert.equal((await sendTurn('sticky-expiry-check')).conversation_id, expiryCheck.baseConv)

  // Clear sticky-expiry-check by advancing past 1800s so LRU test starts from clean 0 active entries
  nowMs += 1801 * 1000

  // 2. Fill outboundConversationMemory to CONV_MEMORY_MAX (4096) with rotated _r1 sentinels:
  //    [sticky-rolling(_r1), sticky-fill-0(_r1), sticky-fill-1(_r1), sticky-fill-2 .. sticky-fill-4094(_r1)]
  const rRolling = await rotateToR1('sticky-rolling')
  const rFill0 = await rotateToR1('sticky-fill-0')
  const rFill1 = await rotateToR1('sticky-fill-1')
  for (let i = 2; i < 4094; i += 1) {
    await sendTurn(`sticky-fill-${i}`)
  }
  const rFill4094 = await rotateToR1('sticky-fill-4094')

  // Touch sticky-rolling and sticky-fill-0 so they move to MRU tail and sticky-fill-1 becomes the exact LRU head victim
  assert.equal((await sendTurn('sticky-rolling')).conversation_id, rRolling.r1Conv)
  assert.equal((await sendTurn('sticky-fill-0')).conversation_id, rFill0.r1Conv)

  // Insert 4097th distinct sticky key -> sweeps expired (none) and evicts ONLY sticky-fill-1 (NOT Map.clear()!)
  await sendTurn('sticky-overflow-new')

  // Surviving entries MUST still carry _r1 (if Map.clear() ran, all 3 would drop _r1 and FAIL!)
  assert.equal((await sendTurn('sticky-rolling')).conversation_id, rRolling.r1Conv, 'MRU sticky-rolling must keep _r1')
  assert.equal((await sendTurn('sticky-fill-0')).conversation_id, rFill0.r1Conv, 'MRU sticky-fill-0 must keep _r1')
  assert.equal(
    (await sendTurn('sticky-fill-4094')).conversation_id,
    rFill4094.r1Conv,
    'recent sticky-fill-4094 must keep _r1',
  )

  // Meanwhile, the exact LRU oldest untouched entry sticky-fill-1 MUST have been evicted back to bare cs_<24hex>
  assert.equal(
    (await sendTurn('sticky-fill-1')).conversation_id,
    rFill1.baseConv,
    'LRU victim sticky-fill-1 must be evicted and fall back to base cs_<24hex>',
  )
})

test('long 128-char requestId preserves distinct _a2 suffix on session_retry and terminal 409 reports request_protocol without node cooldown', async () => {
  const seenRequestIds = []
  const releasedLeases = []
  const baseRt = makeMockGeminiRuntime()
  const runtime = {
    ...baseRt,
    async releaseLease(leaseId, body) {
      releasedLeases.push({ leaseId, ...(body || {}) })
    },
  }

  let attempt = 0
  const scheduler = createGeminiScheduler({
    ...hostStub([OAUTH_ENV], async (_op, payload) => {
      seenRequestIds.push(payload.request_id)
      attempt += 1
      if (attempt === 1) {
        return jsonInferError(409, {
          code: 'duplicate_request',
          error: 'request_id already active or submitted on this account',
        })
      }
      return sseOk('dedup-recovered')
    }),
    schedulerRuntime: runtime,
  })

  const maxLenReqId = `req_${'x'.repeat(124)}`
  assert.equal(maxLenReqId.length, 128)
  const okTurn = await scheduler.stream({
    model: 'gemini-4-neon',
    requestId: maxLenReqId,
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
    stickyKey: 'key:test:long-req-id',
    apiKeyRecord: { id: 'key-test', group_type: 'gemini' },
  })
  assert.equal(okTurn.text, 'dedup-recovered')
  assert.equal(seenRequestIds.length, 2)
  assert.ok(seenRequestIds[0].length <= 128)
  assert.ok(seenRequestIds[1].length <= 128)
  assert.notEqual(seenRequestIds[0], maxLenReqId)
  assert.ok(seenRequestIds[1].endsWith('_a2'), `expected _a2 suffix on retry request_id, got ${seenRequestIds[1]}`)
  assert.equal(seenRequestIds[1], `${seenRequestIds[0]}_a2`)
  assert.notEqual(seenRequestIds[1], seenRequestIds[0])

  // Even when a session_conflict is wrapped with HTTP 502 and retryable=false, lease release reports request_protocol (never server5xx).
  releasedLeases.length = 0
  const wrappedScheduler = createGeminiScheduler({
    ...hostStub([OAUTH_ENV], async () =>
      jsonInferError(502, {
        code: 'session_conflict',
        error: 'session busy',
        retryable: false,
        failoverable: false,
      }),
    ),
    schedulerRuntime: runtime,
  })
  await assert.rejects(
    () =>
      wrappedScheduler.stream({
        model: 'gemini-4-neon',
        geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] },
        stickyKey: 'key:test:wrapped-conflict',
        apiKeyRecord: { id: 'key-test', group_type: 'gemini' },
      }),
    (err) => err?.code === 'gemini_session_conflict',
  )
  assert.equal(releasedLeases.length, 1)
  assert.equal(releasedLeases[0].error_class, 'request_protocol')
})

test('cross-account switch purifies conversation_id, thinking signatures, turn metadata, and tool IDs while preserving Turn 3 cache stability', async () => {
  const ENV_A = { ...OAUTH_ENV, id: 'env-purify-a', proxy_id: 'proxy-a' }
  const ENV_B = { ...OAUTH_ENV, id: 'env-purify-b', proxy_id: 'proxy-b' }
  const callId1 = 'call_0aa4dd118a08484aad324cf883bf11fc'
  const callId2 = 'call_1bb5ee229b19595bbe435dg994cg22gd'
  const seedB = deriveAccountToolIdKey(`gemini:${ENV_B.id}`)
  const mappedCall1B = mapToolUseIdForAccount(seedB, callId1)
  const mappedCall2B = mapToolUseIdForAccount(seedB, callId2)

  let activeTarget = ENV_A.id
  let failEnvA = false
  const directCalls = []
  const directClient = {
    async resolveTarget({ id }) {
      return {
        id,
        protocolCapabilities: { internal_wire_protocols: ['gemini'], acp_admission_v1: true },
      }
    },
    invalidate() {},
    async openDirectStream(target, opts) {
      directCalls.push({ accountId: target.id, ...opts })
      if (target.id === ENV_A.id && failEnvA) {
        const err = new Error('temporary upstream 503')
        err.status = 503
        err.upstreamStatus = 503
        err.retryable = true
        err.failoverable = true
        return { ok: false, fallback: false, error: err }
      }
      if (directCalls.length === 1) {
        return { ok: true, res: sseAwaitingToolCall(opts.conversationId, callId1) }
      }
      if (target.id === ENV_B.id && directCalls.filter((c) => c.accountId === ENV_B.id).length === 1) {
        // Turn 2 on ENV_B emits a tool call in ENV_B's upstream ID space; scheduler must unmap back to callId2.
        return { ok: true, res: sseAwaitingToolCall(opts.conversationId, mappedCall2B) }
      }
      return { ok: true, res: sseOk('turn3-ok') }
    },
  }

  let seq = 0
  const runtime = {
    async acquireNode(params) {
      const excluded = new Set(params.excludeNodes || [])
      const allowed = Array.isArray(params.allowedNodeKeys) ? params.allowedNodeKeys : []
      const preferredKey = `gemini_env:${activeTarget}`
      const key =
        (!excluded.has(preferredKey) && allowed.includes(preferredKey) ? preferredKey : null) ||
        allowed.find((k) => !excluded.has(k))
      if (!key) throw new Error('no node')
      const id = key.split(':').slice(1).join(':')
      return {
        lease_id: `purify-lease-${++seq}`,
        lease_ttl_ms: 30_000,
        resolved_pool_id: '__default_gemini__',
        selected_node: { node_type: 'gemini_env', node_id: id, node_key: key },
        explain: { affinity: { why: 'sticky' } },
      }
    },
    async switchNode(body) {
      return this.acquireNode(body.next_attempt || {})
    },
    async commitLease() {},
    async releaseLease() {},
  }

  const scheduler = createGeminiScheduler({
    ...hostStub([ENV_A, ENV_B], async () => sseOk('unused')),
    schedulerRuntime: runtime,
    directClient,
  })
  const apiKey = { id: 'key-purify', group_type: 'gemini' }
  const stickyKey = 'key:purify:cross-account'

  const toolsDecl = [
    {
      functionDeclarations: [
        { name: 'probe_tool', description: 'probe' },
        { name: 'idless_tool', description: 'idless' },
      ],
    },
  ]

  // Turn 1 on ENV_A
  const turn1Body = {
    model: 'gemini-4-neon',
    tools: toolsDecl,
    contents: [{ role: 'user', parts: [{ text: 'list files' }] }],
  }
  const turn1 = await scheduler.stream({
    model: 'gemini-4-neon',
    inboundProtocol: 'gemini',
    rawInboundBody: turn1Body,
    geminiBody: turn1Body,
    conversationId: stickyKey,
    stickyKey,
    apiKeyRecord: apiKey,
  })
  assert.equal(turn1.toolCalls[0].id, callId1)
  const convA = directCalls[0].conversationId
  assert.match(convA, /^cs_[a-f0-9]{24}$/)

  // Turn 2: ENV_A fails over to ENV_B; client sends history containing thoughtSignature, explicit callId1, and ID-less pair
  failEnvA = true
  const turn2Body = {
    model: 'gemini-4-neon',
    tools: toolsDecl,
    contents: [
      { role: 'user', parts: [{ text: 'list files' }] },
      {
        role: 'model',
        parts: [
          { thought: true, text: 'env-a secret thought', thoughtSignature: 'sig-a-thought' },
          { functionCall: { id: callId1, name: 'probe_tool', args: {} }, thoughtSignature: 'sig-a-fc' },
          { functionCall: { name: 'idless_tool', args: {} }, thought_signature: 'sig-a-idless' },
        ],
      },
      {
        role: 'user',
        parts: [
          { functionResponse: { id: callId1, name: 'probe_tool', response: { ok: true } } },
          { functionResponse: { name: 'idless_tool', response: { ok: true } } },
        ],
      },
    ],
  }
  const passthroughFrames = []
  const turn2 = await scheduler.stream({
    model: 'gemini-4-neon',
    inboundProtocol: 'gemini',
    rawInboundBody: turn2Body,
    geminiBody: turn2Body,
    conversationId: stickyKey,
    stickyKey,
    continuationCallIds: [callId1],
    passthroughHeaders: {
      'x-codex-turn-metadata': 'stale-env-a-meta',
      'x-codex-exclude-stream-fields': 'keep-this-header',
    },
    wantStream: true,
    onRawSseFrame: (frame) => passthroughFrames.push(frame),
    apiKeyRecord: apiKey,
  })

  const callB2 = directCalls.find((c) => c.accountId === ENV_B.id)
  assert.ok(callB2, 'Turn 2 must fail over to ENV_B')
  assert.match(
    callB2.conversationId,
    /^cs_[a-f0-9]{24}$/,
    'cross-account switch must mint clean uncorrelated cs_<24hex>',
  )
  assert.notEqual(callB2.conversationId, convA, 'must not reuse ENV_A conversation_id')
  assert.equal(callB2.conversationId.startsWith(convA), false, 'must not append _r1 to ENV_A prefix')
  assert.equal(callB2.sessionReset, true)
  assert.equal(callB2.stripThoughtSignatures, true)
  assert.equal(callB2.passthroughHeaders?.['x-codex-turn-metadata'], undefined)
  assert.equal(callB2.passthroughHeaders?.['x-codex-exclude-stream-fields'], 'keep-this-header')

  const b2ModelParts = callB2.bodyObj.contents[1].parts
  assert.equal(b2ModelParts.length, 2, 'thought part must be stripped')
  assert.equal(b2ModelParts[0].thoughtSignature, undefined)
  assert.equal(b2ModelParts[0].functionCall.id, mappedCall1B, 'explicit tool ID must map to ENV_B Feistel space')
  assert.equal(b2ModelParts[1].thought_signature, undefined)
  assert.equal('id' in b2ModelParts[1].functionCall, false, 'ID-less Gemini functionCall must remain ID-less')
  assert.equal(callB2.bodyObj.contents[2].parts[0].functionResponse.id, mappedCall1B)
  assert.equal('id' in callB2.bodyObj.contents[2].parts[1].functionResponse, false)

  // Upstream mappedCall2B in SSE response MUST unmap back to client-space callId2
  assert.equal(turn2.toolCalls[0].id, callId2, 'collected toolCalls must unmap back to client-space ID')
  assert.ok(
    passthroughFrames.some((f) => f.includes(callId2) && !f.includes(mappedCall2B)),
    'SSE passthrough frames must unmap upstream tool ID back to client-space ID',
  )

  // Turn 3: Same ENV_B with full Turn 1+2 history still containing callId1 & thoughtSignature
  activeTarget = ENV_B.id
  const turn3Body = {
    model: 'gemini-4-neon',
    tools: toolsDecl,
    contents: [
      ...turn2Body.contents,
      {
        role: 'model',
        parts: [{ functionCall: { id: callId2, name: 'probe_tool', args: {} }, thoughtSignature: 'sig-b' }],
      },
      { role: 'user', parts: [{ functionResponse: { id: callId2, name: 'probe_tool', response: { ok: 2 } } }] },
    ],
  }
  const turn3 = await scheduler.stream({
    model: 'gemini-4-neon',
    inboundProtocol: 'gemini',
    rawInboundBody: turn3Body,
    geminiBody: turn3Body,
    conversationId: stickyKey,
    stickyKey,
    continuationCallIds: [callId2],
    passthroughHeaders: { 'x-codex-turn-metadata': 'still-strip-on-purified-turn' },
    apiKeyRecord: apiKey,
  })
  assert.equal(turn3.text, 'turn3-ok')

  const callsOnB = directCalls.filter((c) => c.accountId === ENV_B.id)
  assert.equal(callsOnB.length, 2)
  const callB3 = callsOnB[1]
  assert.equal(
    callB3.conversationId,
    callB2.conversationId,
    'Turn 3 on ENV_B MUST reuse Turn 2 conversationId for KV cache',
  )
  assert.equal(callB3.sessionReset, false, 'Turn 3 on same ENV_B must NOT trigger sessionReset')
  assert.equal(callB3.stripThoughtSignatures, true, 'Turn 3 must keep sessionPurified active')
  assert.equal(callB3.passthroughHeaders?.['x-codex-turn-metadata'], undefined)
  assert.equal(
    callB3.bodyObj.contents[1].parts[0].functionCall.id,
    mappedCall1B,
    'Turn 3 prefix tool ID must stay byte-identical to Turn 2 for KV cache hit',
  )
  assert.equal(callB3.bodyObj.contents[3].parts[0].functionCall.id, mappedCall2B)
  assert.equal(callB3.bodyObj.contents[3].parts[0].thoughtSignature, undefined)
})

test('cross-account tool ownership triggers purification even after outboundConversationMemory TTL expiry', async () => {
  const ENV_A = { ...OAUTH_ENV, id: 'env-ttl-a', proxy_id: 'proxy-a' }
  const ENV_B = { ...OAUTH_ENV, id: 'env-ttl-b', proxy_id: 'proxy-b' }
  const callId = 'call_2cc6ff33ac2a6a6ccf546ehaa5dh33he'
  const seedB = deriveAccountToolIdKey(`gemini:${ENV_B.id}`)
  const mappedCallB = mapToolUseIdForAccount(seedB, callId)

  let nowMs = 2_000_000
  let activeTarget = ENV_A.id
  const seen = []
  let seq = 0
  const runtime = {
    async acquireNode(params) {
      const key = `gemini_env:${activeTarget}`
      return {
        lease_id: `ttl-lease-${++seq}`,
        lease_ttl_ms: 30_000,
        resolved_pool_id: '__default_gemini__',
        selected_node: { node_type: 'gemini_env', node_id: activeTarget, node_key: key },
        explain: { affinity: { why: 'forced' } },
      }
    },
    async switchNode(body) {
      return this.acquireNode(body.next_attempt || {})
    },
    async commitLease() {},
    async releaseLease() {},
  }

  const scheduler = createGeminiScheduler({
    ...hostStub([ENV_A, ENV_B], async (_op, payload) => {
      seen.push(payload)
      if (seen.length === 1) return sseAwaitingToolCall(payload.conversation_id, callId)
      return sseOk('post-ttl-purified')
    }),
    schedulerRuntime: runtime,
    now: () => nowMs,
  })
  const apiKey = { id: 'key-ttl-purify', group_type: 'gemini' }
  const stickyKey = 'key:ttl-purify'

  await scheduler.stream({
    model: 'gemini-4-neon',
    inboundProtocol: 'gemini',
    rawInboundBody: { model: 'gemini-4-neon', contents: [{ role: 'user', parts: [{ text: 'go' }] }] },
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'go' }] }] },
    conversationId: stickyKey,
    stickyKey,
    apiKeyRecord: apiKey,
  })
  const convA = seen[0].conversation_id

  // Expire outboundConversationMemory (>1800s) and switch target to ENV_B
  nowMs += 1801 * 1000
  activeTarget = ENV_B.id
  const turn2Body = {
    model: 'gemini-4-neon',
    contents: [
      { role: 'user', parts: [{ text: 'go' }] },
      {
        role: 'model',
        parts: [{ functionCall: { id: callId, name: 'probe_tool', args: {} }, thoughtSignature: 'sig-old' }],
      },
      { role: 'user', parts: [{ functionResponse: { id: callId, name: 'probe_tool', response: { ok: true } } }] },
    ],
  }
  const res2 = await scheduler.stream({
    model: 'gemini-4-neon',
    inboundProtocol: 'gemini',
    rawInboundBody: turn2Body,
    geminiBody: turn2Body,
    conversationId: stickyKey,
    stickyKey,
    apiKeyRecord: apiKey,
  })
  assert.equal(res2.text, 'post-ttl-purified')
  assert.equal(seen[1].id, ENV_B.id)
  assert.match(seen[1].conversation_id, /^cs_[a-f0-9]{24}$/)
  assert.notEqual(seen[1].conversation_id, convA)
  assert.equal(seen[1].session_reset, true)
  assert.equal(seen[1].body.contents[1].parts[0].thoughtSignature, undefined)
  assert.equal(seen[1].body.contents[1].parts[0].functionCall.id, mappedCallB)
  assert.equal(seen[1].body.contents[2].parts[0].functionResponse.id, mappedCallB)
})

test('post-commit partial_output_nonretryable stops without retry/failover/permanent_ban and invalidates damaged session binding', async () => {
  const releasedLeases = []
  const baseRt = makeMockGeminiRuntime()
  const runtime = {
    ...baseRt,
    async releaseLease(leaseId, payload) {
      releasedLeases.push(payload)
      return baseRt.releaseLease(leaseId, payload)
    },
  }
  const seenConvs = []
  let callNo = 0
  const scheduler = createGeminiScheduler({
    ...hostStub([OAUTH_ENV, { ...OAUTH_ENV, id: 'env-oauth-2' }], async (_op, payload) => {
      seenConvs.push({ id: payload.id, convId: payload.conversation_id || payload.body?.conversation_id })
      callNo += 1
      if (callNo === 1) {
        const stream = new Readable({ read() {} })
        stream.statusCode = 200
        stream.headers = { 'content-type': 'text/event-stream; charset=utf-8' }
        process.nextTick(() => {
          stream.push(
            `data: ${JSON.stringify({ candidates: [{ content: { parts: [{ text: 'partial visible chunk' }] } }] })}\n\n`,
          )
          stream.push(
            `event: error\ndata: ${JSON.stringify({
              code: 'partial_output_nonretryable',
              error: 'native stream idle timed out',
              retryable: false,
              failoverable: false,
            })}\n\n`,
          )
          stream.push(null)
        })
        return stream
      }
      return sseOk('fresh-after-partial-idle')
    }),
    schedulerRuntime: runtime,
    sameAccountRetryDelayMs: 0,
  })
  const apiKey = { id: 'key-post-commit-partial', group_type: 'gemini' }
  const body = { contents: [{ role: 'user', parts: [{ text: 'hello' }] }] }
  const sticky = 'key:post-commit-partial:sticky'
  let emittedChunks = 0

  await assert.rejects(
    () =>
      scheduler.stream({
        model: 'gemini-4-neon',
        geminiBody: body,
        stickyKey: sticky,
        apiKeyRecord: apiKey,
        onEvent: (ev) => {
          if (ev?.kind === 'text') {
            emittedChunks += 1
            return true
          }
          return emittedChunks > 0
        },
      }),
    (err) =>
      err?.status === 502 &&
      err?.code === 'gemini_inference_invalid_output' &&
      err?.workerCode === 'partial_output_nonretryable' &&
      err?.attemptCount === 1,
  )
  assert.equal(emittedChunks, 1, 'downstream must have committed before partial_output_nonretryable')
  assert.equal(seenConvs.length, 1, 'post-commit partial_output_nonretryable must not retry or failover')
  assert.equal(releasedLeases.length, 1)
  assert.equal(releasedLeases[0].error_class, 'request_protocol')

  // Next caller request rotates onto a clean conversation_id instead of reusing the damaged binding.
  const recovered = await scheduler.stream({
    model: 'gemini-4-neon',
    geminiBody: body,
    stickyKey: sticky,
    apiKeyRecord: apiKey,
  })
  assert.equal(recovered.text, 'fresh-after-partial-idle')
  assert.equal(seenConvs.length, 2)
  assert.notEqual(seenConvs[1].convId, seenConvs[0].convId)
})

// #2686: frames as CRAGGemini 0.6.9 (`antigravity-cli-proxy` a199550, src/multiprotocol.rs) writes them for
// `OutputProtocol::OpenAiResponses`: `ensure_started`, the thinking/text/function-call blocks, the mid-stream
// `render_sse_error_frame` pair and the trailing `kin_provider_result_v2`.
const respEvent = (type, data = {}) => `event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`
const RESP_CALL = 'call_2686_probe'
const RESP_TOOLS = [{ type: 'function', name: 'probe_tool', parameters: { type: 'object', properties: {} } }]

function cragResponsesStart(rid) {
  const base = { id: rid, object: 'response', created_at: 1, status: 'in_progress', model: 'gemini-4-neon', output: [] }
  return [respEvent('response.created', { response: base }), respEvent('response.in_progress', { response: base })]
}

function cragResponsesReasoning(index, text) {
  const itemId = `rs_${index}`
  return [
    respEvent('response.output_item.added', {
      output_index: index,
      item: { id: itemId, type: 'reasoning', status: 'in_progress', summary: [] },
    }),
    respEvent('response.reasoning_summary_part.added', {
      item_id: itemId,
      output_index: index,
      summary_index: 0,
      part: { type: 'summary_text', text: '' },
    }),
    respEvent('response.reasoning_summary_text.delta', {
      item_id: itemId,
      output_index: index,
      summary_index: 0,
      delta: text,
    }),
  ]
}

function cragResponsesText(index, text) {
  const itemId = `msg_${index}`
  return [
    respEvent('response.output_item.added', {
      output_index: index,
      item: { id: itemId, type: 'message', role: 'assistant', status: 'in_progress', content: [] },
    }),
    respEvent('response.content_part.added', {
      item_id: itemId,
      output_index: index,
      content_index: 0,
      part: { type: 'output_text', text: '', annotations: [] },
    }),
    respEvent('response.output_text.delta', { item_id: itemId, output_index: index, content_index: 0, delta: text }),
  ]
}

function cragProviderResult(conversationId, { awaiting = false, visible = true, complete = true, finish = 'STOP' }) {
  return `event: kin_provider_result\ndata: ${JSON.stringify({
    schema: 'kin_provider_result_v2',
    conversation_id: conversationId,
    native_session_hit: false,
    session_mode: 'created',
    response_id: '',
    awaiting_tool_results: awaiting,
    local_tool_drain: false,
    visible_output: visible,
    provider_complete: complete,
    finish_reason: finish,
    usage: { input_tokens: 8, output_tokens: 4, cache_read_input_tokens: 0, cache_creation_input_tokens: 0 },
    calibration: {},
  })}\n\n`
}

function cragResponsesToolCallTurn(rid, conversationId) {
  const item = {
    id: 'fc_2686',
    type: 'function_call',
    status: 'completed',
    call_id: RESP_CALL,
    name: 'probe_tool',
    arguments: '{}',
  }
  return [
    ...cragResponsesStart(rid),
    respEvent('response.output_item.added', {
      output_index: 0,
      item: { ...item, status: 'in_progress', arguments: '' },
    }),
    respEvent('response.function_call_arguments.delta', { item_id: item.id, output_index: 0, delta: '{}' }),
    respEvent('response.function_call_arguments.done', {
      item_id: item.id,
      output_index: 0,
      name: 'probe_tool',
      arguments: '{}',
    }),
    respEvent('response.output_item.done', { output_index: 0, item }),
    respEvent('response.completed', {
      response: {
        id: rid,
        object: 'response',
        created_at: 1,
        status: 'completed',
        model: 'gemini-4-neon',
        output: [item],
      },
    }),
    cragProviderResult(conversationId, { awaiting: true }),
  ]
}

function cragResponsesTextTurn(rid, conversationId, text) {
  const item = {
    id: 'msg_0',
    type: 'message',
    role: 'assistant',
    status: 'completed',
    content: [{ type: 'output_text', text, annotations: [] }],
  }
  return [
    ...cragResponsesStart(rid),
    ...cragResponsesText(0, text),
    respEvent('response.output_text.done', { item_id: 'msg_0', output_index: 0, content_index: 0, text }),
    respEvent('response.output_item.done', { output_index: 0, item }),
    respEvent('response.completed', {
      response: {
        id: rid,
        object: 'response',
        created_at: 1,
        status: 'completed',
        model: 'gemini-4-neon',
        output: [item],
      },
    }),
    cragProviderResult(conversationId, {}),
  ]
}

// `format_openai_error_object` for a CRAGGemini `Failure` without upstream detail.
const cragOpenAiError = ({ code, message, retryable, failoverable }) => ({
  message,
  type: 'server_error',
  param: null,
  code,
  retryable,
  failoverable,
})

// Mid-stream error after `ensure_started`: `response.failed` + `error`, then the failed provider result.
function cragResponsesMidStreamError(rid, conversationId, failure, { visible }) {
  const errObj = cragOpenAiError(failure)
  return [
    respEvent('response.failed', {
      response: { id: rid, object: 'response', status: 'failed', model: 'gemini-4-neon', error: errObj, output: [] },
    }),
    respEvent('error', { code: errObj.code, message: errObj.message, param: null, error: errObj }),
    cragProviderResult(conversationId, { visible, complete: false, finish: failure.code }),
  ]
}

const sseFrames = (frames) =>
  Object.assign(Readable.from(frames), { statusCode: 200, headers: { 'content-type': 'text/event-stream' } })

function makeResponsesHarness(respond) {
  const directCalls = []
  const directClient = {
    async resolveTarget({ id }) {
      return {
        id,
        protocolCapabilities: { internal_wire_protocols: ['openai-responses'], provider_result_v2: true },
      }
    },
    invalidate() {},
    async cancelDirectTurn() {},
    async openDirectStream(target, opts) {
      directCalls.push({ accountId: target.id, ...opts })
      return respond(opts)
    },
  }
  const scheduler = createGeminiScheduler({
    ...hostStub([OAUTH_ENV], async () => assert.fail('the Responses turn must use the direct wire')),
    directClient,
    thinkingCommitGraceMs: 0,
    sameAccountRetryDelayMs: 0,
  })
  return { scheduler, directCalls }
}

function streamResponses(scheduler, stickyKey, { continuation = false, frames = [] } = {}) {
  const input = continuation
    ? [
        { role: 'user', content: 'list files' },
        { type: 'function_call', call_id: RESP_CALL, name: 'probe_tool', arguments: '{}' },
        { type: 'function_call_output', call_id: RESP_CALL, output: 'a.txt' },
      ]
    : [{ role: 'user', content: 'list files' }]
  return scheduler.stream({
    model: 'gemini-4-neon',
    inboundProtocol: 'openai-responses',
    rawInboundBody: { model: 'gemini-4-neon', stream: true, tools: RESP_TOOLS, input },
    stickyKey,
    ...(continuation ? { continuationCallIds: [RESP_CALL] } : {}),
    wantStream: true,
    onRawSseFrame: (f) => frames.push(f),
    apiKeyRecord: { id: 'key-2686', group_type: 'gemini' },
  })
}

test('post-commit invalid_output drops the sticky binding and tool continuation for each CRAGGemini Responses failure (#2686)', async () => {
  const reasoning = () => cragResponsesReasoning(0, 'planning the edit')
  const visibleText = () => cragResponsesText(0, 'Let me write the file.')
  for (const { label, output, failure, visible } of [
    {
      // acp_backend.rs: the ACP turn ended after streamed thinking without visible output or tool calls.
      label: 'thinking-only turn',
      output: reasoning,
      visible: false,
      failure: {
        code: 'empty_upstream_stream',
        message: 'upstream ACP turn ended with thinking only and no visible output or tool calls',
        retryable: true,
        failoverable: true,
      },
    },
    {
      // acp_backend.rs: the model tried a disabled host built-in tool after thinking was delivered.
      label: 'built-in tool denied after thinking',
      output: reasoning,
      visible: false,
      failure: {
        code: 'acp_builtin_tool_denied',
        message: 'model attempted disabled host built-in tool and produced no API output',
        retryable: true,
        failoverable: false,
      },
    },
    {
      // StreamTranscoder::finish on a guarded protocol: abnormal finishReason after visible text.
      label: 'abnormal finish after visible text',
      output: visibleText,
      visible: true,
      failure: {
        code: 'malformed_function_call',
        message: 'upstream stream terminated with abnormal finishReason: MALFORMED_FUNCTION_CALL',
        retryable: true,
        failoverable: true,
      },
    },
    {
      // The #2686 log shape: `upgrade_partial_disconnect` rewrites `idle_timeout` after visible output and keeps
      // its message, so the control plane records `gemini_inference_invalid_output` + "native stream idle timed out".
      label: 'idle timeout after visible text',
      output: visibleText,
      visible: true,
      failure: {
        code: 'partial_output_nonretryable',
        message: 'native stream idle timed out',
        retryable: false,
        failoverable: false,
      },
    },
  ]) {
    let turn = 0
    const { scheduler, directCalls } = makeResponsesHarness((opts) => {
      if (turn === 1) return { ok: true, res: sseFrames(cragResponsesToolCallTurn('resp_t1', opts.conversationId)) }
      if (turn === 2) {
        return {
          ok: true,
          res: sseFrames([
            ...cragResponsesStart('resp_t2'),
            ...output(),
            ...cragResponsesMidStreamError('resp_t2', opts.conversationId, failure, { visible }),
          ]),
        }
      }
      return { ok: true, res: sseFrames(cragResponsesTextTurn('resp_t3', opts.conversationId, 'retried')) }
    })
    const sticky = `key:2686:${failure.code}`

    turn = 1
    await streamResponses(scheduler, sticky)
    const toolConv = directCalls[0].conversationId
    assert.match(toolConv, /^cs_[a-f0-9]{24}$/, label)

    turn = 2
    const committed = []
    await assert.rejects(
      () => streamResponses(scheduler, sticky, { continuation: true, frames: committed }),
      (err) => {
        assert.equal(err.code, 'gemini_inference_invalid_output', label)
        assert.equal(err.status, 502, label)
        assert.equal(err.workerCode, failure.code, label)
        assert.equal(err.message, failure.message, label)
        assert.equal(err.attemptCount, 1, `${label}: a post-commit failure must not retry or fail over`)
        return true
      },
    )
    assert.equal(directCalls.length, 2, label)
    assert.equal(directCalls[1].conversationId, toolConv, `${label}: the continuation must reach the suspended turn`)
    assert.ok(committed.length > 0, `${label}: output must reach downstream before the failure`)

    turn = 3
    const retried = await streamResponses(scheduler, sticky, { continuation: true })
    assert.equal(retried.text, 'retried', label)
    assert.equal(directCalls.length, 3, label)
    assert.notEqual(directCalls[2].conversationId, toolConv, `${label}: the damaged conversation must not be reused`)
    assert.equal(directCalls[2].sessionReset, true, `${label}: the next turn must reset the ACP session`)
  }
})

test('pre-commit retryable invalid_output keeps the tool continuation conversation (#2686)', async () => {
  let turn = 0
  const { scheduler, directCalls } = makeResponsesHarness((opts) => {
    if (turn === 1 && directCalls.length === 1) {
      // A busy session moves the tool-call turn onto a recovery conversation, so the suspended turn does not live
      // on the canonical id a fresh request would derive.
      const busy = cragOpenAiError({
        code: 'session_busy',
        message: 'session busy',
        retryable: true,
        failoverable: false,
      })
      return {
        ok: false,
        fallback: false,
        error: mapCragWorkerError(409, { error: { ...busy, type: 'conflict_error' } }),
      }
    }
    if (turn === 1) return { ok: true, res: sseFrames(cragResponsesToolCallTurn('resp_p1', opts.conversationId)) }
    if (turn === 2) {
      // Pre-stream `render_error_response` body, mapped by the real direct client.
      const body = {
        error: cragOpenAiError({
          code: 'empty_upstream_stream',
          message: 'upstream ACP turn completed without visible output or tool calls',
          retryable: true,
          failoverable: true,
        }),
      }
      return { ok: false, fallback: false, error: mapCragWorkerError(502, body) }
    }
    return { ok: true, res: sseFrames(cragResponsesTextTurn('resp_p3', opts.conversationId, 'continued')) }
  })
  const sticky = 'key:2686:pre-commit'

  turn = 1
  await streamResponses(scheduler, sticky)
  assert.equal(directCalls.length, 2)
  const toolConv = directCalls[1].conversationId
  assert.notEqual(toolConv, directCalls[0].conversationId, 'the tool call must run on the recovery conversation')

  turn = 2
  const committed = []
  await assert.rejects(
    () => streamResponses(scheduler, sticky, { continuation: true, frames: committed }),
    (err) => err.code === 'gemini_inference_invalid_output' && err.workerCode === 'empty_upstream_stream',
  )
  const turn2Calls = directCalls.slice(2)
  assert.ok(turn2Calls.length >= 2, 'a retryable pre-commit failure must be retried on the same account')
  assert.deepEqual(
    turn2Calls.map((c) => c.conversationId),
    turn2Calls.map(() => toolConv),
    'every in-request retry must stay on the suspended continuation conversation',
  )
  assert.equal(committed.length, 0)

  turn = 3
  const next = await streamResponses(scheduler, sticky, { continuation: true })
  assert.equal(next.text, 'continued')
  assert.equal(directCalls.at(-1).conversationId, toolConv, 'nothing reached downstream, so the binding is kept')
  assert.equal(directCalls.at(-1).sessionReset, false)
})

// Shared harness for the account-switch purification cases that carry NO tool IDs: only the conversation memory
// (or the in-request failover) can reveal that the account changed.
function makeSwitchHarness(envs, { failIds = [] } = {}) {
  const state = { active: envs[0].id, failIds: new Set(failIds) }
  const directCalls = []
  const directClient = {
    async resolveTarget({ id }) {
      return { id, protocolCapabilities: { internal_wire_protocols: ['gemini'], acp_admission_v1: true } }
    },
    invalidate() {},
    async openDirectStream(target, opts) {
      directCalls.push({ accountId: target.id, ...opts })
      if (state.failIds.has(target.id)) {
        const err = new Error('temporary upstream 503')
        err.status = 503
        err.upstreamStatus = 503
        err.retryable = true
        err.failoverable = true
        return { ok: false, fallback: false, error: err }
      }
      return { ok: true, res: sseOk(`ok-${target.id}`) }
    },
  }
  let seq = 0
  const runtime = {
    async acquireNode(params) {
      const excluded = new Set(params.excludeNodes || [])
      const allowed = Array.isArray(params.allowedNodeKeys) ? params.allowedNodeKeys : []
      const preferred = `gemini_env:${state.active}`
      const key =
        (!excluded.has(preferred) && allowed.includes(preferred) ? preferred : null) ||
        allowed.find((k) => !excluded.has(k))
      if (!key) throw new Error('no node')
      return {
        lease_id: `switch-lease-${++seq}`,
        lease_ttl_ms: 30_000,
        resolved_pool_id: '__default_gemini__',
        selected_node: { node_type: 'gemini_env', node_id: key.split(':').slice(1).join(':'), node_key: key },
        explain: { affinity: { why: 'sticky' } },
      }
    },
    async switchNode(body) {
      return this.acquireNode(body.next_attempt || {})
    },
    async commitLease() {},
    async releaseLease() {},
  }
  const scheduler = createGeminiScheduler({
    ...hostStub(envs, async () => sseOk('unused')),
    schedulerRuntime: runtime,
    directClient,
  })
  return { scheduler, directCalls, state }
}

async function streamGemini(scheduler, body, stickyKey, extra = {}) {
  return scheduler.stream({
    model: 'gemini-4-neon',
    inboundProtocol: 'gemini',
    rawInboundBody: body,
    geminiBody: body,
    conversationId: stickyKey,
    stickyKey,
    apiKeyRecord: { id: 'key-switch', group_type: 'gemini' },
    ...extra,
  })
}

test('a plain-text cross-account switch (no tool IDs) still purifies from the conversation memory alone', async () => {
  const ENV_A = { ...OAUTH_ENV, id: 'env-plain-a', proxy_id: 'proxy-a' }
  const ENV_B = { ...OAUTH_ENV, id: 'env-plain-b', proxy_id: 'proxy-b' }
  const { scheduler, directCalls, state } = makeSwitchHarness([ENV_A, ENV_B])
  const stickyKey = 'key:purify:plain-text-switch'

  const turn1 = { model: 'gemini-4-neon', contents: [{ role: 'user', parts: [{ text: 'hello' }] }] }
  await streamGemini(scheduler, turn1, stickyKey)
  const convA = directCalls[0].conversationId
  assert.equal(directCalls[0].accountId, ENV_A.id)
  assert.match(convA, /^cs_[a-f0-9]{24}$/)

  state.active = ENV_B.id
  const turn2 = {
    model: 'gemini-4-neon',
    contents: [
      { role: 'user', parts: [{ text: 'hello' }] },
      {
        role: 'model',
        parts: [
          { thought: true, text: 'account a private thought', thoughtSignature: 'sig-a-thought' },
          { text: 'hi there', thoughtSignature: 'sig-a-text' },
        ],
      },
      { role: 'user', parts: [{ text: 'and now?' }] },
    ],
  }
  await streamGemini(scheduler, turn2, stickyKey, {
    passthroughHeaders: { 'x-codex-turn-metadata': 'stale-account-a-meta', 'x-codex-exclude-stream-fields': 'keep' },
  })

  const callB = directCalls.find((c) => c.accountId === ENV_B.id)
  assert.ok(callB, 'turn 2 must be served by ENV_B')
  assert.match(callB.conversationId, /^cs_[a-f0-9]{24}$/)
  assert.equal(callB.conversationId.startsWith(convA), false)
  assert.equal(callB.sessionReset, true)
  assert.equal(callB.stripThoughtSignatures, true)
  assert.equal(callB.passthroughHeaders?.['x-codex-turn-metadata'], undefined)
  assert.equal(callB.passthroughHeaders?.['x-codex-exclude-stream-fields'], 'keep')
  const modelParts = callB.bodyObj.contents[1].parts
  assert.equal(modelParts.length, 1, 'the thought part must be stripped')
  assert.equal(modelParts[0].thoughtSignature, undefined)
})

test('an in-request failover with no memory, binding or tool IDs mints a fresh uncorrelated cs_ id', async () => {
  const ENV_A = { ...OAUTH_ENV, id: 'env-fo-a', proxy_id: 'proxy-a' }
  const ENV_B = { ...OAUTH_ENV, id: 'env-fo-b', proxy_id: 'proxy-b' }
  const { scheduler, directCalls } = makeSwitchHarness([ENV_A, ENV_B], { failIds: [ENV_A.id] })
  const stickyKey = 'key:purify:failover-first-turn'

  const body = {
    model: 'gemini-4-neon',
    contents: [
      { role: 'user', parts: [{ text: 'q1' }] },
      { role: 'model', parts: [{ text: 'a1', thoughtSignature: 'sig-before-failover' }] },
      { role: 'user', parts: [{ text: 'q2' }] },
    ],
  }
  await streamGemini(scheduler, body, stickyKey, {
    passthroughHeaders: { 'x-codex-turn-metadata': 'meta-before-failover' },
  })

  const callA = directCalls.find((c) => c.accountId === ENV_A.id)
  const callB = directCalls.find((c) => c.accountId === ENV_B.id)
  assert.ok(callA && callB, 'the first attempt on ENV_A must fail over to ENV_B')
  assert.match(callB.conversationId, /^cs_[a-f0-9]{24}$/)
  assert.equal(callB.conversationId.startsWith(callA.conversationId), false)
  assert.equal(callB.sessionReset, true)
  assert.equal(callB.stripThoughtSignatures, true)
  assert.equal(callB.passthroughHeaders?.['x-codex-turn-metadata'], undefined)
  assert.equal(callB.bodyObj.contents[1].parts[0].thoughtSignature, undefined)
})

function makeMockRouteExchange({ url, body, headers = {} }) {
  const req = new EventEmitter()
  req.method = 'POST'
  req.url = url
  req.body = body
  req.headers = headers
  req.socket = { remoteAddress: '127.0.0.1' }
  req.apiKeyKind = 'managed'
  req.apiKeyRecord = { id: 'key-route-409', user_id: 1, group_id: 1, group_type: 'gemini' }

  const res = new EventEmitter()
  res.headers = {}
  res.statusCode = 200
  res.chunks = []
  res.writableEnded = false
  res.headersSent = false
  res.setHeader = (k, v) => {
    res.headers[String(k).toLowerCase()] = v
  }
  res.getHeaders = () => ({ ...res.headers })
  res.writeHead = (status, hdrs = {}) => {
    res.statusCode = status
    res.headersSent = true
    for (const [k, v] of Object.entries(hdrs)) res.headers[String(k).toLowerCase()] = v
  }
  res.write = (chunk) => {
    res.headersSent = true
    res.chunks.push(typeof chunk === 'string' ? chunk : Buffer.from(chunk).toString('utf8'))
    return true
  }
  res.end = (chunk) => {
    if (chunk) res.write(chunk)
    res.headersSent = true
    res.writableEnded = true
    res.emit('finish')
    res.emit('close')
  }
  res.bodyText = () => res.chunks.join('')
  return { req, res }
}

function cragWire409Payload(wireProtocol, code, message) {
  if (wireProtocol === 'gemini') {
    return {
      error: {
        code: 409,
        message,
        status: 'ABORTED',
        details: [
          {
            '@type': 'type.googleapis.com/google.rpc.ErrorInfo',
            reason: code,
            metadata: { retryable: false, failoverable: false },
          },
        ],
      },
    }
  }
  if (wireProtocol === 'anthropic') {
    return {
      type: 'error',
      error: {
        type: 'conflict_error',
        code,
        message,
        retryable: false,
        failoverable: false,
      },
    }
  }
  if (wireProtocol === 'openai-chat' || wireProtocol === 'openai-responses') {
    return {
      error: {
        message,
        type: 'conflict_error',
        param: null,
        code,
        retryable: false,
        failoverable: false,
      },
    }
  }
  return {
    error: message,
    code,
    retryable: false,
    failoverable: false,
  }
}

function protocolSuccessSse(wireProtocol, text = 'recovered-after-409') {
  if (wireProtocol === 'anthropic') {
    return [
      `event: message_start\ndata: ${JSON.stringify({ type: 'message_start', message: { id: 'msg_1', type: 'message', role: 'assistant', model: 'gemini-4-neon', content: [], stop_reason: null, usage: { input_tokens: 8, output_tokens: 0 } } })}\n\n`,
      `event: content_block_start\ndata: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } })}\n\n`,
      `event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text } })}\n\n`,
      `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}\n\n`,
      `event: message_delta\ndata: ${JSON.stringify({ type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 4 } })}\n\n`,
      `event: message_stop\ndata: ${JSON.stringify({ type: 'message_stop' })}\n\n`,
    ].join('')
  }
  if (wireProtocol === 'openai-chat') {
    return [
      `data: ${JSON.stringify({ id: 'chatcmpl_1', object: 'chat.completion.chunk', model: 'gemini-4-neon', choices: [{ index: 0, delta: { role: 'assistant', content: text }, finish_reason: null }] })}\n\n`,
      `data: ${JSON.stringify({ id: 'chatcmpl_1', object: 'chat.completion.chunk', model: 'gemini-4-neon', choices: [{ index: 0, delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: 8, completion_tokens: 4, total_tokens: 12 } })}\n\n`,
      'data: [DONE]\n\n',
    ].join('')
  }
  if (wireProtocol === 'openai-responses') {
    return [
      `event: response.created\ndata: ${JSON.stringify({ type: 'response.created', response: { id: 'resp_ok_1', object: 'response', status: 'in_progress', model: 'gemini-4-neon', output: [] } })}\n\n`,
      `event: response.output_text.delta\ndata: ${JSON.stringify({ type: 'response.output_text.delta', item_id: 'msg_1', output_index: 0, content_index: 0, delta: text })}\n\n`,
      `event: response.completed\ndata: ${JSON.stringify({ type: 'response.completed', response: { id: 'resp_ok_1', object: 'response', status: 'completed', model: 'gemini-4-neon', output: [{ id: 'msg_1', type: 'message', role: 'assistant', status: 'completed', content: [{ type: 'output_text', text }] }], usage: { input_tokens: 8, output_tokens: 4, total_tokens: 12 } } })}\n\n`,
    ].join('')
  }
  return `data: ${JSON.stringify({
    candidates: [{ content: { role: 'model', parts: [{ text }] }, finishReason: 'STOP' }],
    usageMetadata: { promptTokenCount: 8, candidatesTokenCount: 4, totalTokenCount: 12 },
  })}\n\n`
}

test('direct UDS socket reset after CRAGGemini admits request_id cancels old turn and mints fresh *_fb request_id on /infer fallback (zero 409 duplicate_request)', async (t) => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'gem-uds-409-'))
  const sockPath = path.join(tmpDir, 'kernel.sock')
  const token = 't'.repeat(32)
  const seenRequestIds = new Set()
  const cancelledRequestIds = []
  let directDrops = 0

  const server = http.createServer((req, res) => {
    const chunks = []
    req.on('data', (c) => chunks.push(c))
    req.on('end', () => {
      const payload = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}')
      if (req.url?.endsWith('/cancel')) {
        cancelledRequestIds.push(payload.request_id)
        res.writeHead(200, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ cancelled: true }))
        return
      }
      if (seenRequestIds.has(payload.request_id)) {
        res.writeHead(409, { 'content-type': 'application/json' })
        res.end(
          JSON.stringify(
            cragWire409Payload('gemini', 'duplicate_request', 'request_id already active or submitted on this account'),
          ),
        )
        return
      }
      seenRequestIds.add(payload.request_id)
      if (directDrops === 0) {
        directDrops += 1
        req.socket.destroy()
        return
      }
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.end(protocolSuccessSse('gemini', 'fallback-clean-200'))
    })
  })
  await new Promise((resolve) => server.listen(sockPath, resolve))
  t.after(async () => {
    await new Promise((resolve) => server.close(resolve))
    fs.rmSync(tmpDir, { recursive: true, force: true })
  })

  const inferRequestIds = []
  const stub = hostStub([OAUTH_ENV], async (_op, payload) => {
    inferRequestIds.push(payload.request_id)
    if (seenRequestIds.has(payload.request_id)) {
      return jsonInferError(
        409,
        cragWire409Payload('gemini', 'duplicate_request', 'request_id already active or submitted on this account'),
      )
    }
    seenRequestIds.add(payload.request_id)
    return sseOk('fallback-clean-200')
  })
  const origCallHost = stub.callHost
  stub.callHost = async (op, payload) => {
    if (op === 'infer-target') {
      return {
        direct: true,
        socket_path: sockPath,
        token,
        message_path: `/internal/v1/accounts/${OAUTH_ENV.id}/messages`,
        cancel_path: `/internal/v1/accounts/${OAUTH_ENV.id}/cancel`,
        account_id: OAUTH_ENV.id,
        capabilities: [...NATIVE_TUI_CAPABILITIES],
        protocol_capabilities: {
          internal_wire_protocols: ['raw', 'gemini', 'anthropic', 'openai-chat', 'openai-responses'],
          provider_result_event: true,
          acp_admission_v1: true,
        },
        ttl_ms: 30_000,
      }
    }
    return origCallHost(op, payload)
  }
  const directClient = createDirectCragClient({ callHost: stub.callHost })
  t.after(() => directClient.close())

  const scheduler = createGeminiScheduler({ ...stub, directClient })
  const handler = createGeminiPublicHandler({
    scheduler,
    getRoutingConfig: stub.getRoutingConfig,
    readBody: async (req) => req.body,
    json: (res, status, obj) => {
      res.writeHead(status, { 'content-type': 'application/json' })
      res.end(JSON.stringify(obj))
    },
  })

  const { req, res } = makeMockRouteExchange({
    url: '/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse',
    body: { contents: [{ role: 'user', parts: [{ text: 'run parallel tool drain' }] }] },
  })
  await handler(req, res)

  assert.equal(res.statusCode, 200)
  assert.match(res.bodyText(), /fallback-clean-200/)
  assert.equal(cancelledRequestIds.length, 1, 'must cancel the dropped direct UDS request_id before fallback')
  assert.equal(inferRequestIds.length, 1)
  assert.equal(inferRequestIds[0], `${cancelledRequestIds[0]}_fb`)
})

test('all 5 CRAGGemini wire protocols recover from gateway duplicate_request 409 (with retryable:false metadata) via fresh attempt_no=2 request_id', async () => {
  const cases = [
    {
      wire: 'gemini',
      url: '/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse',
      body: { contents: [{ role: 'user', parts: [{ text: 'hello gemini' }] }] },
    },
    {
      wire: 'anthropic',
      url: '/v1/messages',
      body: {
        model: 'gemini-4-neon',
        max_tokens: 64,
        stream: true,
        messages: [{ role: 'user', content: 'hello anth' }],
      },
    },
    {
      wire: 'openai-chat',
      url: '/v1/chat/completions',
      body: { model: 'gemini-4-neon', stream: true, messages: [{ role: 'user', content: 'hello chat' }] },
    },
    {
      wire: 'openai-responses',
      url: '/v1/responses',
      body: { model: 'gemini-4-neon', stream: true, input: 'hello responses' },
    },
    {
      wire: 'raw',
      url: null,
      body: { model: 'gemini-4-neon', contents: [{ role: 'user', parts: [{ text: 'hello raw' }] }] },
    },
  ]

  for (const tc of cases) {
    const seenReqIds = []
    const seenConvs = []
    const directClient = {
      async resolveTarget() {
        return {
          socketPath: '/tmp/mock-dup.sock',
          token: 't'.repeat(32),
          messagePath: `/internal/v1/accounts/${OAUTH_ENV.id}/messages`,
          cancelPath: `/internal/v1/accounts/${OAUTH_ENV.id}/cancel`,
          accountId: OAUTH_ENV.id,
          capabilities: [...NATIVE_TUI_CAPABILITIES],
          protocolCapabilities: {
            internal_wire_protocols:
              tc.wire === 'raw' ? ['raw'] : ['raw', 'gemini', 'anthropic', 'openai-chat', 'openai-responses'],
            provider_result_event: true,
            acp_admission_v1: true,
          },
          ttlMs: 30_000,
        }
      },
      async openDirectStream(_target, opts) {
        seenReqIds.push(opts.requestId)
        seenConvs.push(opts.conversationId)
        if (seenReqIds.length === 1) {
          return {
            ok: false,
            fallback: false,
            error: mapCragWorkerError(
              409,
              cragWire409Payload(
                tc.wire,
                'duplicate_request',
                'request_id already active or submitted on this account',
              ),
            ),
          }
        }
        const stream = new Readable({ read() {} })
        stream.statusCode = 200
        stream.headers = { 'content-type': 'text/event-stream; charset=utf-8' }
        process.nextTick(() => {
          stream.push(protocolSuccessSse(tc.wire === 'raw' ? 'gemini' : tc.wire, `ok-${tc.wire}`))
          stream.push(null)
        })
        return { ok: true, res: stream }
      },
      async cancelDirectTurn() {
        return true
      },
      invalidate() {},
      close() {},
    }

    const stub = hostStub([OAUTH_ENV], async () => sseOk('unused'))
    const scheduler = createGeminiScheduler({ ...stub, directClient })

    if (tc.url) {
      const handler = createGeminiPublicHandler({
        scheduler,
        getRoutingConfig: stub.getRoutingConfig,
        readBody: async (req) => req.body,
        json: (res, status, obj) => {
          res.writeHead(status, { 'content-type': 'application/json' })
          res.end(JSON.stringify(obj))
        },
      })
      const { req, res } = makeMockRouteExchange({
        url: tc.url,
        body: tc.body,
        headers: { 'x-session-id': `sess-dup-${tc.wire}` },
      })
      await handler(req, res)
      assert.equal(res.statusCode, 200, `protocol ${tc.wire} must recover 200`)
      assert.match(res.bodyText(), new RegExp(`ok-${tc.wire}`))
    } else {
      const turn = await scheduler.stream({
        model: 'gemini-4-neon',
        inboundProtocol: 'gemini',
        rawInboundBody: tc.body,
        geminiBody: tc.body,
        stickyKey: 'key:dup:raw',
        apiKeyRecord: { id: 'key-route-409', group_type: 'gemini' },
      })
      assert.equal(turn.text, 'ok-raw')
    }

    assert.equal(seenReqIds.length, 2, `${tc.wire} must perform 1-shot retry`)
    assert.equal(seenReqIds[1], `${seenReqIds[0]}_a2`, `${tc.wire} retry must mint _a2 request_id`)
    assert.notEqual(seenConvs[1], seenConvs[0], `${tc.wire} retry must rotate recovery conversation_id`)
  }
})

test('account-scoped conversation_id is deterministic per account and isolates across accounts even with cold memory (restart)', async () => {
  const ENV_A = { ...OAUTH_ENV, id: 'env-scope-a', proxy_id: 'proxy-a' }
  const ENV_B = { ...OAUTH_ENV, id: 'env-scope-b', proxy_id: 'proxy-b' }
  const stickyKey = 'key:scope:restart-isolation'
  const inboundIdentity = { sessionId: 'sess-restart-iso-1', sessionSource: 'explicit' }
  const body = { model: 'gemini-4-neon', contents: [{ role: 'user', parts: [{ text: 'hello' }] }] }

  const runFreshScheduler = async (targetId) => {
    const { scheduler, directCalls, state } = makeSwitchHarness([ENV_A, ENV_B])
    state.active = targetId
    await streamGemini(scheduler, body, stickyKey, { inboundIdentity })
    return directCalls[0].conversationId
  }

  const convA1 = await runFreshScheduler(ENV_A.id)
  const convA2 = await runFreshScheduler(ENV_A.id)
  const convB1 = await runFreshScheduler(ENV_B.id)
  const convB2 = await runFreshScheduler(ENV_B.id)

  assert.match(convA1, /^cs_[a-f0-9]{24}$/)
  assert.match(convB1, /^cs_[a-f0-9]{24}$/)
  assert.equal(convA1, convA2, 'same account + same session must deterministically reproduce its conversation_id')
  assert.equal(convB1, convB2, 'target account must deterministically reproduce its own conversation_id after restart')
  assert.notEqual(convA1, convB1, 'distinct accounts must never derive the same canonical conversation_id')
})

test('non-429 cross-account failover purifies inbound identity/session fields across all 4 protocols, clears stickiness, and resets switchNode hints', async () => {
  const ENV_A = { ...OAUTH_ENV, id: 'env-nf-a', proxy_id: 'proxy-a' }
  const ENV_B = { ...OAUTH_ENV, id: 'env-nf-b', proxy_id: 'proxy-b' }
  const cases = [
    {
      wire: 'gemini',
      url: '/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse',
      body: {
        user: 'client-user-a',
        prompt_cache_key: 'cache-key-a',
        labels: { client: 'old-a' },
        metadata: { user_id: 'u_old_a', session_id: 's_old_a', machine_id: 'm_old_a', device_id: 'd_old_a' },
        contents: [
          { role: 'user', parts: [{ text: 'hello gemini' }] },
          { role: 'model', parts: [{ text: 'prev', thoughtSignature: 'sig-old-a' }] },
          { role: 'user', parts: [{ text: 'follow up' }] },
        ],
      },
    },
    {
      wire: 'anthropic',
      url: '/v1/messages',
      body: {
        model: 'gemini-4-neon',
        max_tokens: 64,
        stream: true,
        prompt_cache_key: 'cache-key-anth',
        metadata: {
          user_id: JSON.stringify({ device_id: 'dev_old_a', account_uuid: 'acct_old_a', session_id: 'sess_old_a' }),
          machine_id: 'mach_old_a',
        },
        messages: [
          { role: 'user', content: 'hello anth' },
          {
            role: 'assistant',
            content: [
              { type: 'thinking', thinking: 'old thought', signature: 'sig-old-anth' },
              { type: 'text', text: 'prev' },
            ],
          },
          { role: 'user', content: 'next turn' },
        ],
      },
    },
    {
      wire: 'openai-chat',
      url: '/v1/chat/completions',
      body: {
        model: 'gemini-4-neon',
        stream: true,
        user: 'chat-user-a',
        safety_identifier: 'safe-chat-a',
        prompt_cache_key: 'cache-key-chat',
        metadata: { user_id: 'u_chat_a', session_id: 's_chat_a', device_id: 'd_chat_a' },
        messages: [
          { role: 'user', content: 'hello chat' },
          { role: 'assistant', content: 'prev' },
          { role: 'user', content: 'next turn' },
        ],
      },
    },
    {
      wire: 'openai-responses',
      url: '/v1/responses',
      body: {
        model: 'gemini-4-neon',
        stream: true,
        user: 'resp-user-a',
        safety_identifier: 'safe-resp-a',
        prompt_cache_key: 'cache-key-resp',
        metadata: { user_id: 'u_resp_a', session_id: 's_resp_a', machine_id: 'm_resp_a' },
        input: [
          { role: 'user', content: [{ type: 'input_text', text: 'hello responses' }] },
          { role: 'assistant', content: [{ type: 'output_text', text: 'prev' }] },
          { role: 'user', content: [{ type: 'input_text', text: 'next turn' }] },
        ],
      },
    },
  ]

  for (const tc of cases) {
    const calls = []
    const deletedStickies = []
    const switchCalls = []
    let seq = 0
    const runtime = {
      async acquireNode(params) {
        const excluded = new Set(params.excludeNodes || [])
        const allowed = Array.isArray(params.allowedNodeKeys) ? params.allowedNodeKeys : []
        const key = allowed.find((k) => !excluded.has(k))
        if (!key) throw new Error('no node')
        return {
          lease_id: `nf-lease-${++seq}`,
          lease_ttl_ms: 30_000,
          resolved_pool_id: params.originPoolId || '__default_gemini__',
          selected_node: { node_type: 'gemini_env', node_id: key.split(':').slice(1).join(':'), node_key: key },
          explain: { affinity: { why: 'balanced' } },
        }
      },
      async switchNode(body) {
        switchCalls.push(structuredClone(body))
        return this.acquireNode(body.next_attempt || {})
      },
      async deleteSticky(filter) {
        deletedStickies.push(structuredClone(filter))
        return { deleted: 1 }
      },
      async commitLease() {},
      async releaseLease() {},
    }
    const directClient = {
      async resolveTarget({ id }) {
        return {
          socketPath: '/tmp/mock-nf.sock',
          token: 't'.repeat(32),
          messagePath: `/internal/v1/accounts/${id}/messages`,
          cancelPath: `/internal/v1/accounts/${id}/cancel`,
          accountId: id,
          capabilities: [...NATIVE_TUI_CAPABILITIES],
          protocolCapabilities: {
            internal_wire_protocols: ['raw', 'gemini', 'anthropic', 'openai-chat', 'openai-responses'],
            provider_result_event: true,
            acp_admission_v1: true,
          },
          ttlMs: 30_000,
        }
      },
      async openDirectStream(target, opts) {
        calls.push({ accountId: target.accountId, ...structuredClone(opts) })
        if (target.accountId === ENV_A.id) {
          const err = new Error('upstream 503 overloaded')
          err.status = 503
          err.upstreamStatus = 503
          err.code = 'gemini_upstream_unavailable'
          err.retryable = true
          err.failoverable = true
          return { ok: false, fallback: false, error: err }
        }
        const stream = new Readable({ read() {} })
        stream.statusCode = 200
        stream.headers = { 'content-type': 'text/event-stream; charset=utf-8' }
        process.nextTick(() => {
          stream.push(protocolSuccessSse(tc.wire, `ok-b-${tc.wire}`))
          stream.push(null)
        })
        return { ok: true, res: stream }
      },
      async cancelDirectTurn() {
        return true
      },
      invalidate() {},
      close() {},
    }

    const stub = hostStub([ENV_A, ENV_B], async () => sseOk('unused'))
    const scheduler = createGeminiScheduler({ ...stub, schedulerRuntime: runtime, directClient })
    const handler = createGeminiPublicHandler({
      scheduler,
      getRoutingConfig: stub.getRoutingConfig,
      readBody: async (req) => req.body,
      json: (res, status, obj) => {
        res.writeHead(status, { 'content-type': 'application/json' })
        res.end(JSON.stringify(obj))
      },
    })

    const { req, res } = makeMockRouteExchange({
      url: tc.url,
      body: structuredClone(tc.body),
      headers: {
        'x-session-id': `sess-nf-${tc.wire}`,
        'x-machine-id': 'machine-nf-old',
        'x-kin-parent-session': 'parent-nf-old',
        'user-agent': 'claude-code/2.1.0',
        'x-codex-turn-metadata': 'turn-meta-old',
        'x-codex-exclude-stream-fields': 'keep-fields',
      },
    })
    await handler(req, res)

    assert.equal(res.statusCode, 200, `${tc.wire} must fail over cleanly to ENV_B`)
    assert.match(res.bodyText(), new RegExp(`ok-b-${tc.wire}`))
    assert.equal(calls.length, 2, `${tc.wire} must attempt ENV_A then ENV_B`)

    const callA = calls[0]
    const callB = calls[1]
    assert.equal(callA.accountId, ENV_A.id)
    assert.equal(callB.accountId, ENV_B.id)
    assert.match(callA.conversationId, /^cs_[a-f0-9]{24}$/)
    assert.match(callB.conversationId, /^cs_[a-f0-9]{24}$/)
    assert.notEqual(
      callB.conversationId,
      callA.conversationId,
      `${tc.wire} must isolate conversation_id across accounts`,
    )
    assert.equal(callB.sessionReset, true, `${tc.wire} must set sessionReset on switched account`)
    assert.notEqual(
      callB.requestId.replace(/_a\d+$/, ''),
      callA.requestId.replace(/_a\d+$/, ''),
      `${tc.wire} must mint a fresh worker request_id base on account switch`,
    )
    assert.equal(callB.passthroughHeaders?.['x-codex-turn-metadata'], undefined)
    assert.equal(callB.passthroughHeaders?.['x-codex-exclude-stream-fields'], 'keep-fields')

    for (const forbidden of ['user', 'safety_identifier', 'prompt_cache_key', 'labels', 'session_id', 'metadata']) {
      assert.equal(
        forbidden in callB.bodyObj,
        false,
        `${tc.wire} switched payload must strip inbound feature field '${forbidden}'`,
      )
    }

    assert.equal(switchCalls.length, 1, `${tc.wire} must invoke switchNode once`)
    assert.equal(switchCalls[0].next_attempt?.machineId, null, `${tc.wire} switchNode must clear machineId`)
    assert.equal(switchCalls[0].next_attempt?.parentSessionId, null, `${tc.wire} switchNode must clear parentSessionId`)
    assert.equal(switchCalls[0].next_attempt?.sessionIdSource, 'failover_account_switch')
    const expectedSessionId = tc.wire === 'anthropic' ? 'sess_old_a' : `sess-nf-${tc.wire}`
    assert.ok(
      deletedStickies.some((d) => d.scope_kind === 'session' && d.pool_id && d.session_id === expectedSessionId),
      `${tc.wire} non-429 account switch must clear old session stickiness`,
    )
    if (tc.wire === 'gemini') {
      assert.equal(callB.bodyObj.contents[1].parts[0].thoughtSignature, undefined)
    }
    if (tc.wire === 'anthropic') {
      assert.equal(
        callB.bodyObj.messages[1].content.some((b) => b.type === 'thinking' || b.type === 'redacted_thinking'),
        false,
        'anthropic switched payload must strip cross-account thinking blocks',
      )
    }
  }

  // Also verify non-429 failover on a channel that bypasses Antigravity canonicalizer (e.g. api_key / targetBodyFor):
  // callA receives the caller metadata/cache fields, while callB must strip them via resetInboundRequestFeaturesForFailover.
  const API_A = { ...OAUTH_ENV, id: 'env-api-nf-a', proxy_id: 'proxy-a', auth_method: 'api_key' }
  const API_B = { ...OAUTH_ENV, id: 'env-api-nf-b', proxy_id: 'proxy-b', auth_method: 'api_key' }
  const apiDispatches = []
  const apiStub = hostStub([API_A, API_B], async (_op, payload) => {
    apiDispatches.push(structuredClone(payload))
    if (payload.id === API_A.id) {
      return jsonInferError(503, { code: 'gemini_upstream_unavailable', message: 'api 503' })
    }
    return sseOk('ok-api-b')
  })
  apiStub.callHost = async (op, payload) => {
    if (op === 'list') return { payload_state: 'installed', environments: [API_A, API_B] }
    if (op === 'get') {
      return { id: payload.id, proxy_id: payload.id === API_A.id ? 'proxy-a' : 'proxy-b', auth_method: 'api_key' }
    }
    if (op === 'infer-cancel') return { cancelled: true }
    throw new Error(`unexpected op: ${op}`)
  }
  const apiScheduler = createGeminiScheduler(apiStub)
  const apiTurn = await apiScheduler.stream({
    model: 'gemini-4-neon',
    stickyKey: 'key:api:non-429-failover',
    inboundIdentity: { sessionId: 'sess-api-nf-1', sessionSource: 'explicit' },
    apiKeyRecord: { id: 'key-api-nf', group_type: 'gemini' },
    targetBodyFor: () => ({
      user: 'api-user-a',
      safety_identifier: 'api-safe-a',
      prompt_cache_key: 'api-cache-a',
      cachedContent: 'cachedContents/old-a',
      labels: { origin: 'old-a' },
      metadata: { user_id: 'u_api_a', session_id: 's_api_a', device_id: 'd_api_a', machine_id: 'm_api_a' },
      contents: [{ role: 'user', parts: [{ text: 'hello api' }] }],
    }),
  })
  assert.equal(apiTurn.text, 'ok-api-b')
  assert.equal(apiDispatches.length, 2)
  assert.equal(apiDispatches[0].body.metadata?.user_id, 'u_api_a', 'first attempt keeps initial payload before switch')
  for (const forbidden of ['user', 'safety_identifier', 'prompt_cache_key', 'cachedContent', 'labels', 'metadata']) {
    assert.equal(
      forbidden in apiDispatches[1].body,
      false,
      `non-429 failover on api_key channel must strip '${forbidden}'`,
    )
  }
})

test('same-account transient 503 retry without failover does not clear session stickiness', async () => {
  const deletedStickies = []
  let calls = 0
  const baseRuntime = makeMockGeminiRuntime()
  const runtime = {
    ...baseRuntime,
    async deleteSticky(filter) {
      deletedStickies.push(structuredClone(filter))
      return { deleted: 1 }
    },
  }
  const scheduler = createGeminiScheduler({
    ...hostStub([OAUTH_ENV], async () => {
      calls += 1
      if (calls === 1) {
        return jsonInferError(503, { code: 'gemini_upstream_unavailable', message: 'transient 503' })
      }
      return sseOk('same-account-ok')
    }),
    schedulerRuntime: runtime,
    sameAccountRetryDelayMs: 0,
  })

  const turn = await scheduler.stream({
    model: 'gemini-4-neon',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'retry same account' }] }] },
    stickyKey: 'key:same-account:503',
    inboundIdentity: { sessionId: 'sess-same-acct-503', sessionSource: 'explicit' },
    apiKeyRecord: { id: 'key-same', group_type: 'gemini' },
  })
  assert.equal(turn.text, 'same-account-ok')
  assert.equal(calls, 2)
  assert.equal(deletedStickies.length, 0, 'same-account transient retry must not delete session stickiness')
})
