import test from 'node:test'
import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import { classifyRequestError, collectErrors } from '../../src/lib/admin/error-class.mjs'
import { clearConversationCacheTtls } from '../../src/lib/protocol/cache-ttl.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'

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
