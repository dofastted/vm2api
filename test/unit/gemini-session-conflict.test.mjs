import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'
import { Readable } from 'node:stream'
import test from 'node:test'
import { mapCragWorkerError } from '../../src/lib/gemini/direct-client.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'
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
