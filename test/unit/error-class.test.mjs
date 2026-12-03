import test from 'node:test'
import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import {
  SLA_OK_ERROR_CODES,
  classifyRequestError,
  collectErrors,
  enrichLogRow,
  excludeErrorClassSql,
  resolveMutedErrorClasses,
} from '../../src/lib/admin/error-class.mjs'
import { clearConversationCacheTtls } from '../../src/lib/protocol/cache-ttl.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'

test('poison_abort is a request error and "error signature" is not a thinking signature', () => {
  const poison = classifyRequestError({
    status: 422,
    error_code: 'poison_abort',
    error_message: 'poison request aborted: identical error signature (9d2d81b5f150) reproduced across 2 healthy nodes',
  })
  assert.equal(poison.error_class, 'request')
  assert.equal(poison.error_label, '请求格式')
  // Older rows may lack the code; the message alone must still not read as 思考签名.
  assert.equal(
    classifyRequestError({
      status: 422,
      error_message:
        'poison request aborted: identical error signature (9d2d81b5f150) reproduced across 2 healthy nodes',
    }).error_class,
    'request',
  )
  assert.notEqual(
    classifyRequestError({ status: 502, error_message: 'payload signature verification failed' }).error_class,
    'signature',
  )

  for (const message of [
    'thinking signature invalid',
    'Invalid `signature` in thinking block',
    'messages.1.content.0: Invalid `signature` in `thinking` block',
    'messages.3.content.0.thinking.signature: Field required',
    'Function call is missing a thought_signature in functionCall parts.',
    'Unable to submit request because Thought signature is not valid.',
    'Corrupted thought signature.',
    'thoughtSignature mismatch',
    'skip_thought_signature_validator rejected',
    'messages.1: `thinking` block must contain thinking',
  ]) {
    assert.equal(classifyRequestError({ status: 400, error_message: message }).error_class, 'signature', message)
  }
})

test('classifyRequestError maps known codes and statuses', () => {
  assert.equal(classifyRequestError({ status: 200 }), null)
  assert.equal(classifyRequestError({ status: 503, error_code: 'server_overloaded' }).error_class, 'overloaded')
  assert.equal(classifyRequestError({ status: 429, error_code: 'upstream_rate_limit' }).error_class, 'rate_limit')
  assert.equal(classifyRequestError({ status: 400, error_code: 'invalid_json' }).error_class, 'request')
  assert.equal(classifyRequestError({ status: 400, error_code: 'api_key_model_not_allowed' }).error_class, 'request')
  assert.equal(
    classifyRequestError({ status: 400, error_message: 'thinking signature invalid' }).error_class,
    'signature',
  )
  assert.equal(classifyRequestError({ status: 401, error_code: 'invalid_api_key' }).error_class, 'auth')
  assert.equal(
    classifyRequestError({
      status: 401,
      error_code: 'auth_failed',
      error_message: 'missing or invalid credentials',
    }).error_class,
    'auth',
  )
  assert.equal(
    classifyRequestError({
      status: 401,
      error_message: 'Invalid credentials',
    }).error_class,
    'auth',
  )
  assert.equal(classifyRequestError({ status: 403, error_code: 'api_key_expired' }).error_class, 'auth')
  assert.equal(classifyRequestError({ status: 403, error_code: 'distill_blocked' }).error_class, 'distill')
  assert.equal(classifyRequestError({ status: 400, error_code: 'refusal_guard' }).error_class, 'refusal')
  assert.equal(classifyRequestError({ status: 403, error_code: 'refusal_guard' }).error_class, 'refusal')
  assert.equal(classifyRequestError({ status: 500, error_code: 'refusal_guard' }).error_class, 'refusal')
  assert.equal(classifyRequestError({ status: 503, error_code: 'refusal_guard' }).error_class, 'refusal')
  assert.equal(classifyRequestError({ status: 401, error_code: 'upstream_auth_error' }).error_class, 'credential')
  assert.equal(
    classifyRequestError({
      status: 401,
      error_code: 'upstream_auth_error',
      error_message: 'OAuth access token has been revoked',
      vm_id: 'vm-05',
    }).error_class,
    'credential',
  )
  assert.equal(classifyRequestError({ status: 504, error_code: 'upstream_timeout' }).error_class, 'timeout')
  assert.equal(classifyRequestError({ status: 503, error_code: 'slot_busy' }).error_class, 'overloaded')
  assert.equal(classifyRequestError({ status: 503, error_code: 'wrap_connection_error' }).error_class, 'other')
  assert.equal(classifyRequestError({ status: 503 }).error_class, 'unavailable')
  assert.equal(classifyRequestError({ status: 529 }).error_class, 'overloaded')
  assert.equal(classifyRequestError({ status: 503, error_code: 'kernel_unavailable' }).error_class, 'other')
  assert.equal(classifyRequestError({ status: 529, error_code: 'pool_overload_cooldown' }).error_class, 'overloaded')
  assert.equal(classifyRequestError({ status: 429, error_code: 'pool_rate_limited' }).error_class, 'rate_limit')
  assert.equal(classifyRequestError({ status: 429, error_code: 'daily_session_limit' }).error_class, 'rate_limit')
  assert.equal(classifyRequestError({ status: 503, error_code: 'daily_session_limit' }).error_class, 'rate_limit')
  assert.equal(SLA_OK_ERROR_CODES.has('daily_session_limit'), true)
  assert.equal(classifyRequestError({ status: 403, error_message: 'Just a moment Cloudflare' }).error_class, 'proxy')
  assert.equal(
    classifyRequestError({
      status: 400,
      error_code: 'upstream_invalid_request',
      error_message: 'Invalid `signature` in thinking block',
    }).error_class,
    'signature',
  )
  assert.equal(
    classifyRequestError({
      status: 400,
      error_code: 'upstream_invalid_request',
      error_message:
        'API Error: Claude Code is unable to respond to this request, which appears to violate our Usage Policy',
    }).error_class,
    'refusal',
  )
  assert.equal(
    classifyRequestError({
      status: 400,
      error_code: 'upstream_invalid_request',
      error_message: 'HTTP 400: Third-party apps now draw from your extra usage, not your plan limits.',
    }).error_class,
    'request',
  )
  assert.equal(
    classifyRequestError({
      status: 400,
      error_code: 'refusal_guard',
      error_message:
        'Third-party apps now draw from your extra usage, not your plan limits. Add more at claude.ai/settings/usage and keep going.',
    }).error_class,
    'request',
  )
  assert.equal(
    classifyRequestError({
      status: 400,
      error_code: 'third_party_client',
      error_message: 'Anthropic 将此请求识别为第三方客户端',
    }).error_class,
    'request',
  )
  assert.equal(
    classifyRequestError({
      status: 503,
      error_code: 'upstream_error',
      error_message: 'no third-party apps allowed on this subscription',
    }).error_class,
    'request',
  )
  assert.equal(
    classifyRequestError({
      status: 400,
      error_code: 'upstream_invalid_request',
      error_message: 'max_tokens: 1 is too small',
    }).error_class,
    'request',
  )
  for (const row of [
    {
      status: 400,
      error_code: 'upstream_invalid_request',
      error_message: 'tools.0.advisor_20260301.input_schema: Extra inputs are not permitted',
    },
    {
      status: 400,
      error_code: 'upstream_invalid_request',
      error_message:
        "tools.0: Input tag 'advisor_20260301' found using 'type' does not match any of the expected tags: 'bash_20250124'",
    },
    {
      status: 400,
      error_code: 'gateway_protocol_error',
      error_message: 'synthetic protocol mismatch',
    },
  ]) {
    const cls = classifyRequestError(row)
    assert.equal(cls.error_class, 'gateway_protocol', row.error_message)
    assert.equal(cls.error_owner, 'platform', row.error_message)
  }
  assert.equal(
    classifyRequestError({
      status: 401,
      error_code: 'upstream_auth_error',
      vm_id: 'slot',
      error_message: 'Usage Policy quoted inside an auth failure',
    }).error_class,
    'credential',
  )
  assert.equal(
    classifyRequestError({
      status: 503,
      error_code: 'upstream_error',
      error_message: '服务器负载过高稍后重试',
    }).error_class,
    'overloaded',
  )
  assert.equal(classifyRequestError({ status: 200, error_code: 'client_cancelled' }), null)
  assert.equal(classifyRequestError({ status: 499, error_code: 'client_cancelled' }), null)
  assert.equal(classifyRequestError({ status: 502, error_code: 'ECONNRESET' }).error_class, 'timeout')
  assert.equal(classifyRequestError({ status: 200, error_code: 'stream_incomplete' }), null)
  assert.equal(classifyRequestError({ status: 200, error_message: 'stream first-byte timeout' }), null)
})

test('session admission failures are platform errors, not provider timeouts or rate limits', () => {
  for (const code of [
    'session_busy',
    'session_in_flight',
    'session_queue_full',
    'session_queue_timeout',
    'session_node_busy',
  ]) {
    for (const status of [429, 529]) {
      const cls = classifyRequestError({ status, error_code: code, error_message: 'session_queue_timeout' })
      assert.equal(cls.error_class, 'other', `${code}@${status}`)
      assert.equal(cls.error_owner, 'platform', `${code}@${status}`)
      assert.equal(cls.error_code, code)
    }
  }
  const detail = classifyRequestError({
    status: 429,
    error_code: 'http_429',
    error_details: { sub_category: 'session_queue_timeout' },
  })
  assert.equal(detail.error_class, 'other')
  assert.equal(detail.error_owner, 'platform')
})

test('provider timeout and rate-limit classifications remain unchanged', () => {
  for (const [row, expectedClass] of [
    [{ status: 504, error_code: 'upstream_timeout', error_message: 'upstream timeout' }, 'timeout'],
    [{ status: 429, error_code: 'upstream_rate_limit' }, 'rate_limit'],
    [{ status: 504 }, 'timeout'],
    [{ status: 429 }, 'rate_limit'],
    [{ status: 529, error_code: 'provider_overloaded' }, 'overloaded'],
  ]) {
    const cls = classifyRequestError(row)
    assert.equal(cls.error_class, expectedClass)
    assert.equal(cls.error_owner, 'provider')
  }
})

test('error collection keeps session and key concurrency failures out of provider buckets', () => {
  const bag = collectErrors([
    { status: 529, error_code: 'session_busy', error_message: 'session_queue_timeout' },
    { status: 429, error_code: 'session_queue_timeout' },
    { status: 429, error_code: 'api_key_concurrency_limit', error_message: 'API key concurrency limit (2)' },
  ])
  assert.equal(bag.total, 3)
  assert.deepEqual(
    bag.by_class.map(({ id, owner, count }) => ({ id, owner, count })),
    [
      { id: 'other', owner: 'platform', count: 2 },
      { id: 'quota', owner: 'platform', count: 1 },
    ],
  )
})

test('collectErrors groups by class and code', () => {
  const bag = collectErrors([
    {
      ts: '2026-08-20T01:00:00Z',
      request_id: 'a',
      status: 503,
      error_code: 'server_overloaded',
      error_message: '负载过高',
    },
    {
      ts: '2026-08-20T01:01:00Z',
      request_id: 'b',
      status: 503,
      error_code: 'server_overloaded',
      error_message: '负载过高',
    },
    { ts: '2026-08-20T01:02:00Z', request_id: 'c', status: 429, error_code: 'upstream_rate_limit' },
    { ts: '2026-08-20T01:03:00Z', request_id: 'd', status: 200 },
  ])
  assert.equal(bag.total, 3)
  assert.equal(bag.by_class[0].id, 'overloaded')
  assert.equal(bag.by_class[0].count, 2)
  assert.equal(bag.by_code[0].error_code, 'server_overloaded')
  assert.equal(bag.recent.length, 3)
  assert.equal(enrichLogRow({ status: 503, error_code: 'server_overloaded' }).error_label, '过载排队')
})

test('mapProtocolClientError preserves daily_session_limit as HTTP 429 without upstream_* details', () => {
  const { mapProtocolClientError } = createHandleProtocol({
    json() {},
    writeSSEHeaders() {},
    readBody: async () => ({}),
    requireAuth: () => true,
    cfg: { rewrite: { enabled: false }, intercept: { rules: [] }, distill: { enabled: false }, limits: {}, paths: {} },
    requestLog: {},
    stickyRouter: {},
    accountQuota: {},
    apiKeyStore: {},
    apiScheduler: {},
    apiEndpointStore: {},
    failoverRunner: {},
    stats: { errors: 0, requests: 0, by_route: {} },
    routingConfig: {},
  })
  const msg = 'Anthropic accounts have reached their daily new session limit; resets at 2026-12-02T00:00:00.000Z'
  const failoverResult = {
    ok: false,
    status: 429,
    retryAfterSec: 3600,
    via: 'rust-scheduler',
    body: {
      type: 'error',
      error: {
        type: 'rate_limit_error',
        code: 'daily_session_limit',
        message: msg,
      },
    },
  }
  for (const strictPassthrough of [false, true]) {
    const logBag = {}
    const mapped = mapProtocolClientError(failoverResult, logBag, 'upstream_error', { strictPassthrough })
    assert.equal(mapped.status, 429)
    assert.equal(mapped.retryAfterSec, 3600)
    assert.deepEqual(mapped.body, {
      type: 'error',
      error: {
        type: 'rate_limit_error',
        code: 'daily_session_limit',
        message: msg,
      },
    })
    assert.equal(mapped.body.error.details, undefined)
    assert.equal(logBag.error_code, 'daily_session_limit')
    assert.equal(logBag.error_message, msg)
    assert.equal(logBag.error_details, undefined)
  }

  const logBagNoRetry = {}
  const noRetry = mapProtocolClientError(
    {
      ok: false,
      status: 429,
      body: { type: 'error', error: { type: 'rate_limit_error', code: 'daily_session_limit', message: msg } },
    },
    logBagNoRetry,
    'upstream_error',
  )
  assert.equal(noRetry.status, 429)
  assert.equal(noRetry.retryAfterSec, undefined)
  assert.equal(noRetry.body.error.code, 'daily_session_limit')
  assert.equal(noRetry.body.error.details, undefined)
})

test('resolveMutedErrorClasses defaults to auth and accepts an empty list', () => {
  assert.deepEqual(resolveMutedErrorClasses(null), ['auth'])
  assert.deepEqual(resolveMutedErrorClasses(undefined), ['auth'])
  assert.deepEqual(resolveMutedErrorClasses([]), [])
  assert.deepEqual(resolveMutedErrorClasses(['auth', 'nope']), ['auth'])
})

test('excludeErrorClassSql hides ingress auth without dropping oauth credential 401s', () => {
  const sql = excludeErrorClassSql('auth')
  assert.match(sql, /invalid_api_key/)
  assert.match(sql, /NOT \(/)
  assert.match(sql, /IFNULL\(error_code/)
  assert.match(sql, /upstream_auth_error/)
})

test('default auth mute keeps policy 403s that already name a non-auth class', async () => {
  const { DatabaseSync } = await import('node:sqlite')
  const db = new DatabaseSync(':memory:')
  db.exec('CREATE TABLE logs (status INTEGER, error_code TEXT, vm_id TEXT)')
  const insert = db.prepare('INSERT INTO logs VALUES (?, ?, ?)')
  for (const row of [
    [401, 'invalid_api_key', null],
    [403, null, null],
    [403, 'claude_code_only', null],
    [403, 'key_group_mismatch', null],
    [403, 'distill_blocked', null],
    [401, 'upstream_auth_error', null],
  ]) {
    insert.run(...row)
  }
  const kept = db
    .prepare(`SELECT error_code FROM logs WHERE ${excludeErrorClassSql('auth')}`)
    .all()
    .map((r) => r.error_code)
  assert.deepEqual(kept.sort(), ['claude_code_only', 'distill_blocked', 'key_group_mismatch', 'upstream_auth_error'])
})

test('Requirement 4: 503 sub-categories and client 429 overload rewrites classify accurately', () => {
  for (const [code, expectedClass] of [
    ['continuation_storage_error', 'other'],
    ['tool_grant_storage_error', 'other'],
    ['storage_unavailable', 'other'],
    ['worker_process_exit', 'other'],
    ['scheduler_unavailable', 'other'],
    ['provider_overloaded', 'overloaded'],
    ['runtime_queue_full', 'overloaded'],
    ['runtime_queue_timeout', 'overloaded'],
    ['upstream_server_error', 'upstream'],
    ['no_available_account', 'unavailable'],
  ]) {
    assert.equal(classifyRequestError({ status: 429, error_code: code }).error_class, expectedClass, code)
    assert.equal(classifyRequestError({ status: 503, error_code: code }).error_class, expectedClass, `${code}@503`)
  }
  assert.equal(classifyRequestError({ status: 429, error_message: '负载过高稍后重试' }).error_class, 'overloaded')
  assert.equal(
    classifyRequestError({
      status: 429,
      error_code: 'http_429',
      error_details: { sub_category: 'continuation_storage_error' },
    }).error_class,
    'other',
  )
})

// Key-gate rejections: handler-level log attribution (OAuth, API and Codex paths).
const routes = [
  {
    name: 'OAuth Claude',
    category: 'oauth',
    protocol: 'anthropic.messages',
    pathName: '/v1/messages',
    body: { model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hello' }] },
  },
  {
    name: 'API backend',
    category: 'api',
    protocol: 'anthropic.messages',
    pathName: '/v1/messages',
    body: { model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hello' }] },
  },
  {
    name: 'Codex',
    category: 'oauth',
    protocol: 'openai.responses',
    pathName: '/v1/responses',
    body: { model: 'gpt-6-sol', input: 'hello' },
  },
]

const gates = [
  {
    code: 'api_key_concurrency_limit',
    message: 'API key concurrency limit (2)',
    limit_type: 'key_concurrency',
    current: 2,
    limit: 2,
    remaining: 0,
    reset_at: null,
    retry_after: 1.25,
  },
  {
    code: 'user_concurrency_limit',
    message: 'User concurrency limit (3)',
    retry_after: 2,
  },
  // makeApiKeyGateError supplies the code as the message. Logging the raw
  // gate.message instead of the normalized response would lose it on Codex.
  { code: 'api_key_quota_exhausted', status: 402, retry_after: 60 },
]

function harness(t, route, gate, acquireMethod) {
  const seen = { acquire: [], release: [], usage: [], metadata: [], upstream: [], finished: [], aborted: 0 }
  const unexpectedUpstream = (name) => () => {
    seen.upstream.push(name)
    throw new Error(`Unexpected upstream call: ${name}`)
  }
  const req = Object.assign(new EventEmitter(), {
    method: 'POST',
    url: route.pathName,
    headers: { 'user-agent': 'key-gate-test' },
    apiKeyKind: 'managed',
    apiKeyRecord: { id: 'key-fixture', category: route.category, group_type: 'all', allowed_models: '[]' },
  })
  const res = Object.assign(new EventEmitter(), {
    statusCode: 200,
    headersSent: false,
    writableEnded: false,
    headers: {},
    wire: '',
    setHeader(name, value) {
      assert.equal(this.headersSent, false)
      this.headers[name.toLowerCase()] = value
    },
    end(data = '') {
      assert.equal(this.writableEnded, false, 'only one response is written')
      this.headersSent = true
      this.writableEnded = true
      this.wire += String(data)
      // Capture at response time, not after handleProtocol returns: log fields
      // must already be set when a synchronous finish listener runs.
      this.emit('finish')
    },
    write: unexpectedUpstream('stream.write'),
  })
  const schedulerRuntime = createMockSchedulerRuntime({ nodes: [] })
  t.after(() => {
    req.removeAllListeners()
    res.removeAllListeners()
    schedulerRuntime.reset()
    clearConversationCacheTtls()
  })
  t.mock.method(schedulerRuntime, 'acquireNode', unexpectedUpstream('scheduler.acquireNode'))
  t.mock.method(schedulerRuntime, 'commitLease', unexpectedUpstream('scheduler.commitLease'))
  t.mock.method(schedulerRuntime, 'releaseLease', unexpectedUpstream('scheduler.releaseLease'))
  const apiKeyStore = {
    acquire(record) {
      seen.acquire.push({ method: 'acquire', record })
      return gate
    },
    release(record) {
      seen.release.push(record)
    },
    recordUsage(...args) {
      seen.usage.push(args)
    },
  }
  if (acquireMethod === 'acquireAsync') {
    apiKeyStore.acquireAsync = async (record) => {
      seen.acquire.push({ method: 'acquireAsync', record })
      await Promise.resolve()
      return gate
    }
  }
  const stats = { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 }
  const handler = createHandleProtocol({
    json(response, status, body) {
      response.statusCode = status
      response.setHeader('Content-Type', 'application/json')
      response.end(JSON.stringify(body))
      return body
    },
    writeSSEHeaders: unexpectedUpstream('stream.headers'),
    readBody: async () => structuredClone(route.body),
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1 << 20, upstream_timeout_ms: 2000 },
      // No disk-backed runtime, VM inventory or routing file is needed at the gate.
      paths: {},
    },
    requestLog: {
      start: () => ({ request_id: 'request-fixture', mode: 'normal', t0: Date.now() }),
      finish(ctx, row) {
        seen.finished.push(structuredClone(row))
        ctx._liveSettled = true
      },
      abort() {
        seen.aborted += 1
      },
    },
    stickyRouter: {},
    accountQuota: {},
    apiKeyStore,
    schedulerRuntime,
    apiScheduler: {
      // Metadata lookup precedes the key gate; reservation and forwarding do not.
      matchEndpoints(model) {
        seen.metadata.push(model)
        return {
          ok: true,
          endpoint: { id: 'endpoint-fixture', kind: 'claude', protocol: 'anthropic', body_policy: 'caller' },
          upstream_model: model,
        }
      },
      acquire: unexpectedUpstream('api.acquire'),
      commitLease: unexpectedUpstream('api.commitLease'),
      releaseLease: unexpectedUpstream('api.releaseLease'),
    },
    apiEndpointStore: {},
    failoverRunner: { run: unexpectedUpstream('claude.run') },
    codexOps: {
      writeCodexKernelConfig: unexpectedUpstream('codex.writeConfig'),
      ensureCodexKernel: unexpectedUpstream('codex.ensureKernel'),
      streamCodexKernel: unexpectedUpstream('codex.stream'),
    },
    stats,
    routingConfig: { compatibility: { persona_preset: 'zero' }, failover: {}, batch_group: { enabled: false } },
    groupsRepo: { rateMultiplier: () => 1 },
  })
  return { handler, req, res, seen, stats }
}

for (const route of routes) {
  for (const acquireMethod of ['acquireAsync', 'acquire']) {
    for (const rejection of gates) {
      test(`${route.name}: ${rejection.code} logs quota/platform via ${acquireMethod}`, async (t) => {
        const gate = { ok: false, status: 429, ...rejection }
        const { handler, req, res, seen, stats } = harness(t, route, gate, acquireMethod)
        await handler.handleProtocol(req, res, route.protocol, route.pathName)
        const expectedMessage = gate.message || gate.code
        const expectedError = {
          type: gate.code === 'api_key_quota_exhausted' ? 'quota_error' : 'rate_limit_error',
          code: gate.code,
          message: expectedMessage,
          ...(gate.limit_type
            ? {
                details: {
                  limit_type: gate.limit_type,
                  current: gate.current,
                  limit: gate.limit,
                  remaining: gate.remaining,
                  reset_at: gate.reset_at,
                  retry_after: gate.retry_after,
                },
              }
            : {}),
        }
        assert.equal(res.statusCode, gate.status)
        assert.deepEqual(JSON.parse(res.wire), { error: expectedError }, 'the public response envelope stays unchanged')
        assert.equal(res.headers['retry-after'], String(Math.ceil(gate.retry_after)))
        assert.equal(res.writableEnded, true)
        assert.equal(stats.errors, 1)
        assert.deepEqual(seen.acquire, [{ method: acquireMethod, record: req.apiKeyRecord }])
        assert.deepEqual(seen.release, [], "a failed acquire must not release another request's key slot")
        assert.deepEqual(seen.usage, [], 'a gate rejection spends no usage')
        assert.deepEqual(seen.metadata, route.category === 'api' ? [route.body.model] : [])
        assert.deepEqual(seen.upstream, [], 'the rejected request never reaches a scheduler or upstream')
        assert.equal(seen.aborted, 0)
        assert.equal(seen.finished.length, 1, 'response finish persists exactly one log row')
        // Repeated lifecycle notifications must not duplicate the saved error.
        res.emit('finish')
        res.emit('close')
        assert.equal(seen.finished.length, 1)
        const [row] = seen.finished
        assert.equal(row.status, gate.status)
        assert.equal(row.protocol, route.protocol)
        assert.equal(row.model, route.body.model)
        assert.deepEqual(
          { code: row.error_code, message: row.error_message },
          { code: gate.code, message: expectedMessage },
          'finish must receive the normalized key-gate code/message before the response is written',
        )
        const classified = classifyRequestError(row)
        assert.equal(classified.error_class, 'quota')
        assert.equal(classified.error_owner, 'platform')
        assert.equal(classified.error_code, gate.code)
        const errors = collectErrors(seen.finished)
        assert.equal(errors.total, 1)
        assert.deepEqual(
          errors.by_class.map(({ id, owner, count }) => ({ id, owner, count })),
          [{ id: 'quota', owner: 'platform', count: 1 }],
        )
        assert.equal(errors.by_code.length, 1)
        assert.equal(errors.by_code[0].error_class, 'quota')
        assert.equal(errors.by_code[0].error_owner, 'platform')
        assert.equal(errors.by_code[0].error_code, gate.code)
        assert.equal(errors.by_code[0].last_message, expectedMessage)
        assert.equal(errors.by_code[0].last_status, gate.status)
        assert.equal(errors.recent[0].error_class, 'quota')
        assert.equal(errors.recent[0].error_owner, 'platform')
        assert.equal(errors.recent[0].error_message, expectedMessage)
      })
    }
  }
}

test('classifyRequestError maps Gemini, Codex, license_*, local_slot_*, and API upstream 401/403 without silent drops', async () => {
  for (const [row, expected] of [
    [{ status: 401, error_code: 'gemini_oauth_required' }, 'credential'],
    [{ status: 403, error_code: 'gemini_auth_failed' }, 'credential'],
    [{ status: 403, error_code: 'gemini_account_suspended' }, 'credential'],
    [{ status: 403, error_code: 'gemini_account_ineligible' }, 'credential'],
    [{ status: 403, error_code: 'gemini_location_unsupported' }, 'credential'],
    [{ status: 403, error_code: 'gemini_account_verification_required' }, 'credential'],
    [{ status: 502, error_code: 'gemini_proxy_error' }, 'proxy'],
    [{ status: 503, error_code: 'gemini_proxy_unavailable' }, 'proxy'],
    [{ status: 429, error_code: 'gemini_quota_exhausted' }, 'quota'],
    [{ status: 429, error_code: 'gemini_content_rejected' }, 'refusal'],
    [{ status: 409, error_code: 'gemini_session_conflict' }, 'request'],
    [{ status: 400, error_code: 'gemini_invalid_request' }, 'request'],
    [{ status: 400, error_code: 'gemini_unsupported_turn' }, 'request'],
    [{ status: 403, error_code: 'token_revoked' }, 'credential'],
    [{ status: 401, error_code: 'oauth_revoked' }, 'credential'],
    [{ status: 429, error_code: 'usage_limit_reached' }, 'quota'],
    [{ status: 403, error_code: 'image_generation_unavailable' }, 'request'],
    // license_* and local_slot_* stay 'other' even when vm_id is populated.
    [{ status: 403, error_code: 'license_invalid', vm_id: 'gemini:env-1', error_message: 'invalid' }, 'other'],
    [{ status: 403, error_code: 'license_custom_future', vm_id: 'vm-1' }, 'other'],
    [{ status: 503, error_code: 'local_slot_custom_fault', vm_id: 'vm-1' }, 'other'],
    // API channel upstream 401/403 must classify as credential, not muted ingress auth.
    [{ status: 401, vm_id: null, endpoint_id: 'ep_1', error_message: 'Invalid API key' }, 'credential'],
    [{ status: 403, vm_id: null, via: 'api-kernel', error_code: 'upstream_error' }, 'credential'],
    [{ status: 401, vm_id: null, via: 'api-kernel', error_code: 'invalid_api_key' }, 'credential'],
    [{ status: 401, vm_id: null, error_code: 'http_401' }, 'credential'],
    // Proxy 403 still wins over credential even on api-kernel.
    [{ status: 403, vm_id: null, via: 'api-kernel', error_message: 'Cloudflare Just a moment' }, 'proxy'],
    // Inbound client bad API key remains auth.
    [{ status: 401, vm_id: null, error_code: 'invalid_api_key', error_message: 'Invalid API key' }, 'auth'],
  ]) {
    assert.equal(classifyRequestError(row).error_class, expected, JSON.stringify(row))
  }

  const { DatabaseSync } = await import('node:sqlite')
  const db = new DatabaseSync(':memory:')
  db.exec('CREATE TABLE logs (status INTEGER, error_code TEXT, vm_id TEXT)')
  const insert = db.prepare('INSERT INTO logs VALUES (?, ?, ?)')
  for (const row of [
    [401, 'invalid_api_key', null],
    [403, null, null],
    [401, 'http_401', null],
    [403, 'license_invalid', null],
  ]) {
    insert.run(...row)
  }
  const kept = db
    .prepare(`SELECT error_code FROM logs WHERE ${excludeErrorClassSql('auth')}`)
    .all()
    .map((r) => r.error_code)
  assert.deepEqual(kept.sort(), ['http_401', 'license_invalid'])
})

test('collectErrors hydrates last_vm_id, last_vm_code, top_vms (top 3), and recent.vm_code from slot_identities', async () => {
  const { DatabaseSync } = await import('node:sqlite')
  const db = new DatabaseSync(':memory:')
  db.exec(`
    CREATE TABLE slot_identities (
      slot_id TEXT PRIMARY KEY,
      raw_id TEXT NOT NULL,
      provider TEXT NOT NULL,
      slot_seq INTEGER NOT NULL,
      slot_code TEXT NOT NULL,
      email TEXT,
      display_name TEXT,
      active INTEGER NOT NULL DEFAULT 1,
      created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL
    );
    INSERT INTO slot_identities VALUES
      ('gemini:gemini-111111111111111111111111', 'gemini-111111111111111111111111', 'gemini', 1, 'g-01', 'a@g', NULL, 1, '2026-01-01', '2026-01-01'),
      ('vm-01', 'vm-01', 'anthropic', 1, 'vm-a-01', 'b@a', NULL, 1, '2026-01-01', '2026-01-01'),
      ('vm-31', 'vm-31', 'openai', 1, 'vm-c-01', 'c@o', NULL, 1, '2026-01-01', '2026-01-01'),
      ('vm-32', 'vm-32', 'openai', 2, 'vm-c-02', 'd@o', NULL, 1, '2026-01-01', '2026-01-01');
  `)
  const rows = [
    {
      ts: '2026-08-20T01:05:00Z',
      request_id: 'r1',
      status: 429,
      error_code: 'upstream_rate_limit',
      vm_id: 'gemini:gemini-111111111111111111111111',
    },
    {
      ts: '2026-08-20T01:04:00Z',
      request_id: 'r2',
      status: 429,
      error_code: 'upstream_rate_limit',
      vm_id: 'gemini:gemini-111111111111111111111111',
    },
    {
      ts: '2026-08-20T01:03:00Z',
      request_id: 'r3',
      status: 429,
      error_code: 'upstream_rate_limit',
      vm_id: 'gemini:gemini-111111111111111111111111',
    },
    { ts: '2026-08-20T01:02:00Z', request_id: 'r4', status: 429, error_code: 'upstream_rate_limit', vm_id: 'vm-01' },
    { ts: '2026-08-20T01:01:30Z', request_id: 'r5', status: 429, error_code: 'upstream_rate_limit', vm_id: 'vm-01' },
    { ts: '2026-08-20T01:01:00Z', request_id: 'r6', status: 429, error_code: 'upstream_rate_limit', vm_id: 'vm-31' },
    { ts: '2026-08-20T01:00:00Z', request_id: 'r7', status: 429, error_code: 'upstream_rate_limit', vm_id: 'vm-32' },
  ]
  const bag = collectErrors(rows, { db })
  assert.equal(bag.by_code.length, 1)
  const entry = bag.by_code[0]
  assert.equal(entry.last_vm_id, 'gemini:gemini-111111111111111111111111')
  assert.equal(entry.last_vm_code, 'g-01')
  assert.deepEqual(entry.top_vms, [
    { vm_id: 'gemini:gemini-111111111111111111111111', vm_code: 'g-01', count: 3 },
    { vm_id: 'vm-01', vm_code: 'vm-a-01', count: 2 },
    { vm_id: 'vm-31', vm_code: 'vm-c-01', count: 1 },
  ])
  assert.equal(bag.recent[0].vm_code, 'g-01')
  db.close()
})
