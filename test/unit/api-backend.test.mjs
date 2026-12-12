import test, { beforeEach, afterEach } from 'node:test'
import { createTranslation } from '../../src/lib/translation/translate.mjs'
import assert from 'node:assert/strict'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

import fs from 'node:fs'
import http from 'node:http'
import { EventEmitter } from 'node:events'
import { Readable } from 'node:stream'
import os from 'node:os'
import path from 'node:path'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { createFailoverMockSchedulerRuntime, createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'

let databaseFixture
beforeEach(async () => {
  databaseFixture = await openTestDatabase({ global: true, prefix: 'entry_effort' })
})
afterEach(async () => {
  await databaseFixture?.close()
  databaseFixture = null
})

function makeMockApiScheduler(pickFn) {
  const runtime = createMockSchedulerRuntime()
  return {
    matchEndpoints: pickFn,
    async acquire(requestedModel, opts = {}) {
      const picked = pickFn(requestedModel, Date.now(), opts)
      if (!picked?.ok) return picked
      const epId = picked.endpoint?.id || 'ep-test'
      const acquired = await (opts.schedulerRuntime || runtime).acquireNode({
        ...opts,
        nodeTypes: ['api_endpoint'],
        allowedNodeKeys: [`api_endpoint:${epId}`],
        model: requestedModel,
      })
      return {
        ...picked,
        leaseId: acquired.lease_id,
        leaseTtlMs: acquired.lease_ttl_ms,
        nodeKey: acquired.selected_node.node_key,
        resolvedPoolId: acquired.resolved_pool_id,
      }
    },
    async commitLease(leaseId, opts = {}) {
      return (opts.schedulerRuntime || runtime).commitLease(leaseId)
    },
    async releaseLease(leaseId, payload = {}, opts = {}) {
      return (opts.schedulerRuntime || runtime).releaseLease(leaseId, payload)
    },
  }
}
import { StickyRouter } from '../../src/lib/pool/sticky-router.mjs'
import { FailoverRunner } from '../../src/lib/pool/failover-runner.mjs'
import { CRS_OFFICIAL_AGENT_PROMPT, CRS_OFFICIAL_CLI_SYSTEM } from '../../src/lib/identity/crs-persona.mjs'
import { OFFICIAL_303_HARNESS } from '../../src/lib/identity/official-profiles.mjs'
import { sessionIdFromOutboundBody } from '../../src/lib/identity/identity-rewrite.mjs'
import { DEFAULT_AGENT_STANDING } from '../../src/lib/identity/persona-template.mjs'
import {
  forwardAnthropicProtocolHeaders,
  isOpenAIResponsesCommitEvent,
  resolveInferenceBackend,
  messagesUrl,
  runApiInference,
} from '../../src/lib/pool/api-protocol.mjs'
import { OFFICIAL_CLAUDE_CLI_UA } from '../../src/lib/identity/vm-identity.mjs'
import { createClaudeMessageAssembler, applyClaudeSSELineToMessage } from '../../src/lib/protocol/convert.mjs'

const unixTest = process.platform === 'win32' ? test.skip : test

function fakeResponse() {
  return { headersSent: false, on() {}, once() {}, off() {}, write() {}, end() {} }
}

function messageStart() {
  return `data: ${JSON.stringify({
    type: 'message_start',
    message: { type: 'message', role: 'assistant', content: [], model: 'upstream-model' },
  })}\n\n`
}

function messageStop() {
  return `data: ${JSON.stringify({ type: 'message_stop' })}\n\n`
}

function completeAnthropicSse(extraEvents = '') {
  return messageStart() + extraEvents + messageStop()
}

test('only a managed key explicitly marked api uses the Anthropic address path', () => {
  assert.equal(resolveInferenceBackend({ apiKeyKind: 'managed', apiKeyRecord: { category: 'api' } }), 'api')
  assert.equal(resolveInferenceBackend({ apiKeyKind: 'managed', apiKeyRecord: { category: ' API ' } }), 'api')
  assert.equal(resolveInferenceBackend({ apiKeyKind: 'managed', apiKeyRecord: { category: 'oauth' } }), 'oauth')
  assert.equal(resolveInferenceBackend({ apiKeyKind: 'managed', apiKeyRecord: {} }), 'oauth')
  assert.equal(resolveInferenceBackend({ apiKeyKind: 'master', headers: { 'x-kin-backend': 'api' } }), 'oauth')
  assert.equal(resolveInferenceBackend({ apiKeyKind: 'master', apiKeyRecord: { category: 'api' } }), 'oauth')
  assert.equal(resolveInferenceBackend({ headers: { 'x-kin-backend': 'api' } }), 'oauth')
})

test('API HTTP 200 with terminal SSE 429 switches endpoint and reports the terminal status', async (t) => {
  let upstreamHits = 0
  t.mock.method(http, 'request', (_options, onResponse) => {
    const req = new EventEmitter()
    req.write = () => {}
    req.end = () => {
      upstreamHits++
      const failure = upstreamHits % 2 === 1
      const frames = failure
        ? 'data: {"type":"response.created","response":{"id":"resp_first","output":[]}}\n\n' +
          `data: ${JSON.stringify({
            type: 'error',
            error: {
              type: 'rate_limit_error',
              code: 'rate_limit_exceeded',
              status: 429,
              message: 'quota exhausted',
            },
          })}\n\n`
        : 'data: {"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"recovered"}\n\n' +
          `data: ${JSON.stringify({
            type: 'response.completed',
            response: {
              id: 'resp_second',
              status: 'completed',
              model: 'gpt-5.4',
              output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'recovered' }] }],
              usage: { input_tokens: 1, output_tokens: 1 },
            },
          })}\n\n`
      const response = Readable.from([frames])
      response.statusCode = 200
      response.headers = { 'content-type': 'text/event-stream' }
      onResponse(response)
      req.emit('close')
    }
    return req
  })
  for (const stream of [false, true]) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-api-terminal429-'))
    t.after(() => fs.rmSync(root, { recursive: true, force: true }))
    const routingFile = path.join(root, 'routing.json')
    fs.writeFileSync(routingFile, '{}')
    const selection = (id) => ({
      ok: true,
      endpoint: { id, kind: 'openai', protocol: 'openai', base_url: 'https://fixture.invalid' },
      key: { id: `key-${id}`, api_key: 'fixture' },
      upstream_model: 'gpt-5.4',
      nodeKey: `api_endpoint:${id}`,
      leaseId: `lease-${id}`,
    })
    const switches = []
    const released = []
    const commits = []
    const cooldowns = []
    const res = fakeResponse()
    let wire = ''
    res.write = (chunk) => {
      wire += chunk
    }
    const handler = createHandleProtocol({
      json: (_res, status, body) => {
        res.status = status
        res.body = body
      },
      writeSSEHeaders: () => {
        res.headersSent = true
      },
      readBody: async () => ({
        model: 'claude-sonnet-4-6',
        max_tokens: 32,
        stream,
        messages: [{ role: 'user', content: 'hi' }],
      }),
      requireAuth: () => true,
      cfg: {
        rewrite: { enabled: false },
        intercept: { rules: [] },
        distill: { enabled: false },
        limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000 },
        paths: { data: root },
      },
      requestLog: { start: () => ({ request_id: `terminal429-${stream}` }), finish() {} },
      stickyRouter: {},
      accountQuota: {},
      apiKeyStore: { acquire: () => ({ ok: true }), release() {} },
      schedulerRuntime: createMockSchedulerRuntime(),
      apiScheduler: {
        matchEndpoints: () => selection('first'),
        async acquire() {
          return selection('first')
        },
        async switchEndpoint(args) {
          assert.equal(res.headersSent, false, 'metadata and error must stay uncommitted')
          switches.push(args)
          return selection('second')
        },
        async commitLease(id) {
          commits.push(id)
        },
        async releaseLease(id, payload) {
          released.push({ id, payload })
        },
      },
      apiEndpointStore: {
        setKeyCooldown(id) {
          cooldowns.push(id)
        },
      },
      stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
      routingConfigPath: routingFile,
      routingConfig: { compatibility: { persona_preset: 'zero' }, failover: {} },
      groupsRepo: { rateMultiplier: () => 1 },
    })
    await handler.handleProtocol(
      {
        method: 'POST',
        url: '/v1/messages',
        headers: { authorization: 'Bearer sk-fixture', 'user-agent': 'test-client', 'x-kin-delivery': 'verified' },
        apiKeyKind: 'managed',
        apiKeyRecord: { category: 'api' },
        once() {},
        off() {},
      },
      res,
      'anthropic.messages',
      '/v1/messages',
    )
    assert.equal(upstreamHits, stream ? 4 : 2)
    assert.equal(switches.length, 1)
    assert.equal(switches[0].failure.http_status, 429)
    assert.equal(switches[0].failure.error_class, 'rate_limit429')
    assert.equal(switches[0].failure.error_signature, 'rate_limit_exceeded')
    assert.equal(switches[0].releaseLeaseId, 'lease-first')
    assert.deepEqual(switches[0].nextAttempt.excludeNodes, ['api_endpoint:first'])
    assert.deepEqual(cooldowns, ['key-first'])
    assert.deepEqual(commits, ['lease-second'])
    assert.equal(released.length, 1)
    assert.equal(released[0].id, 'lease-second')
    assert.equal(released[0].payload.outcome, 'ok')
    assert.equal(released[0].payload.http_status, 200)
    if (stream) {
      assert.match(wire, /recovered/)
      assert.doesNotMatch(wire, /quota exhausted/)
    } else {
      assert.equal(res.status, 200)
      assert.equal(res.body.content[0].text, 'recovered')
    }
  }
})

test('Gemini API declared tool responses expose no rawName in JSON or SSE', async (t) => {
  let calls = 0
  t.mock.method(http, 'request', (options, onResponse) => {
    assert.equal(options.path, '/internal/forward')
    calls++
    const req = new EventEmitter()
    req.write = (payload) => {
      const body = JSON.parse(JSON.parse(payload).body)
      assert.equal(body.tools[0].functionDeclarations[0].name, 'known')
    }
    req.end = () => {
      const response = Readable.from([
        `data: ${JSON.stringify({
          candidates: [
            {
              content: {
                role: 'model',
                parts: [{ functionCall: { id: 'call_known', name: 'mcp_crag_known', args: {} } }],
              },
              finishReason: 'STOP',
            },
          ],
        })}\n\n`,
      ])
      response.statusCode = 200
      response.headers = { 'content-type': 'text/event-stream' }
      onResponse(response)
      req.emit('close')
    }
    return req
  })
  for (const clientStream of [false, true]) {
    let wire = ''
    const result = await runApiInference({
      cfg: { paths: { data: os.tmpdir() } },
      res: { headersSent: false, write: (chunk) => (wire += chunk) },
      protocol: 'openai.responses',
      clientStream,
      deliveryMode: 'verified',
      inbound: {
        model: 'gemini-2.5-pro',
        input: 'check',
        tools: [{ type: 'function', name: 'known', parameters: { type: 'object', properties: {} } }],
      },
      converters: { writeSSEHeaders: () => {} },
      picked: {
        ok: true,
        endpoint: { id: 'ep', kind: 'gemini', protocol: 'gemini', base_url: 'https://fixture.invalid' },
        key: { id: 'key', api_key: 'fixture' },
        upstream_model: 'gemini-2.5-pro',
      },
    })
    assert.equal(result.ok, true)
    assert.equal(result.outboundBodySource, 'gemini_api', 'exercise the decoder path without restore')
    const outputs = clientStream
      ? wire
          .split('\n')
          .filter((line) => line.startsWith('data: ') && line !== 'data: [DONE]')
          .map((line) => JSON.parse(line.slice(6)))
      : [result.body]
    const items = clientStream
      ? outputs.filter((event) => event.type === 'response.output_item.done').map((event) => event.item)
      : result.body.output
    assert.equal(items.filter((item) => item.type === 'function_call' && item.name === 'known').length, 1)
    const checkKeys = (value) => {
      if (!value || typeof value !== 'object') return
      assert.equal(Object.hasOwn(value, 'rawName'), false)
      for (const child of Object.values(value)) checkKeys(child)
    }
    checkKeys(result)
    checkKeys(outputs)
  }
  assert.equal(calls, 2)
})

test('tenant api-category keys cannot reach platform API endpoints', async () => {
  const response = fakeResponse()
  let picked = 0
  const handler = createHandleProtocol({
    json: (_res, status, body) => {
      response.status = status
      response.body = body
      return body
    },
    writeSSEHeaders() {},
    readBody: async () => ({ model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hello' }] }),
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000 },
      paths: { data: os.tmpdir() },
    },
    requestLog: { start: () => ({ request_id: 'api-tenant-test' }), finish() {} },
    stickyRouter: {},
    accountQuota: {},
    apiKeyStore: { acquire: () => ({ ok: true }), release() {}, users: { getById: () => ({ role: 'user' }) } },
    apiScheduler: {
      matchEndpoints: () => {
        picked += 1
        return { ok: false }
      },
    },
    apiEndpointStore: {},
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfig: { failover: {} },
    groupsRepo: { rateMultiplier: () => 1 },
  })
  const req = {
    method: 'POST',
    url: '/v1/messages',
    headers: { authorization: 'Bearer sk-vm-tenant', 'user-agent': 'test-client' },
    apiKeyKind: 'managed',
    apiKeyRecord: { category: 'api', user_id: 'u1' },
    once() {},
    off() {},
  }
  await handler.handleProtocol(req, response, 'anthropic.messages', '/v1/messages')
  assert.equal(response.status, 403)
  assert.equal(response.body.error.code, 'api_backend_forbidden')
  assert.equal(picked, 0)
})

test('messagesUrl appends /v1/messages?beta=true', () => {
  assert.equal(messagesUrl('https://api.example.com'), 'https://api.example.com/v1/messages?beta=true')
  assert.equal(messagesUrl('https://api.example.com/'), 'https://api.example.com/v1/messages?beta=true')
})

test('API backend applies the global official_full persona setting', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-api-persona-'))
  const routingFile = path.join(root, 'routing.json')
  const socketPath = path.join(root, 'run', 'api-kernel.sock')
  fs.mkdirSync(path.dirname(socketPath), { recursive: true })
  fs.writeFileSync(
    routingFile,
    JSON.stringify({
      compatibility: {
        persona_preset: 'official_full',
        overlay_preset: 'off',
        agent_standing_presets: { official_full: true },
      },
    }),
  )
  let received = null
  const kernel = http.createServer((req, res) => {
    const chunks = []
    req.on('data', (chunk) => chunks.push(chunk))
    req.on('end', () => {
      received = JSON.parse(Buffer.concat(chunks).toString('utf8'))
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.end(completeAnthropicSse())
    })
  })
  await new Promise((resolve, reject) => {
    kernel.once('error', reject)
    kernel.listen(socketPath, resolve)
  })
  const response = fakeResponse()
  const stats = { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 }
  const handler = createHandleProtocol({
    json: (_res, status, body) => {
      response.status = status
      response.body = body
      return body
    },
    writeSSEHeaders() {},
    readBody: async () => ({ model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hello' }] }),
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000 },
      paths: { data: root },
    },
    requestLog: { start: () => ({ request_id: 'api-persona-test' }), finish() {} },
    stickyRouter: {},
    accountQuota: {},
    apiKeyStore: { acquire: () => ({ ok: true }), release() {} },
    schedulerRuntime: createMockSchedulerRuntime(),
    apiScheduler: makeMockApiScheduler(() => ({
      ok: true,
      endpoint: { id: 'ep-test', kind: 'claude', protocol: 'anthropic', base_url: 'https://upstream.invalid' },
      upstream_model: 'claude-haiku-4-5',
      key: { id: 'key-test', api_key: 'secret' },
    })),
    apiEndpointStore: {},
    stats,
    routingConfigPath: routingFile,
    routingConfig: {
      compatibility: {
        persona_preset: 'official_full',
        overlay_preset: 'off',
        agent_standing_presets: { official_full: true },
      },
      failover: {},
    },
    groupsRepo: { rateMultiplier: () => 1 },
  })
  const req = {
    method: 'POST',
    url: '/v1/messages',
    headers: { authorization: 'Bearer sk-vm-api', 'user-agent': 'test-client' },
    apiKeyKind: 'managed',
    apiKeyRecord: { category: 'api' },
    once() {},
    off() {},
  }
  try {
    await handler.handleProtocol(req, response, 'anthropic.messages', '/v1/messages')
    assert.equal(response.status, 200)
    assert.ok(received)
    const outbound = JSON.parse(received.body)
    const texts = outbound.system.map((block) => String(block.text || ''))
    const shape = JSON.stringify({
      system: texts.map((t) => t.slice(0, 60)),
      roles: outbound.messages.map((m) => m.role),
    })
    assert.match(texts[0], /^x-anthropic-billing-header: /, shape)
    assert.equal(texts[1], CRS_OFFICIAL_CLI_SYSTEM, shape)
    assert.ok(texts[2].startsWith(`${DEFAULT_AGENT_STANDING}\n${OFFICIAL_303_HARNESS}`), shape)
    assert.equal(
      texts.some((text) => text.includes(CRS_OFFICIAL_AGENT_PROMPT.slice(0, 80))),
      false,
      shape,
    )
    // claude-haiku-4-5 rejects mid-conversation role=system: the Environment must not reach the wire as a message.
    assert.equal(
      outbound.messages.some((message) => message.role === 'system'),
      false,
      shape,
    )
    assert.ok(
      texts.some((text) => text.includes('# Environment')),
      shape,
    )
  } finally {
    await new Promise((resolve) => kernel.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
})

/**
 * One API-backend hop against a local fake kernel, returning what reached it.
 * `endpoint` is merged into what the scheduler picks, so a test can set
 * `body_policy` the way an operator would (#1321).
 */
async function apiBackendHop({
  claudeTranslation,
  endpoint = {},
  body,
  reqHeaders = {},
  pick,
  routing,
  protocol = 'anthropic.messages',
  upstreamSse,
} = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-api-body-policy-'))
  const routingFile = path.join(root, 'routing.json')
  const socketPath = path.join(root, 'run', 'api-kernel.sock')
  fs.mkdirSync(path.dirname(socketPath), { recursive: true })
  const compatibility = routing || {
    persona_preset: 'official_full',
    overlay_preset: 'off',
    agent_standing_presets: { official_full: true },
  }
  fs.writeFileSync(routingFile, JSON.stringify({ compatibility }))
  let received = null
  const kernel = http.createServer((req, res) => {
    const chunks = []
    req.on('data', (chunk) => chunks.push(chunk))
    req.on('end', () => {
      received = JSON.parse(Buffer.concat(chunks).toString('utf8'))
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.end(upstreamSse ?? completeAnthropicSse())
    })
  })
  await new Promise((resolve, reject) => {
    kernel.once('error', reject)
    kernel.listen(socketPath, resolve)
  })
  const response = Object.assign(new EventEmitter(), {
    headersSent: false,
    stream: '',
    write(chunk) {
      this.stream += chunk
    },
    end() {},
  })
  const picks = []
  const finished = []
  const handler = createHandleProtocol({
    json: (_res, status, payload) => {
      response.status = status
      response.statusCode = status
      response.body = payload
      return payload
    },
    writeSSEHeaders(res) {
      res.headersSent = true
    },
    claudeTranslation,
    readBody: async () => body || { model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hello' }] },
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000 },
      paths: { data: root },
    },
    requestLog: {
      start: () => ({ request_id: 'api-body-policy-test' }),
      finish: (_ctx, extra) => finished.push(extra),
    },
    stickyRouter: {},
    accountQuota: {},
    apiKeyStore: { acquire: () => ({ ok: true }), release() {} },
    schedulerRuntime: createMockSchedulerRuntime(),
    apiScheduler: makeMockApiScheduler((...args) => {
      picks.push(args)
      const chosen = pick ? pick(picks.length) : endpoint
      return {
        ok: true,
        endpoint: {
          id: 'ep-test',
          kind: 'claude',
          protocol: 'anthropic',
          base_url: 'https://upstream.invalid',
          ...chosen,
        },
        upstream_model: 'claude-haiku-4-5',
        key: { id: 'key-test', api_key: 'secret' },
      }
    }),
    apiEndpointStore: {},
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfigPath: routingFile,
    routingConfig: { compatibility, failover: {} },
    groupsRepo: { rateMultiplier: () => 1 },
  })
  const req = {
    method: 'POST',
    url: '/v1/messages',
    headers: { authorization: 'Bearer sk-vm-api', 'user-agent': 'test-client', ...reqHeaders },
    apiKeyKind: 'managed',
    apiKeyRecord: { category: 'api' },
    once() {},
    off() {},
  }
  try {
    await handler.handleProtocol(req, response, protocol, '/v1/messages')
    response.emit('finish')
    return { received, response, outbound: received ? JSON.parse(received.body) : null, picks, finished }
  } finally {
    await new Promise((resolve) => kernel.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
}

const CALLER_SYSTEM = 'CALLER_OWN_SYSTEM_MARKER'
const callerBody = () => ({
  model: 'claude-haiku-4-5',
  messages: [{ role: 'user', content: 'hello' }],
  system: CALLER_SYSTEM,
})

test('an endpoint on body_policy=caller forwards the caller body instead of the persona (#1321)', async () => {
  const { response, outbound } = await apiBackendHop({
    endpoint: { body_policy: 'caller' },
    body: callerBody(),
  })
  assert.equal(response.status, 200)
  assert.ok(outbound)
  const wire = JSON.stringify(outbound)
  assert.ok(wire.includes(CALLER_SYSTEM), 'the caller system must survive untouched')
  assert.equal(wire.includes(CRS_OFFICIAL_CLI_SYSTEM), false, 'no injected CLI identity')
  assert.equal(wire.includes(DEFAULT_AGENT_STANDING), false, 'no injected agent standing')
  assert.equal(wire.includes(OFFICIAL_303_HARNESS), false, 'no injected harness')
  assert.equal(wire.includes('x-anthropic-billing-header'), false, 'no injected billing block')
})

test('an endpoint without body_policy still applies the configured persona (#1321)', async () => {
  // Explicit: an absent policy is the historical path, not an accidental opt-in.
  const { response, outbound } = await apiBackendHop({ endpoint: {}, body: callerBody() })
  assert.equal(response.status, 200)
  const wire = JSON.stringify(outbound)
  assert.ok(wire.includes(CRS_OFFICIAL_CLI_SYSTEM), 'the persona identity is still injected')
  assert.ok(wire.includes('x-anthropic-billing-header'), 'the billing block is still injected')
})

test('a caller cannot turn on body_policy through headers or body (#1321)', async () => {
  const { outbound } = await apiBackendHop({
    endpoint: {},
    body: { ...callerBody(), body_policy: 'caller' },
    reqHeaders: { 'x-kin-body-policy': 'caller', 'anthropic-beta': 'body-policy=caller' },
  })
  const wire = JSON.stringify(outbound)
  assert.ok(wire.includes(CRS_OFFICIAL_CLI_SYSTEM), 'caller input must not opt the endpoint in')
  assert.ok(wire.includes('x-anthropic-billing-header'))
})

test('official_full keeps a third-party CC 2.1.337 role=system turn except its # Environment section', async () => {
  // Real 2.1.337 shape: hook context, language, date and tool notes share one block with # Environment.
  const turn = [
    'SessionStart hook additional context: HOOKCTX-4242',
    '# Environment\nYou have been invoked in the following environment: \n - Primary working directory: /tmp/kcs-caller-cwd\n - Platform: linux\n - Shell: bash',
    'You are powered by the model named Haiku 5.5. The exact model ID is claude-haiku-5-5.',
    '# Language\nAlways respond in Chinese.',
    '<total_tokens>15000000 tokens left</total_tokens>',
    'UserPromptSubmit hook additional context: UPSCTX-5353',
    "Today's date is 2026-12-12.",
    '# Advisor Tool\n\nYou have access to an `advisor` tool.',
  ].join('\n\n')
  const { response, outbound } = await apiBackendHop({
    body: {
      model: 'claude-haiku-4-5',
      messages: [
        { role: 'user', content: [{ type: 'text', text: 'ok?' }] },
        { role: 'system', content: [{ type: 'text', text: turn }], output_config: { effort: 'medium' } },
      ],
    },
  })
  assert.equal(response.status, 200)
  const shape = JSON.stringify(outbound.messages)
  assert.equal(
    outbound.messages.some((m) => m.role === 'system'),
    false,
    shape,
  )
  const userText = JSON.stringify(outbound.messages.filter((m) => m.role === 'user'))
  for (const kept of ['HOOKCTX-4242', 'UPSCTX-5353', '# Language', "Today's date is 2026-12-12.", '# Advisor Tool']) {
    assert.ok(userText.includes(kept), `${kept} must reach the user turn: ${shape}`)
  }
  assert.equal(JSON.stringify(outbound).includes('/tmp/kcs-caller-cwd'), false, 'caller # Environment is dropped')
})

test('OAuth cli-hop applies the resolved Protocol custom persona template', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-slot-persona-'))
  const routingFile = path.join(root, 'routing.json')
  const compatibility = {
    persona_preset: 'custom',
    persona_inject: 'rewrite',
    // e358143c: {{timezone}} renders only when the per-preset timezone switch is on.
    persona_timezone_presets: { custom: true },
    persona_templates: {
      custom: [{ id: 'custom', type: 'text', text: 'CUSTOM_PERSONA {{timezone}}' }],
    },
  }
  fs.writeFileSync(routingFile, JSON.stringify({ compatibility }))
  const vm = { id: 'vm-01', claude: { mode: 'oauth' } }
  const selected = {
    vmId: vm.id,
    accountId: 'account-1',
    vm,
    exec: {
      vmId: vm.id,
      vm,
      homeDir: path.join(root, 'home'),
      oauth: { account_uuid: 'account-1' },
      timezone: 'UTC',
      locale: 'en_US.UTF-8',
    },
  }
  let prepared = null
  const response = fakeResponse()
  const stats = { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 }
  const handler = createHandleProtocol({
    json: (_res, status, body) => {
      response.status = status
      response.body = body
      return body
    },
    writeSSEHeaders() {},
    readBody: async () => ({ model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hello' }] }),
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000, stream_idle_timeout_ms: 2000 },
      paths: { data: root, project: root },
    },
    requestLog: { start: () => ({ request_id: 'slot-persona-test' }), finish() {} },
    stickyRouter: { extractPoolKey: () => null, collectPoolKeys: () => [] },
    accountQuota: {},
    apiKeyStore: {},
    apiScheduler: {},
    apiEndpointStore: {},
    stats,
    routingConfigPath: routingFile,
    routingConfig: { compatibility, failover: {} },
    failoverRunner: {
      async run(opts) {
        prepared = await opts.applyAttempt(opts.canonicalBody, selected)
        return {
          ok: false,
          status: 503,
          body: { error: { type: 'server_error', code: 'upstream_error', message: 'test stop' } },
          headers: {},
        }
      },
    },
    groupsRepo: { rateMultiplier: () => 1 },
  })
  const req = {
    method: 'POST',
    url: '/v1/messages',
    headers: { authorization: 'Bearer master', 'user-agent': 'Go-http-client/2.0' },
    apiKeyKind: 'master',
    once() {},
    off() {},
  }

  try {
    await handler.handleProtocol(req, response, 'anthropic.messages', '/v1/messages')
    assert.equal(response.status, 429)
    assert.equal(response.body.error.message, '负载过高稍后重试')
    assert.ok(prepared?.body)
    // The rendered custom prompt plus billing survives without a second
    // official-system rebuild inserting an extra identity block.
    assert.equal(prepared.body.system.length, 2)
    assert.ok(prepared.body.system.some((block) => String(block.text || '').includes('CUSTOM_PERSONA UTC')))
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('logs the session id actually sent upstream, not the caller one', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-outbound-session-'))
  const routingFile = path.join(root, 'routing.json')
  fs.writeFileSync(routingFile, JSON.stringify({ compatibility: {} }))
  const vm = { id: 'vm-01', claude: { mode: 'oauth' } }
  const selected = {
    vmId: vm.id,
    accountId: 'account-1',
    vm,
    exec: { vmId: vm.id, vm, homeDir: path.join(root, 'home'), oauth: { account_uuid: 'account-1' } },
  }
  let prepared = null
  let logged = null
  const response = { ...fakeResponse(), on: (event, fn) => event === 'finish' && (response.finish = fn) }
  const handler = createHandleProtocol({
    json: (_res, status, body) => {
      response.status = status
      return body
    },
    writeSSEHeaders() {},
    readBody: async () => ({
      model: 'claude-haiku-4-5',
      messages: [{ role: 'user', content: 'hello' }],
      metadata: { user_id: JSON.stringify({ device_id: 'caller-dev', session_id: 'caller-sess' }) },
    }),
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000, stream_idle_timeout_ms: 2000 },
      paths: { data: root, project: root },
    },
    requestLog: {
      start: () => ({ request_id: 'outbound-session-test', mode: 'normal' }),
      finish: (_ctx, extra) => {
        logged = extra
      },
    },
    stickyRouter: { extractPoolKey: () => null, collectPoolKeys: () => [] },
    accountQuota: {},
    apiKeyStore: {},
    apiScheduler: {},
    apiEndpointStore: {},
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfigPath: routingFile,
    routingConfig: { compatibility: {}, failover: {} },
    failoverRunner: {
      async run(opts) {
        prepared = await opts.applyAttempt(opts.canonicalBody, selected)
        return { ok: false, status: 503, body: { error: { type: 'server_error', code: 'x', message: 'stop' } } }
      },
    },
    groupsRepo: { rateMultiplier: () => 1 },
  })
  const req = {
    method: 'POST',
    url: '/v1/messages',
    headers: { authorization: 'Bearer master', 'user-agent': 'claude-cli/2.1.241 (external, cli)' },
    apiKeyKind: 'master',
    once() {},
    off() {},
  }
  try {
    await handler.handleProtocol(req, response, 'anthropic.messages', '/v1/messages')
    response.finish?.()
    const sent = sessionIdFromOutboundBody(prepared.body) || prepared.meta.sessionId
    assert.ok(sent)
    assert.equal(logged.session_id, 'caller-sess')
    assert.equal(logged.outbound_session_id, sent)
    assert.notEqual(logged.outbound_session_id, 'caller-sess')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

for (const previousVm of [null, 'vm-01']) {
  test(`queued OAuth turns reuse the outbound session ${previousVm ? 'after a VM move' : 'on first bind'}`, async (t) => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-queued-session-'))
    const routingFile = path.join(root, 'routing.json')
    fs.writeFileSync(routingFile, JSON.stringify({ compatibility: {} }))
    const sticky = new StickyRouter({ dataDir: path.join(root, 'data'), config: { sticky: { enabled: true } } })
    const key = sticky.canonicalSessionKey('queued-caller')
    if (previousVm) {
      sticky.bind(key, { accountId: 'account-1', vmId: previousVm, sessionId: 'previous-outbound' })
    }
    const vm = { id: 'vm-02', claude: { mode: 'oauth' } }
    const selected = {
      ok: true,
      vmId: vm.id,
      accountId: 'account-1',
      vm,
      exec: { vmId: vm.id, vm, homeDir: path.join(root, 'home'), oauth: { account_uuid: 'account-1' } },
    }
    const scheduler = { selectAndReserve: async () => selected, markSuccess() {} }
    const runner = new FailoverRunner({
      scheduler,
      schedulerRuntime: createFailoverMockSchedulerRuntime({ scheduler }),
      stickyRouter: sticky,
    })
    let releaseFirst
    let enteredFirst
    let enteredSecond
    const firstGate = new Promise((resolve) => {
      releaseFirst = resolve
    })
    const firstReady = new Promise((resolve) => {
      enteredFirst = resolve
    })
    const secondReady = new Promise((resolve) => {
      enteredSecond = resolve
    })
    t.after(() => {
      releaseFirst()
      sticky.db.close()
      fs.rmSync(root, { recursive: true, force: true })
    })
    const sent = []
    const logged = []
    let runs = 0
    let requests = 0
    const handler = createHandleProtocol({
      json: (res, status, body) => {
        res.status = status
        return body
      },
      writeSSEHeaders() {},
      readBody: async () => ({
        model: 'claude-haiku-4-5',
        stream: false,
        max_tokens: 32,
        messages: [
          { role: 'user', content: 'Continue this diagnostic conversation with the same device and session.' },
        ],
        metadata: { user_id: JSON.stringify({ device_id: 'queued-device', session_id: 'queued-caller' }) },
      }),
      requireAuth: () => true,
      cfg: {
        rewrite: { enabled: false },
        intercept: { rules: [] },
        distill: { enabled: false },
        limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000, stream_idle_timeout_ms: 2000 },
        paths: { data: path.join(root, 'data'), project: root },
      },
      requestLog: {
        start: () => ({ request_id: `queued-${++requests}`, mode: 'normal', t0: Date.now() }),
        finish: (_ctx, extra) => logged.push(extra.outbound_session_id),
      },
      stickyRouter: sticky,
      accountQuota: {},
      apiKeyStore: {},
      apiScheduler: {},
      apiEndpointStore: {},
      stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
      routingConfigPath: routingFile,
      routingConfig: { compatibility: {}, failover: {} },
      groupsRepo: { rateMultiplier: () => 1 },
      failoverRunner: {
        async run(opts) {
          const index = ++runs
          if (index === 2) enteredSecond()
          return runner.run({
            ...opts,
            applyAttempt: async (body, candidate, extra) => {
              if (index === 1) {
                enteredFirst()
                await firstGate
              }
              return opts.applyAttempt(body, candidate, { ...extra, attemptStartedAt: index * 1000 })
            },
            callAttempt: async ({ body }) => {
              sent.push(sessionIdFromOutboundBody(body))
              return {
                ok: true,
                status: 200,
                terminalState: 'verified',
                body: {
                  type: 'message',
                  role: 'assistant',
                  content: [{ type: 'text', text: 'continued' }],
                  stop_reason: 'end_turn',
                },
              }
            },
          })
        },
      },
    })
    async function invoke() {
      const res = {
        ...fakeResponse(),
        on: (event, fn) => {
          if (event === 'finish') res.finish = fn
        },
      }
      const req = {
        method: 'POST',
        url: '/v1/messages',
        headers: { authorization: 'Bearer master', 'user-agent': 'claude-cli/2.1.293 (external, cli)' },
        apiKeyKind: 'master',
        once() {},
        off() {},
      }
      await handler.handleProtocol(req, res, 'anthropic.messages', '/v1/messages')
      res.finish?.()
      assert.equal(res.status, 200)
    }
    const first = invoke()
    await firstReady
    const second = invoke()
    await secondReady
    releaseFirst()
    await Promise.all([first, second])
    await invoke()
    assert.notEqual(sent[0], 'queued-caller')
    assert.notEqual(sent[0], 'previous-outbound')
    assert.deepEqual(sent, [sent[0], sent[0], sent[0]])
    assert.deepEqual(logged, [sent[0], sent[0], sent[0]])
    if (!previousVm) assert.equal(sticky.resolve(key), null)
  })
}

async function runManagedKeyHop(root, result) {
  const routingFile = path.join(root, 'routing.json')
  fs.writeFileSync(routingFile, JSON.stringify({ compatibility: {} }))
  const vm = { id: 'vm-01', claude: { mode: 'oauth' } }
  const selected = {
    vmId: vm.id,
    accountId: 'account-1',
    vm,
    exec: { vmId: vm.id, vm, homeDir: path.join(root, 'home'), oauth: { account_uuid: 'account-1' } },
  }
  const charges = []
  const logged = []
  const response = { ...fakeResponse(), on: (event, fn) => event === 'finish' && (response.finish = fn) }
  const handler = createHandleProtocol({
    json: (_res, status, body) => {
      response.status = status
      return body
    },
    writeSSEHeaders() {},
    readBody: async () => ({ model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hello' }] }),
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000, stream_idle_timeout_ms: 2000 },
      paths: { data: root, project: root },
    },
    requestLog: { start: () => ({ request_id: 'key-billing', mode: 'normal' }), finish: (_c, row) => logged.push(row) },
    stickyRouter: { extractPoolKey: () => null, collectPoolKeys: () => [] },
    accountQuota: { ingestHeaders() {} },
    apiKeyStore: {
      acquire: () => ({ ok: true }),
      release() {},
      recordUsage: (key, usage, opts) => charges.push({ key, usage, opts }),
    },
    apiScheduler: {},
    apiEndpointStore: {},
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfigPath: routingFile,
    routingConfig: { compatibility: {}, failover: {} },
    failoverRunner: {
      async run(opts) {
        await opts.applyAttempt(opts.canonicalBody, selected)
        return result
      },
    },
    groupsRepo: { rateMultiplier: () => 2 },
  })
  const req = {
    method: 'POST',
    url: '/v1/messages',
    headers: { authorization: 'Bearer sk-vm-x', 'user-agent': 'claude-cli/2.1.241 (external, cli)' },
    apiKeyKind: 'managed',
    apiKeyRecord: { id: 'key-1', group_id: 1 },
    once() {},
    off() {},
  }
  await handler.handleProtocol(req, response, 'anthropic.messages', '/v1/messages')
  response.finish?.()
  return { charges, logged }
}

test('a managed key is charged exactly once for a hop billed inline', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-key-inline-'))
  try {
    const usage = { input_tokens: 1000, output_tokens: 200, cache_read_input_tokens: 5000 }
    const { charges, logged } = await runManagedKeyHop(root, {
      ok: false,
      status: 503,
      accountId: 'account-1',
      usage,
      body: { error: { type: 'server_error', code: 'x', message: 'stop' } },
    })
    assert.equal(charges.length, 1)
    assert.equal(charges[0].opts.rateMultiplier, 2)
    assert.equal(charges[0].opts.officialCost, logged[0].total_cost)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('native mixed TTL usage is billed from upstream buckets rather than the panel default', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-key-mixed-cache-'))
  try {
    const usage = {
      input_tokens: 1000,
      output_tokens: 200,
      cache_creation_input_tokens: 400,
      cache_creation: { ephemeral_5m_input_tokens: 100, ephemeral_1h_input_tokens: 300 },
    }
    const { charges, logged } = await runManagedKeyHop(root, {
      ok: false,
      status: 503,
      accountId: 'account-1',
      usage,
      body: { error: { type: 'server_error', code: 'x', message: 'stop' } },
    })
    assert.deepEqual(logged[0].usage.cache_creation, usage.cache_creation)
    assert.deepEqual(charges[0].usage.cache_creation, usage.cache_creation)
    // Haiku 4.5 writes: 100 × $1.25/M + 300 × $2/M, not 400 × $2/M.
    assert.ok(Math.abs(logged[0].cache_creation_cost - 0.000725) < 1e-12)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('OpenAI chat carrying claude-opus-4-8 uses the Claude pool', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-opus-platform-'))
  const routingFile = path.join(root, 'routing.json')
  fs.writeFileSync(routingFile, JSON.stringify({ compatibility: { persona_preset: 'zero' } }))
  let poolCalls = 0
  let requestedModel = null
  const response = fakeResponse()
  const handler = createHandleProtocol({
    json: (_res, status, body) => {
      response.status = status
      response.body = body
      return body
    },
    writeSSEHeaders() {},
    readBody: async () => ({
      model: 'claude-opus-4-8',
      stream: false,
      max_tokens: 64,
      messages: [{ role: 'user', content: 'hello' }],
    }),
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000, stream_idle_timeout_ms: 2000 },
      paths: { data: root, project: root },
    },
    requestLog: { start: () => ({ request_id: 'opus-platform-test' }), finish() {} },
    stickyRouter: { extractPoolKey: () => 'opus-session', collectPoolKeys: () => ['opus-session'] },
    accountQuota: {},
    apiKeyStore: {},
    apiScheduler: {},
    apiEndpointStore: {},
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfigPath: routingFile,
    routingConfig: { compatibility: { persona_preset: 'zero' }, failover: {} },
    failoverRunner: {
      async run(opts) {
        poolCalls += 1
        requestedModel = opts.model
        return {
          ok: false,
          status: 503,
          body: { error: { type: 'server_error', code: 'pool_probe', message: 'Claude pool selected' } },
          headers: {},
        }
      },
    },
    groupsRepo: { rateMultiplier: () => 1 },
  })
  const req = {
    method: 'POST',
    url: '/v1/chat/completions',
    headers: { authorization: 'Bearer master', 'user-agent': 'OpenAI/Node' },
    apiKeyKind: 'master',
    once() {},
    off() {},
  }

  try {
    await handler.handleProtocol(req, response, 'openai.chat', '/v1/chat/completions')
    assert.equal(poolCalls, 1)
    assert.equal(requestedModel, 'claude-opus-4-8')
    assert.equal(response.status, 429)
    assert.equal(response.body.error.code, 'pool_probe')
    assert.equal(response.body.error.message, '负载过高稍后重试')
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

function companionHaikuBody(sessionId, deviceId = 'device-probe') {
  return {
    model: 'claude-haiku-4-5',
    stream: false,
    max_tokens: 64,
    tools: [],
    system: [
      { type: 'text', text: 'x-anthropic-billing-header: cc_version=2.1.280.e2f; cch=test' },
      { type: 'text', text: "You are Claude Code, Anthropic's official CLI for Claude." },
    ],
    messages: [
      {
        role: 'user',
        content: [{ type: 'text', text: 'Compress into one routing hint of at most 12 words: WHEN to use; WHEN NOT' }],
      },
    ],
    metadata: { user_id: JSON.stringify({ device_id: deviceId, session_id: sessionId }) },
  }
}

function protocolHarness({ body, stickyRouter, failoverRunner, apiKeyRecord = null, headers = {} }) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-protocol-seat-'))
  const routingFile = path.join(root, 'routing.json')
  fs.writeFileSync(routingFile, JSON.stringify({ compatibility: { persona_preset: 'zero' } }))
  const response = fakeResponse()
  const stats = { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 }
  const apiKeyCalls = { acquire: 0, release: 0 }
  const authCalls = { count: 0 }
  const handler = createHandleProtocol({
    json: (_res, status, payload) => {
      response.status = status
      response.body = payload
      return payload
    },
    writeSSEHeaders() {},
    readBody: async () => body,
    requireAuth: () => {
      authCalls.count += 1
      return true
    },
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000, stream_idle_timeout_ms: 2000 },
      paths: { data: root, project: root },
    },
    requestLog: { start: () => ({ request_id: 'seat-probe-test' }), finish() {} },
    stickyRouter,
    accountQuota: {},
    apiKeyStore: {
      acquire: () => {
        apiKeyCalls.acquire += 1
        return { ok: true }
      },
      release: () => {
        apiKeyCalls.release += 1
      },
    },
    apiScheduler: {},
    apiEndpointStore: {},
    stats,
    routingConfigPath: routingFile,
    routingConfig: { compatibility: { persona_preset: 'zero' }, failover: {} },
    failoverRunner,
    groupsRepo: { rateMultiplier: () => 1 },
  })
  const req = {
    method: 'POST',
    url: '/v1/messages',
    headers: { authorization: 'Bearer test', 'user-agent': 'Go-http-client/2.0', ...headers },
    apiKeyKind: apiKeyRecord ? 'managed' : 'master',
    apiKeyRecord,
    once() {},
    off() {},
  }
  return { root, handler, req, response, stats, apiKeyCalls, authCalls }
}

test('companion Haiku probe clears session sticky and skips session seat', async () => {
  let runOpts = null
  const stickyCalls = { extract: 0, collect: 0, device: 0 }
  const stickyRouter = {
    extractPoolKey: () => {
      stickyCalls.extract += 1
      return 'session-key'
    },
    collectPoolKeys: () => {
      stickyCalls.collect += 1
      return ['session-key']
    },
    canonicalDeviceKey: (deviceId) => {
      stickyCalls.device += 1
      return `dev2:${deviceId}`
    },
  }
  const harness = protocolHarness({
    body: companionHaikuBody('probe-session', 'probe-device'),
    stickyRouter,
    apiKeyRecord: { id: 'managed-key-1', group_id: 1 },
    failoverRunner: {
      async run(opts) {
        runOpts = opts
        return {
          ok: false,
          status: 503,
          body: { error: { type: 'server_error', code: 'probe_stop', message: 'stop' } },
          headers: {},
        }
      },
    },
  })
  try {
    await harness.handler.handleProtocol(harness.req, harness.response, 'anthropic.messages', '/v1/messages')
    assert.equal(harness.authCalls.count, 1)
    assert.equal(harness.apiKeyCalls.acquire, 1)
    assert.equal(harness.apiKeyCalls.release, 1)
    assert.equal(stickyCalls.extract, 1)
    assert.equal(stickyCalls.collect, 1)
    assert.equal(stickyCalls.device, 1)
    assert.equal(runOpts.stickyKey, null)
    assert.deepEqual(runOpts.stickyKeys, [])
    assert.equal(runOpts.skipSessionSeat, true)
    assert.equal(runOpts.stickyDeviceId, 'probe-device')
    assert.equal(runOpts.deviceKey, 'dev2:probe-device')
    assert.equal(harness.response.status, 429)
    assert.equal(harness.response.body.error.message, '负载过高稍后重试')
  } finally {
    fs.rmSync(harness.root, { recursive: true, force: true })
  }
})

test('ordinary Haiku with tools keeps session sticky and session seat', async () => {
  let runOpts = null
  const body = {
    ...companionHaikuBody('normal-session', 'normal-device'),
    tools: [{ name: 'Read', input_schema: { type: 'object', properties: {} } }],
  }
  const harness = protocolHarness({
    body,
    stickyRouter: {
      extractPoolKey: () => 'normal-sticky',
      collectPoolKeys: () => ['normal-sticky'],
      canonicalDeviceKey: (deviceId) => `dev2:${deviceId}`,
    },
    failoverRunner: {
      async run(opts) {
        runOpts = opts
        return {
          ok: false,
          status: 503,
          body: { error: { type: 'server_error', code: 'normal_stop', message: 'stop' } },
          headers: {},
        }
      },
    },
  })
  try {
    await harness.handler.handleProtocol(harness.req, harness.response, 'anthropic.messages', '/v1/messages')
    assert.equal(runOpts.stickyKey, 'normal-sticky')
    assert.deepEqual(runOpts.stickyKeys, ['normal-sticky'])
    assert.equal(runOpts.skipSessionSeat, false)
    assert.equal(runOpts.deviceKey, 'dev2:normal-device')
  } finally {
    fs.rmSync(harness.root, { recursive: true, force: true })
  }
})

async function captureRunOpts({ body, stickyRouter, apiKeyRecord, headers }) {
  let runOpts = null
  const harness = protocolHarness({
    body,
    stickyRouter,
    apiKeyRecord,
    headers,
    failoverRunner: {
      async run(opts) {
        runOpts = opts
        return {
          ok: false,
          status: 503,
          body: { error: { type: 'server_error', code: 'identity_stop', message: 'stop' } },
          headers: {},
        }
      },
    },
  })
  try {
    await harness.handler.handleProtocol(harness.req, harness.response, 'anthropic.messages', '/v1/messages')
  } finally {
    fs.rmSync(harness.root, { recursive: true, force: true })
  }
  return runOpts
}

function sessionBody(userId, extra = {}) {
  return {
    model: 'claude-sonnet-4-5',
    stream: false,
    max_tokens: 64,
    messages: [{ role: 'user', content: 'hello' }],
    metadata: { user_id: typeof userId === 'string' ? userId : JSON.stringify(userId) },
    ...extra,
  }
}

function realStickyRouter() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-identity-sticky-'))
  return { dir, router: new StickyRouter({ dataDir: dir, config: { sticky: { enabled: true, ttl_seconds: 600 } } }) }
}

test('inbound session and device keys match across API keys at the protocol entry', async () => {
  const { dir, router } = realStickyRouter()
  try {
    const body = sessionBody({ device_id: 'dev-cross', account_uuid: 'acct-a', session_id: 'sess-cross' })
    const a = await captureRunOpts({ body, stickyRouter: router, apiKeyRecord: { id: 'key-a', group_id: 1 } })
    const b = await captureRunOpts({
      body: sessionBody({ device_id: 'dev-cross', account_uuid: 'acct-b', session_id: 'sess-cross' }),
      stickyRouter: router,
      apiKeyRecord: { id: 'key-b', group_id: 1 },
    })
    assert.equal(a.stickyKey, 'sess:sess-cross')
    assert.equal(b.stickyKey, a.stickyKey)
    assert.deepEqual(b.stickyKeys, [a.stickyKey])
    assert.equal(a.deviceKey, 'dev2:dev-cross')
    assert.equal(b.deviceKey, a.deviceKey)
    for (const opts of [a, b]) {
      for (const key of [opts.stickyKey, ...opts.stickyKeys, opts.deviceKey, opts.familyKey]) {
        assert.doesNotMatch(String(key), /key-a|key-b|^k|:k/)
      }
    }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('the protocol entry seats each client session, even on the same device', async () => {
  const { dir, router } = realStickyRouter()
  try {
    const turn = {
      messages: [{ role: 'user', content: 'please refactor the scheduler module and explain every single change' }],
    }
    const a = await captureRunOpts({
      body: sessionBody({ device_id: 'dev-seat', session_id: 'sess-seat' }, turn),
      stickyRouter: router,
      apiKeyRecord: { id: 'key-a', group_id: 1 },
    })
    const b = await captureRunOpts({
      body: sessionBody({ device_id: 'dev-seat', session_id: 'sess-other' }, turn),
      stickyRouter: router,
      apiKeyRecord: { id: 'key-b', group_id: 1 },
    })
    assert.equal(a.skipSessionSeat, false)
    assert.equal(a.seatKey, 'seat:sess:sess-seat')
    assert.equal(b.seatKey, 'seat:sess:sess-other')
    assert.notEqual(b.seatKey, a.seatKey)
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('shared API key keeps different devices apart at the protocol entry', async () => {
  const { dir, router } = realStickyRouter()
  try {
    const apiKeyRecord = { id: 'shared-key', group_id: 1 }
    const a = await captureRunOpts({
      body: sessionBody({ device_id: 'dev-one', session_id: 'sess-one' }),
      stickyRouter: router,
      apiKeyRecord,
    })
    const b = await captureRunOpts({
      body: sessionBody({ device_id: 'dev-two', session_id: 'sess-two' }),
      stickyRouter: router,
      apiKeyRecord,
    })
    assert.notEqual(a.stickyKey, b.stickyKey)
    assert.notEqual(a.deviceKey, b.deviceKey)
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('explicit body device_id is the fallback when metadata has no device', async () => {
  const { dir, router } = realStickyRouter()
  try {
    const opts = await captureRunOpts({
      body: sessionBody({ session_id: 'sess-fallback' }, { device_id: 'dev-explicit' }),
      stickyRouter: router,
      apiKeyRecord: { id: 'key-fallback', group_id: 1 },
    })
    assert.equal(opts.stickyKey, 'sess:sess-fallback')
    assert.equal(opts.stickyDeviceId, 'dev-explicit')
    assert.equal(opts.deviceKey, 'dev2:dev-explicit')
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('trusted session id derives canonical key across API keys without mutating legacy StickyRouter', async () => {
  const { dir, router } = realStickyRouter()
  try {
    const apiKeyRecord = { id: 'key-old', group_id: 1 }
    const legacyKey = 'p:anthropic:kkey-old:sess-legacy'
    router.bind(legacyKey, { accountId: 'acc-legacy', vmId: 'vm-legacy', sessionId: 'out-legacy', slotIndex: 1 })
    const opts = await captureRunOpts({
      body: sessionBody({ device_id: 'dev-legacy', session_id: 'sess-legacy' }),
      stickyRouter: router,
      apiKeyRecord,
    })
    assert.equal(opts.stickyKey, 'sess:sess-legacy')
    assert.deepEqual(opts.stickyKeys, ['sess:sess-legacy'])
    assert.equal(router.resolve('sess:sess-legacy'), null)
    assert.equal(router.resolve(legacyKey).vmId, 'vm-legacy')

    // A different API key reaches the same canonical session key without JS sticky migration.
    const other = await captureRunOpts({
      body: sessionBody({ device_id: 'dev-legacy', session_id: 'sess-legacy' }),
      stickyRouter: router,
      apiKeyRecord: { id: 'key-new', group_id: 1 },
    })
    assert.equal(other.stickyKey, 'sess:sess-legacy')
    assert.deepEqual(other.stickyKeys, ['sess:sess-legacy'])
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('parent and child family key is shared canonically across API keys with Rust owning affinity', async () => {
  const { dir, router } = realStickyRouter()
  try {
    const parent = await captureRunOpts({
      body: sessionBody({ device_id: 'dev-fam', session_id: 'parent-sess' }),
      stickyRouter: router,
      apiKeyRecord: { id: 'key-p', group_id: 1 },
    })
    const child = await captureRunOpts({
      body: sessionBody({ device_id: 'dev-fam', session_id: 'child-sess', parent_session_id: 'parent-sess' }),
      stickyRouter: router,
      apiKeyRecord: { id: 'key-c', group_id: 1 },
    })
    assert.equal(parent.familyKey, 'family2:parent-sess')
    assert.equal(child.familyKey, parent.familyKey)
    assert.equal(parent.familyVmId, null)
    assert.equal(child.familyVmId, null)
    assert.notEqual(child.stickyKey, parent.stickyKey)
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('Claude Code sub-agent hops run as child sessions of the main session', async () => {
  const { dir, router } = realStickyRouter()
  try {
    const apiKeyRecord = { id: 'key-cc', group_id: 1 }
    const body = sessionBody({ device_id: 'dev-cc', session_id: 'main-sess' })
    const main = await captureRunOpts({ body, stickyRouter: router, apiKeyRecord })
    const agentHop = (agentId, parentAgentId) =>
      captureRunOpts({
        body,
        stickyRouter: router,
        apiKeyRecord,
        headers: {
          'x-claude-code-session-id': 'main-sess',
          'x-claude-code-agent-id': agentId,
          ...(parentAgentId ? { 'x-claude-code-parent-agent-id': parentAgentId } : {}),
        },
      })
    const a = await agentHop('agent-a')
    const aAgain = await agentHop('agent-a')
    const b = await agentHop('agent-b')
    const nested = await agentHop('agent-c', 'agent-a')

    assert.equal(main.stickyKey, 'sess:main-sess')
    // A one-shot short turn ('hello') holds no seat even with a device id.
    assert.equal(main.skipSessionSeat, true)
    assert.equal(main.seatKey, null)
    // Each agent queues on its own session, never behind the main one.
    const keys = [main.stickyKey, a.stickyKey, b.stickyKey, nested.stickyKey]
    assert.equal(new Set(keys).size, keys.length)
    assert.equal(aAgain.stickyKey, a.stickyKey)
    assert.deepEqual(a.stickyKeys, [a.stickyKey])
    for (const child of [a, b, nested]) {
      assert.match(child.stickyKey, /^sess:[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/)
      assert.equal(child.familyKey, 'family2:main-sess')
      assert.equal(child.familyVmId, null)
      assert.equal(child.deviceKey, main.deviceKey)
    }
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('request without trusted session id keeps the legacy scoped sticky key', async () => {
  const { dir, router } = realStickyRouter()
  try {
    const body = {
      model: 'claude-sonnet-4-5',
      stream: false,
      max_tokens: 64,
      messages: [{ role: 'user', content: 'no identity here' }],
    }
    const opts = await captureRunOpts({ body, stickyRouter: router, apiKeyRecord: { id: 'key-anon', group_id: 1 } })
    assert.match(String(opts.stickyKey), /^p:anthropic:kkey-anon:ch:/)
    assert.equal(opts.deviceKey, null)
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('one-shot test call skips the session seat but keeps its sticky key', async () => {
  const { dir, router } = realStickyRouter()
  try {
    const probe = await captureRunOpts({
      body: sessionBody({ device_id: 'dev-probe', session_id: 'sess-probe' }, { max_tokens: 1024 }),
      stickyRouter: router,
    })
    assert.equal(probe.skipSessionSeat, true)
    assert.equal(probe.stickyKey, 'sess:sess-probe')
    const turn = await captureRunOpts({
      body: sessionBody(
        { device_id: 'dev-probe', session_id: 'sess-probe' },
        {
          messages: [
            { role: 'user', content: 'hello' },
            { role: 'assistant', content: 'hi' },
            { role: 'user', content: 'go on' },
          ],
        },
      ),
      stickyRouter: router,
    })
    assert.equal(turn.skipSessionSeat, false)
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('session side-call skips the session seat only mid-conversation; first turns keep it', async () => {
  const { dir, router } = realStickyRouter()
  const ccSystem = [
    { type: 'text', text: 'x-anthropic-billing-header: cc_version=2.1.325.4eb; cc_entrypoint=cli' },
    { type: 'text', text: "You are Claude Code, Anthropic's official CLI for Claude." },
  ]
  const sideBody = (session) =>
    sessionBody(
      { device_id: 'dev-side', session_id: session },
      {
        max_tokens: 64,
        system: ccSystem,
        // Text sits between the one-shot probe cap (64) and the side-call cap
        // (200) so ONLY the new isSessionSideCall branch matches it.
        messages: [{ role: 'user', content: 'Generate a concise but descriptive title for the current work session' }],
      },
    )
  try {
    // Accepted boundary (review finding): a CC first turn matches the side-call
    // shape and goes seatless too. The cost is bounded — turn 2 re-establishes
    // the pin on commit, so only the hop-1 cache continuation is lost. The cap
    // (120) keeps real opening prompts above the threshold.
    const first = await captureRunOpts({ body: sideBody('sess-fresh'), stickyRouter: router })
    assert.equal(first.skipSessionSeat, true)
    // A real follow-up turn carries the tool_result of the previous turn and
    // must never be misjudged as a side-call.
    const turn = await captureRunOpts({
      body: sessionBody(
        { device_id: 'dev-side', session_id: 'pinned' },
        {
          system: ccSystem,
          messages: [
            { role: 'user', content: 'run it' },
            {
              role: 'user',
              content: [{ type: 'tool_result', tool_use_id: 't1', content: 'ok' }],
            },
          ],
        },
      ),
      stickyRouter: router,
    })
    assert.equal(turn.skipSessionSeat, false)
    // A plain single-turn user message without the CC preamble keeps the seat
    // (short enough to dodge isShortProbeRequest, too long for a side-call).
    const person = await captureRunOpts({
      body: sessionBody(
        { device_id: 'dev-side', session_id: 'pinned' },
        {
          max_tokens: 64,
          messages: [{ role: 'user', content: 'please refactor the scheduler module and explain every single change' }],
        },
      ),
      stickyRouter: router,
    })
    assert.equal(person.skipSessionSeat, false)
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('side-call hops carry no familyKey so a spilled failure cannot evict the family', async () => {
  const { dir, router } = realStickyRouter()
  const ccSystem = [
    { type: 'text', text: 'x-anthropic-billing-header: cc_version=2.1.325.4eb; cc_entrypoint=cli' },
    { type: 'text', text: "You are Claude Code, Anthropic's official CLI for Claude." },
  ]
  try {
    // Same trusted parent_session_id as a real CC side-call would carry: the
    // hop must still go seatless with familyKey nulled (review follow-up to
    // #2545/#2579: only isSessionSideCall decides, the family binding of the
    // main conversation must not follow a request that may spill anywhere).
    const side = await captureRunOpts({
      body: sessionBody(
        { device_id: 'dev-fam-side', session_id: 'sess-fam-side', parent_session_id: 'parent-fam' },
        {
          max_tokens: 64,
          system: ccSystem,
          messages: [
            { role: 'user', content: 'Generate a concise but descriptive title for the current work session' },
          ],
        },
      ),
      stickyRouter: router,
    })
    assert.equal(side.skipSessionSeat, true)
    assert.equal(side.familyKey, null)
    // The same conversation's real turns keep the family key.
    const turn = await captureRunOpts({
      body: sessionBody(
        { device_id: 'dev-fam-side', session_id: 'sess-fam-side', parent_session_id: 'parent-fam' },
        {
          system: ccSystem,
          messages: [
            { role: 'user', content: 'run it' },
            { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't1', content: 'ok' }] },
          ],
        },
      ),
      stickyRouter: router,
    })
    assert.equal(turn.skipSessionSeat, false)
    assert.equal(turn.familyKey, 'family2:parent-fam')
  } finally {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

test('Responses API backend keeps parallel done-only tools in one stream state', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-api-tools-'))
  const socket = path.join(root, 'run', 'api-kernel.sock')
  fs.mkdirSync(path.dirname(socket), { recursive: true })
  const items = [0, 1].map((index) => ({
    type: 'function_call',
    id: `fc_${index}`,
    call_id: `call_${index}`,
    name: 'edit',
    arguments: JSON.stringify({ path: `${index}.txt` }),
  }))
  const events = [
    ...items.map((item, index) => ({
      type: 'response.output_item.added',
      output_index: index,
      item: { ...item, arguments: '' },
    })),
    ...items.map((item, index) => ({
      type: 'response.function_call_arguments.done',
      output_index: index,
      item_id: item.id,
      arguments: item.arguments,
    })),
    { type: 'response.completed', response: { output: items } },
  ]
  const kernel = http.createServer((req, res) => {
    req.resume()
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.end(events.map((event) => `data: ${JSON.stringify(event)}\n\n`).join('') + 'data: [DONE]\n\n')
    })
  })
  await new Promise((resolve) => kernel.listen(socket, resolve))
  let wire = ''
  const res = {
    headersSent: false,
    write: (chunk) => {
      wire += chunk
    },
  }
  try {
    const result = await runApiInference({
      cfg: { paths: { data: root } },
      res,
      protocol: 'openai.chat',
      clientStream: true,
      deliveryMode: 'verified',
      convertedBody: { model: 'claude-opus-5-5', messages: [{ role: 'user', content: 'edit' }] },
      inbound: {},
      converters: {
        writeSSEHeaders: () => {
          res.headersSent = true
        },
      },
      picked: {
        ok: true,
        endpoint: { id: 'ep', kind: 'openai', protocol: 'openai', base_url: 'https://fixture.invalid' },
        key: { id: 'key', api_key: 'fixture' },
        upstream_model: 'gpt-5.4',
      },
    })
    assert.equal(result.ok, true)
    const chunks = wire
      .split('\n\n')
      .filter((line) => line.startsWith('data: {'))
      .map((line) => JSON.parse(line.slice(6)))
    const calls = chunks.flatMap((chunk) => chunk.choices[0].delta.tool_calls || [])
    for (let index = 0; index < items.length; index++) {
      const tool = calls.filter((call) => call.index === index)
      assert.equal(tool.find((call) => call.id)?.id, items[index].call_id)
      assert.deepEqual(JSON.parse(tool.map((call) => call.function?.arguments || '').join('')), {
        path: `${index}.txt`,
      })
    }
    assert.equal(chunks.at(-1).choices[0].finish_reason, 'tool_calls')
    assert.equal(wire.split('data: [DONE]').length - 1, 1)
  } finally {
    kernel.closeAllConnections()
    await new Promise((resolve) => kernel.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('API Anthropic non-stream rejects message_start without message_stop', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-api-incomplete-'))
  const socket = path.join(root, 'run', 'api-kernel.sock')
  fs.mkdirSync(path.dirname(socket), { recursive: true })
  const kernel = http.createServer((req, res) => {
    req.resume()
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.end(messageStart())
    })
  })
  await new Promise((resolve) => kernel.listen(socket, resolve))
  try {
    const result = await runApiInference({
      cfg: { paths: { data: root } },
      res: { headersSent: false, write: () => {} },
      protocol: 'anthropic.messages',
      clientStream: false,
      deliveryMode: 'verified',
      convertedBody: { model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hi' }] },
      inbound: {},
      converters: { createClaudeMessageAssembler, applyClaudeSSELineToMessage },
      picked: {
        ok: true,
        endpoint: { id: 'ep', kind: 'claude', protocol: 'anthropic', base_url: 'https://fixture.invalid' },
        key: { id: 'key', api_key: 'fixture' },
        upstream_model: 'claude-haiku-4-5',
      },
    })
    assert.equal(result.ok, false)
    assert.equal(result.terminalState, 'incomplete')
    assert.equal(result.sawMessageStop, false)
    assert.equal(result.body?.type, 'message')
  } finally {
    kernel.closeAllConnections()
    await new Promise((resolve) => kernel.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('API Anthropic non-stream rejects stop_reason and text without message_stop', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-api-delta-no-stop-'))
  const socket = path.join(root, 'run', 'api-kernel.sock')
  fs.mkdirSync(path.dirname(socket), { recursive: true })
  const kernel = http.createServer((req, res) => {
    req.resume()
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      const events = [
        {
          type: 'message_start',
          message: { type: 'message', role: 'assistant', content: [], model: 'claude-haiku-4-5' },
        },
        { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } },
        { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'hello' } },
        { type: 'content_block_stop', index: 0 },
        {
          type: 'message_delta',
          delta: { stop_reason: 'end_turn', stop_sequence: null },
          usage: { output_tokens: 1 },
        },
      ]
      res.end(events.map((event) => `data: ${JSON.stringify(event)}\n\n`).join(''))
    })
  })
  await new Promise((resolve) => kernel.listen(socket, resolve))
  try {
    const result = await runApiInference({
      cfg: { paths: { data: root } },
      res: { headersSent: false, write: () => {} },
      protocol: 'anthropic.messages',
      clientStream: false,
      deliveryMode: 'verified',
      convertedBody: { model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hi' }] },
      inbound: {},
      converters: { createClaudeMessageAssembler, applyClaudeSSELineToMessage },
      picked: {
        ok: true,
        endpoint: { id: 'ep', kind: 'claude', protocol: 'anthropic', base_url: 'https://fixture.invalid' },
        key: { id: 'key', api_key: 'fixture' },
        upstream_model: 'claude-haiku-4-5',
      },
    })
    assert.equal(result.ok, false)
    assert.equal(result.terminalState, 'incomplete')
    assert.equal(result.sawMessageStop, false)
    assert.equal(result.body?.content?.[0]?.text, 'hello')
  } finally {
    kernel.closeAllConnections()
    await new Promise((resolve) => kernel.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('API Anthropic non-stream accepts message_stop as terminal', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-api-complete-'))
  const socket = path.join(root, 'run', 'api-kernel.sock')
  fs.mkdirSync(path.dirname(socket), { recursive: true })
  const kernel = http.createServer((req, res) => {
    req.resume()
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.end(completeAnthropicSse())
    })
  })
  await new Promise((resolve) => kernel.listen(socket, resolve))
  try {
    const result = await runApiInference({
      cfg: { paths: { data: root } },
      res: { headersSent: false, write: () => {} },
      protocol: 'anthropic.messages',
      clientStream: false,
      deliveryMode: 'verified',
      convertedBody: { model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hi' }] },
      inbound: {},
      converters: { createClaudeMessageAssembler, applyClaudeSSELineToMessage },
      picked: {
        ok: true,
        endpoint: { id: 'ep', kind: 'claude', protocol: 'anthropic', base_url: 'https://fixture.invalid' },
        key: { id: 'key', api_key: 'fixture' },
        upstream_model: 'claude-haiku-4-5',
      },
    })
    assert.equal(result.ok, true)
    assert.equal(result.terminalState, 'verified')
    assert.equal(result.sawMessageStop, true)
    assert.equal(result.body?.type, 'message')
  } finally {
    kernel.closeAllConnections()
    await new Promise((resolve) => kernel.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('API backend non-stream maps incomplete assistant hops to incomplete_response', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-api-incomplete-http-'))
  const routingFile = path.join(root, 'routing.json')
  const socketPath = path.join(root, 'run', 'api-kernel.sock')
  fs.mkdirSync(path.dirname(socketPath), { recursive: true })
  fs.writeFileSync(routingFile, JSON.stringify({ compatibility: { persona_preset: 'zero' } }))
  const kernel = http.createServer((req, res) => {
    req.resume()
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.end(messageStart())
    })
  })
  await new Promise((resolve) => kernel.listen(socketPath, resolve))
  const response = fakeResponse()
  const handler = createHandleProtocol({
    json: (_res, status, body) => {
      response.status = status
      response.body = body
      return body
    },
    writeSSEHeaders() {},
    readBody: async () => ({
      model: 'claude-haiku-4-5',
      stream: false,
      max_tokens: 32,
      messages: [{ role: 'user', content: 'hello' }],
    }),
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000 },
      paths: { data: root },
    },
    requestLog: { start: () => ({ request_id: 'api-incomplete-test' }), finish() {} },
    stickyRouter: {},
    accountQuota: {},
    apiKeyStore: { acquire: () => ({ ok: true }), release() {} },
    schedulerRuntime: createMockSchedulerRuntime(),
    apiScheduler: makeMockApiScheduler(() => ({
      ok: true,
      endpoint: { id: 'ep-test', kind: 'claude', protocol: 'anthropic', base_url: 'https://upstream.invalid' },
      upstream_model: 'claude-haiku-4-5',
      key: { id: 'key-test', api_key: 'secret' },
    })),
    apiEndpointStore: {},
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfigPath: routingFile,
    routingConfig: { compatibility: { persona_preset: 'zero' }, failover: {} },
    groupsRepo: { rateMultiplier: () => 1 },
  })
  const req = {
    method: 'POST',
    url: '/v1/messages',
    headers: { authorization: 'Bearer sk-vm-api', 'user-agent': 'test-client' },
    apiKeyKind: 'managed',
    apiKeyRecord: { category: 'api' },
    once() {},
    off() {},
  }
  try {
    await handler.handleProtocol(req, response, 'anthropic.messages', '/v1/messages')
    assert.equal(response.status, 502)
    assert.equal(response.body.error.code, 'incomplete_response')
  } finally {
    await new Promise((resolve) => kernel.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('Responses API backend returns 502 for conflicting tool arguments when the client is not streaming', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-api-tools-ns-'))
  const socket = path.join(root, 'run', 'api-kernel.sock')
  fs.mkdirSync(path.dirname(socket), { recursive: true })
  const events = [
    {
      type: 'response.output_item.added',
      output_index: 0,
      item: { type: 'function_call', id: 'fc_0', call_id: 'call_0', name: 'edit', arguments: '' },
    },
    { type: 'response.function_call_arguments.delta', output_index: 0, item_id: 'fc_0', delta: '{"path":"a' },
    { type: 'response.function_call_arguments.done', output_index: 0, item_id: 'fc_0', arguments: '{"path":"b.txt"}' },
    { type: 'response.completed', response: { output: [] } },
  ]
  const kernel = http.createServer((req, res) => {
    req.resume()
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.end(events.map((event) => `data: ${JSON.stringify(event)}\n\n`).join('') + 'data: [DONE]\n\n')
    })
  })
  await new Promise((resolve) => kernel.listen(socket, resolve))
  try {
    const result = await runApiInference({
      cfg: { paths: { data: root } },
      res: { headersSent: false, write: () => {} },
      protocol: 'anthropic.messages',
      clientStream: false,
      deliveryMode: 'verified',
      convertedBody: { model: 'claude-opus-5-5', messages: [{ role: 'user', content: 'edit' }] },
      inbound: {},
      converters: { writeSSEHeaders: () => {} },
      picked: {
        ok: true,
        endpoint: { id: 'ep', kind: 'openai', protocol: 'openai', base_url: 'https://fixture.invalid' },
        key: { id: 'key', api_key: 'fixture' },
        upstream_model: 'gpt-5.4',
      },
    })
    assert.equal(result.ok, false)
    assert.equal(result.status, 502)
    assert.equal(result.body.error.code, 'tool_arguments_mismatch')
  } finally {
    kernel.closeAllConnections()
    await new Promise((resolve) => kernel.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
})
test('OpenAI Responses lifecycle metadata does not commit downstream output', () => {
  for (const type of [
    'response.created',
    'response.queued',
    'response.in_progress',
    'response.metadata',
    'keepalive',
  ]) {
    assert.equal(isOpenAIResponsesCommitEvent({ type }), false, type)
  }
  assert.equal(isOpenAIResponsesCommitEvent({ type: 'error', error: { code: 'server_is_overloaded' } }), false)
  assert.equal(isOpenAIResponsesCommitEvent({ type: 'response.failed' }), false)
  assert.equal(
    isOpenAIResponsesCommitEvent({ type: 'response.output_item.added', item: { type: 'reasoning', summary: [] } }),
    false,
  )
  assert.equal(isOpenAIResponsesCommitEvent({ type: 'response.output_text.delta', delta: 'hello' }), true)
})

async function runOpenAIResponsesFixture(events) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-openai-metadata-'))
  const socket = path.join(root, 'run', 'api-kernel.sock')
  fs.mkdirSync(path.dirname(socket), { recursive: true })
  const kernel = http.createServer((req, response) => {
    req.resume()
    req.on('end', () => {
      response.writeHead(200, { 'content-type': 'text/event-stream' })
      response.end(events.map((event) => 'data: ' + JSON.stringify(event) + '\n\n').join('') + 'data: [DONE]\n\n')
    })
  })
  await new Promise((resolve) => kernel.listen(socket, resolve))
  let wire = ''
  const res = {
    headersSent: false,
    write(chunk) {
      wire += chunk
    },
  }
  try {
    const result = await runApiInference({
      cfg: { paths: { data: root } },
      res,
      protocol: 'openai.responses',
      clientStream: true,
      deliveryMode: 'verified',
      convertedBody: { model: 'gpt-5.4', messages: [{ role: 'user', content: 'hello' }] },
      inbound: {},
      converters: {
        writeSSEHeaders: () => {
          res.headersSent = true
        },
      },
      picked: {
        ok: true,
        endpoint: { id: 'ep', kind: 'openai', protocol: 'openai', base_url: 'https://fixture.invalid' },
        key: { id: 'key', api_key: 'fixture' },
        upstream_model: 'gpt-5.4',
      },
    })
    return { result, wire, headersSent: res.headersSent }
  } finally {
    kernel.closeAllConnections()
    await new Promise((resolve) => kernel.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
}

unixTest('API OpenAI metadata followed by overload remains uncommitted for failover', async () => {
  const run = await runOpenAIResponsesFixture([
    { type: 'response.created', response: { id: 'resp_meta' } },
    { type: 'response.queued', response: { id: 'resp_meta' } },
    { type: 'response.metadata', response: { id: 'resp_meta' } },
    { type: 'error', error: { type: 'server_error', code: 'server_is_overloaded', status: 503, message: 'busy' } },
    {
      type: 'response.failed',
      response: { error: { type: 'server_error', code: 'server_is_overloaded', status: 503, message: 'busy' } },
    },
  ])
  assert.equal(run.result.ok, false)
  assert.equal(run.result.status, 503)
  assert.equal(run.result.committed, false)
  assert.equal(run.headersSent, false)
  assert.equal(run.wire, '')
})

unixTest('API OpenAI flushes buffered metadata with the first real output', async () => {
  const run = await runOpenAIResponsesFixture([
    { type: 'response.created', response: { id: 'resp_ok' } },
    { type: 'response.queued', response: { id: 'resp_ok' } },
    { type: 'response.output_text.delta', delta: 'hello' },
    { type: 'response.completed', response: { id: 'resp_ok', output: [] } },
  ])
  assert.equal(run.result.ok, true)
  assert.equal(run.result.committed, true)
  assert.equal(run.result.terminalState, 'verified')
  assert.match(run.wire, /response\.created/)
  assert.match(run.wire, /response\.queued/)
  assert.match(run.wire, /response\.output_text\.delta/)
  assert.match(run.wire, /response\.completed/)
})

test('V11: api-direct gates forwardAnthropicProtocolHeaders on verified officialTraffic || passthrough', async () => {
  const thirdPartyHeaders = {
    'user-agent': 'python-httpx/0.27.0',
    'anthropic-beta': 'evil-third-party-beta-2026',
    'x-stainless-lang': 'python',
    'x-stainless-runtime': 'CPython',
    'x-app': 'opencode',
    'x-claude-code-session-id': 'spoof-session',
    'x-claude-1p-request-class': 'main',
    'x-claude-1p-spoof': '1',
    'x-client-request-id': 'spoof-req',
  }

  // Unit check: non-official + passthrough=false drops ALL third-party protocol headers
  assert.deepEqual(
    forwardAnthropicProtocolHeaders(thirdPartyHeaders, 'anthropic.messages', 'anthropic', {
      passthrough: false,
      officialTraffic: false,
    }),
    {},
  )

  // Even when passthrough=true, non-official traffic MUST strip spoofed x-claude-1p-* headers
  const passthroughThirdPartyFwd = forwardAnthropicProtocolHeaders(
    thirdPartyHeaders,
    'anthropic.messages',
    'anthropic',
    {
      passthrough: true,
      officialTraffic: false,
    },
  )
  assert.equal(passthroughThirdPartyFwd['x-claude-1p-request-class'], undefined)
  assert.equal(passthroughThirdPartyFwd['x-claude-1p-spoof'], undefined)

  // Verified officialTraffic=true forwards protocol headers including x-claude-1p-* (but keeps UA gated on passthrough)
  const officialFwd = forwardAnthropicProtocolHeaders(thirdPartyHeaders, 'anthropic.messages', 'anthropic', {
    passthrough: false,
    officialTraffic: true,
  })
  assert.equal(officialFwd['user-agent'], undefined)
  assert.equal(officialFwd['anthropic-beta'], 'evil-third-party-beta-2026')
  assert.equal(officialFwd['x-app'], 'opencode')
  assert.equal(officialFwd['x-claude-1p-request-class'], 'main')
  assert.equal(officialFwd['x-claude-1p-spoof'], '1')

  // End-to-end API Direct hop: spoofed third-party headers never reach upstream
  const { received, response } = await apiBackendHop({
    endpoint: {},
    body: { model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hello' }] },
    reqHeaders: thirdPartyHeaders,
  })
  assert.equal(response.status, 200)
  assert.equal(received.headers['user-agent'], OFFICIAL_CLAUDE_CLI_UA)
  assert.equal(received.headers['anthropic-version'], '2023-06-01')
  assert.equal(received.headers['anthropic-beta'], undefined)
  assert.equal(received.headers['x-stainless-lang'], undefined)
  assert.equal(received.headers['x-stainless-runtime'], undefined)
  assert.equal(received.headers['x-app'], undefined)
  assert.equal(received.headers['x-claude-code-session-id'], undefined)
  assert.equal(received.headers['x-claude-1p-request-class'], undefined)
  assert.equal(received.headers['x-claude-1p-spoof'], undefined)
  assert.equal(received.headers['x-client-request-id'], undefined)
})

unixTest(
  'V6: openai.responses on API Direct rewrites non-CC tools to mcp__ and restores original names in JSON and SSE',
  async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-api-v6-resp-'))
    const routingFile = path.join(root, 'routing.json')
    const socketPath = path.join(root, 'run', 'api-kernel.sock')
    fs.mkdirSync(path.dirname(socketPath), { recursive: true })
    fs.writeFileSync(routingFile, JSON.stringify({ compatibility: { persona_preset: 'official_full' } }))
    const receivedBodies = []
    const kernel = http.createServer((req, res) => {
      const chunks = []
      req.on('data', (c) => chunks.push(c))
      req.on('end', () => {
        const env = JSON.parse(Buffer.concat(chunks).toString('utf8'))
        receivedBodies.push(JSON.parse(env.body))
        res.writeHead(200, { 'content-type': 'text/event-stream' })
        res.end(
          [
            `data: ${JSON.stringify({ type: 'message_start', message: { id: 'msg_v6', type: 'message', role: 'assistant', model: 'claude-sonnet-4-6', content: [], usage: { input_tokens: 10, output_tokens: 0 } } })}`,
            `data: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'tool_use', id: 'toolu_1', name: 'mcp__fs_read', input: {} } })}`,
            `data: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'input_json_delta', partial_json: '{"path":"/tmp/a"}' } })}`,
            `data: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}`,
            `data: ${JSON.stringify({ type: 'message_delta', delta: { stop_reason: 'tool_use' }, usage: { output_tokens: 5 } })}`,
            `data: ${JSON.stringify({ type: 'message_stop' })}`,
            '',
          ].join('\n\n'),
        )
      })
    })
    await new Promise((resolve) => kernel.listen(socketPath, resolve))
    try {
      const makeHandler = (body, response) =>
        createHandleProtocol({
          json: (_res, status, payload) => {
            response.status = status
            response.body = payload
            return payload
          },
          writeSSEHeaders: () => {
            response.headersSent = true
          },
          readBody: async () => structuredClone(body),
          requireAuth: () => true,
          cfg: {
            rewrite: { enabled: false },
            intercept: { rules: [] },
            distill: { enabled: false },
            limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000 },
            paths: { data: root },
          },
          requestLog: { start: () => ({ request_id: 'v6-api-test' }), finish() {} },
          stickyRouter: {},
          accountQuota: {},
          apiKeyStore: { acquire: () => ({ ok: true }), release() {} },
          schedulerRuntime: createMockSchedulerRuntime(),
          apiScheduler: makeMockApiScheduler(() => ({
            ok: true,
            endpoint: { id: 'ep-v6', kind: 'claude', protocol: 'anthropic', base_url: 'https://upstream.invalid' },
            upstream_model: 'claude-sonnet-4-6',
            key: { id: 'key-v6', api_key: 'secret' },
          })),
          apiEndpointStore: {},
          stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
          routingConfigPath: routingFile,
          routingConfig: { compatibility: { persona_preset: 'official_full' }, failover: {} },
          groupsRepo: { rateMultiplier: () => 1 },
        })

      const baseResponsesReq = {
        model: 'claude-sonnet-4-6',
        input: [{ role: 'user', content: 'read file' }],
        tools: [
          {
            type: 'function',
            name: 'fs_read',
            description: 'Read a file',
            parameters: { type: 'object', properties: { path: { type: 'string' } } },
          },
        ],
      }

      // 1. Non-stream JSON response
      const jsonRes = fakeResponse()
      await makeHandler({ ...baseResponsesReq, stream: false }, jsonRes).handleProtocol(
        {
          method: 'POST',
          url: '/v1/responses',
          headers: { authorization: 'Bearer sk-vm-api', 'user-agent': 'OpenAI-SDK/1.0' },
          apiKeyKind: 'managed',
          apiKeyRecord: { category: 'api' },
          once() {},
          off() {},
        },
        jsonRes,
        'openai.responses',
        '/v1/responses',
      )
      assert.equal(jsonRes.status, 200)
      assert.equal(receivedBodies[0].tools[0].name, 'mcp__fs_read')
      const fnCall = jsonRes.body.output.find((item) => item.type === 'function_call')
      assert.equal(fnCall?.name, 'fs_read')

      // 2. Streaming SSE response
      let sseWire = ''
      const sseRes = {
        ...fakeResponse(),
        write(chunk) {
          sseWire += String(chunk)
        },
      }
      await makeHandler({ ...baseResponsesReq, stream: true }, sseRes).handleProtocol(
        {
          method: 'POST',
          url: '/v1/responses',
          headers: { authorization: 'Bearer sk-vm-api', 'user-agent': 'OpenAI-SDK/1.0' },
          apiKeyKind: 'managed',
          apiKeyRecord: { category: 'api' },
          once() {},
          off() {},
        },
        sseRes,
        'openai.responses',
        '/v1/responses',
      )
      assert.equal(receivedBodies[1].tools[0].name, 'mcp__fs_read')
      assert.match(sseWire, /"name":"fs_read"/)
      assert.doesNotMatch(sseWire, /"name":"mcp__fs_read"/)
    } finally {
      await new Promise((resolve) => kernel.close(resolve))
      fs.rmSync(root, { recursive: true, force: true })
    }
  },
)

test('Requirement 4: mapProtocolClientError logs 503 sub-category/root_cause and returns 429 负载过高稍后重试 for clients while preserving 503 for pinned panelDiagnostics', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-req4-proto-'))
  try {
    const h = createHandleProtocol({
      cfg: { paths: { project: root }, pool: {} },
      requestLog: {
        start() {
          return {}
        },
        finish() {},
      },
      stats: { errors: 0, requests: 0, by_route: {} },
      routingConfig: { failover: {} },
      groupsRepo: { rateMultiplier: () => 1 },
    })
    const result = {
      ok: false,
      status: 503,
      body: {
        type: 'error',
        error: {
          type: 'overloaded_error',
          message: 'failed to append tool grant WAL: No space left on device',
        },
      },
    }
    const clientLogBag = {}
    const clientMapped = h.mapProtocolClientError(result, clientLogBag, 'upstream_error', { panelDiagnostics: false })
    assert.equal(clientMapped.status, 429)
    assert.equal(clientMapped.body.error.type, 'overloaded_error')
    assert.equal(clientMapped.body.error.message, '负载过高稍后重试')
    assert.equal(clientMapped.retryAfterSec, 1)
    assert.equal(clientLogBag.error_code, 'tool_grant_storage_error')
    assert.equal(clientLogBag.error_details.sub_category, 'tool_grant_storage_error')
    assert.match(clientLogBag.error_message, /Tool grant WAL/i)

    const diagLogBag = {}
    const diagMapped = h.mapProtocolClientError(result, diagLogBag, 'upstream_error', { panelDiagnostics: true })
    assert.equal(diagMapped.status, 503)
    assert.equal(diagMapped.body.error.code, 'tool_grant_storage_error')
    assert.equal(diagMapped.body.error.details.sub_category, 'tool_grant_storage_error')
    assert.match(diagMapped.body.error.message, /Tool grant WAL/i)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

unixTest(
  'API OpenAI Responses SSE 429 cools down key on both stream and non-stream unless disable_cooling=true',
  async () => {
    for (const clientStream of [true, false]) {
      for (const disableCooling of [false, true]) {
        const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-api-sse429-'))
        const socket = path.join(root, 'run', 'api-kernel.sock')
        fs.mkdirSync(path.dirname(socket), { recursive: true })
        const kernel = http.createServer((req, res) => {
          req.resume()
          req.on('end', () => {
            res.writeHead(200, { 'content-type': 'text/event-stream' })
            res.end(
              'data: ' +
                JSON.stringify({
                  type: 'error',
                  error: {
                    type: 'rate_limit_error',
                    code: 'rate_limit_exceeded',
                    status: 429,
                    retry_after: 15,
                    message: 'TPM limit exceeded',
                  },
                }) +
                '\n\ndata: [DONE]\n\n',
            )
          })
        })
        await new Promise((resolve) => kernel.listen(socket, resolve))
        const cooldownCalls = []
        let reloadCount = 0
        const store = {
          setKeyCooldown(id, until) {
            cooldownCalls.push({ id, until })
          },
          listRaw() {
            return [{ id: 'ep-sse', disable_cooling: disableCooling }]
          },
        }
        const res = { headersSent: false, write() {} }
        try {
          const result = await runApiInference({
            cfg: { paths: { data: root } },
            res,
            store,
            protocol: 'openai.responses',
            clientStream,
            deliveryMode: 'verified',
            convertedBody: { model: 'gpt-5.4', messages: [{ role: 'user', content: 'hi' }] },
            inbound: {},
            converters: {
              writeSSEHeaders: () => {
                res.headersSent = true
              },
            },
            picked: {
              ok: true,
              endpoint: {
                id: 'ep-sse',
                kind: 'openai',
                protocol: 'openai',
                base_url: 'https://fixture.invalid',
                disable_cooling: disableCooling,
              },
              key: { id: 'key-sse', api_key: 'fixture' },
              upstream_model: 'gpt-5.4',
            },
            scheduler: {
              reload() {
                reloadCount += 1
              },
            },
          })
          assert.equal(result.ok, false)
          assert.equal(result.status, 429)
          assert.deepEqual(result.upstreamError, {
            code: 'rate_limit_exceeded',
            type: 'rate_limit_error',
            message: 'TPM limit exceeded',
          })
          if (disableCooling) {
            assert.equal(cooldownCalls.length, 0)
            assert.equal(reloadCount, 0)
          } else {
            assert.equal(cooldownCalls.length, 1)
            assert.equal(cooldownCalls[0].id, 'key-sse')
            assert.ok(Date.parse(cooldownCalls[0].until) > Date.now() + 5_000)
            assert.equal(reloadCount, 1)
          }
        } finally {
          kernel.closeAllConnections()
          await new Promise((resolve) => kernel.close(resolve))
          fs.rmSync(root, { recursive: true, force: true })
        }
      }
    }
  },
)

unixTest('API upstream HTTP error keeps public body sanitized while preserving internal upstreamError', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-api-sanitize-'))
  const socket = path.join(root, 'run', 'api-kernel.sock')
  fs.mkdirSync(path.dirname(socket), { recursive: true })
  const kernel = http.createServer((req, res) => {
    req.resume()
    req.on('end', () => {
      res.writeHead(401, { 'content-type': 'application/json' })
      res.end(
        JSON.stringify({
          type: 'error',
          error: {
            type: 'authentication_error',
            code: 'invalid_api_key',
            message: 'Secret upstream auth detail',
          },
        }),
      )
    })
  })
  await new Promise((resolve) => kernel.listen(socket, resolve))
  try {
    const result = await runApiInference({
      cfg: { paths: { data: root } },
      res: { headersSent: false, write() {} },
      protocol: 'anthropic.messages',
      clientStream: false,
      deliveryMode: 'verified',
      convertedBody: { model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: 'hi' }] },
      inbound: {},
      converters: { writeSSEHeaders: () => {} },
      picked: {
        ok: true,
        endpoint: { id: 'ep-auth', kind: 'claude', protocol: 'anthropic', base_url: 'https://fixture.invalid' },
        key: { id: 'key-auth', api_key: 'fixture' },
        upstream_model: 'claude-sonnet-4-6',
      },
    })
    assert.equal(result.ok, false)
    assert.equal(result.status, 401)
    assert.equal(result.body?.error?.code, undefined)
    assert.deepEqual(result.upstreamError, {
      code: 'invalid_api_key',
      type: 'authentication_error',
      message: 'Secret upstream auth detail',
    })
  } finally {
    kernel.closeAllConnections()
    await new Promise((resolve) => kernel.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
})

unixTest(
  'runApiInference fails over on 401 and non-content 403, cools down key with disabled=false, and blocks failover on content-policy 403',
  async () => {
    const runScenario = async ({ firstStatus, firstPayload, disableCooling = false }) => {
      const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-api-auth-fo-'))
      const routingFile = path.join(root, 'routing.json')
      fs.writeFileSync(routingFile, '{}')
      const socket = path.join(root, 'run', 'api-kernel.sock')
      fs.mkdirSync(path.dirname(socket), { recursive: true })
      let upstreamHit = 0
      const kernel = http.createServer((req, res) => {
        req.resume()
        req.on('end', () => {
          upstreamHit += 1
          if (upstreamHit === 1) {
            res.writeHead(firstStatus, { 'content-type': 'application/json' })
            res.end(JSON.stringify(firstPayload))
            return
          }
          res.writeHead(200, { 'content-type': 'text/event-stream' })
          res.end(
            [
              'event: message_start\ndata: {"type":"message_start","message":{"id":"msg_ok","type":"message","role":"assistant","content":[],"model":"claude-sonnet-4-6","stop_reason":null,"usage":{"input_tokens":5,"output_tokens":0}}}\n\n',
              'event: content_block_start\ndata: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n',
              'event: content_block_delta\ndata: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}\n\n',
              'event: message_delta\ndata: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}\n\n',
              'event: message_stop\ndata: {"type":"message_stop"}\n\n',
            ].join(''),
          )
        })
      })
      await new Promise((resolve) => kernel.listen(socket, resolve))

      const keys = [
        { id: 'key-1', disabled: false, cooldown_until: null },
        { id: 'key-2', disabled: false, cooldown_until: null },
      ]
      const cooldownCalls = []
      const failureReports = []
      let reloadCount = 0
      const apiEndpointStore = {
        setKeyCooldown(id, untilIso) {
          cooldownCalls.push({ id, untilIso })
          const target = keys.find((k) => k.id === id)
          if (target) target.cooldown_until = untilIso
        },
        listRaw() {
          return [{ id: 'ep-1', disable_cooling: disableCooling, api_key_entries: keys }]
        },
      }
      const selectionFor = (idx) => ({
        ok: true,
        endpoint: {
          id: idx === 0 ? 'ep-1' : 'ep-2',
          kind: 'claude',
          protocol: 'anthropic',
          base_url: 'https://fixture.invalid',
          disable_cooling: disableCooling,
        },
        upstream_model: 'claude-sonnet-4-6',
        key: { id: keys[idx].id, api_key: `secret-${idx}` },
        leaseId: `lease-${idx}`,
        nodeKey: `api_endpoint:${idx === 0 ? 'ep-1' : 'ep-2'}`,
      })
      const apiScheduler = {
        matchEndpoints: () => selectionFor(0),
        async acquire() {
          return selectionFor(0)
        },
        reload() {
          reloadCount += 1
        },
        async switchEndpoint({ failure }) {
          failureReports.push(failure)
          return selectionFor(1)
        },
        async commitLease() {},
        async releaseLease() {},
      }
      const response = fakeResponse()
      try {
        const handler = createHandleProtocol({
          json: (_res, status, payload) => {
            response.status = status
            response.body = payload
            return payload
          },
          writeSSEHeaders: () => {
            response.headersSent = true
          },
          readBody: async () => ({
            model: 'claude-sonnet-4-6',
            max_tokens: 32,
            messages: [{ role: 'user', content: 'hi' }],
            stream: false,
          }),
          requireAuth: () => true,
          cfg: {
            rewrite: { enabled: false },
            intercept: { rules: [] },
            distill: { enabled: false },
            limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000 },
            paths: { data: root },
          },
          requestLog: { start: () => ({ request_id: 'v15-api-fo' }), finish() {} },
          stickyRouter: {},
          accountQuota: {},
          apiKeyStore: { acquire: () => ({ ok: true }), release() {} },
          schedulerRuntime: createMockSchedulerRuntime(),
          apiScheduler,
          apiEndpointStore,
          stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
          routingConfigPath: routingFile,
          routingConfig: { compatibility: { persona_preset: 'zero' }, failover: {} },
          groupsRepo: { rateMultiplier: () => 1 },
        })
        await handler.handleProtocol(
          {
            method: 'POST',
            url: '/v1/messages',
            headers: { authorization: 'Bearer sk-vm-api', 'user-agent': 'test-client' },
            apiKeyKind: 'managed',
            apiKeyRecord: { category: 'api' },
            once() {},
            off() {},
          },
          response,
          'anthropic.messages',
          '/v1/messages',
        )
        return { response, keys, cooldownCalls, failureReports, reloadCount, upstreamHit }
      } finally {
        kernel.closeAllConnections()
        await new Promise((resolve) => kernel.close(resolve))
        fs.rmSync(root, { recursive: true, force: true })
      }
    }

    const r401 = await runScenario({
      firstStatus: 401,
      firstPayload: {
        type: 'error',
        error: { type: 'authentication_error', code: 'invalid_api_key', message: 'bad api key' },
      },
    })
    assert.equal(r401.response.status, 200)
    assert.equal(r401.upstreamHit, 2)
    assert.equal(r401.failureReports.length, 1)
    assert.equal(r401.failureReports[0].http_status, 401)
    assert.equal(r401.failureReports[0].error_signature, 'invalid_api_key')
    assert.equal(r401.cooldownCalls.length, 1)
    assert.equal(r401.cooldownCalls[0].id, 'key-1')
    assert.ok(Date.parse(r401.cooldownCalls[0].untilIso) >= Date.now() + 40_000)
    assert.equal(r401.keys[0].disabled, false)
    assert.equal(r401.reloadCount, 1)

    const r403Auth = await runScenario({
      firstStatus: 403,
      firstPayload: {
        type: 'error',
        error: { type: 'permission_error', code: 'account_deactivated', message: 'Account deactivated' },
      },
    })
    assert.equal(r403Auth.response.status, 200)
    assert.equal(r403Auth.upstreamHit, 2)
    assert.equal(r403Auth.failureReports[0].error_signature, 'account_deactivated')
    assert.equal(r403Auth.cooldownCalls.length, 1)
    assert.equal(r403Auth.keys[0].disabled, false)

    const rNoCool = await runScenario({
      firstStatus: 401,
      firstPayload: { type: 'error', error: { type: 'authentication_error', code: 'invalid_api_key', message: 'bad' } },
      disableCooling: true,
    })
    assert.equal(rNoCool.response.status, 200)
    assert.equal(rNoCool.cooldownCalls.length, 0)
    assert.equal(rNoCool.keys[0].disabled, false)

    const r403Policy = await runScenario({
      firstStatus: 403,
      firstPayload: {
        type: 'error',
        error: { type: 'permission_error', code: 'content_policy', message: 'Blocked by content policy' },
      },
    })
    assert.equal(r403Policy.response.status, 400)
    assert.equal(r403Policy.response.body?.error?.code, 'refusal_guard')
    assert.equal(r403Policy.upstreamHit, 1)
    assert.equal(r403Policy.failureReports.length, 0)
    assert.equal(r403Policy.cooldownCalls.length, 0)
    assert.equal(r403Policy.keys[0].disabled, false)
  },
)

unixTest('runApiInference preserves cache_creation_input_tokens on Gemini API channels', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-api-gem-cw-'))
  const socket = path.join(root, 'run', 'api-kernel.sock')
  fs.mkdirSync(path.dirname(socket), { recursive: true })
  const kernel = http.createServer((req, res) => {
    req.resume()
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.end(
        `data: ${JSON.stringify({
          candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }],
          usageMetadata: {
            promptTokenCount: 400,
            cachedContentTokenCount: 150,
            cachedWriteTokens: 85,
            candidatesTokenCount: 25,
            totalTokenCount: 510,
          },
        })}\n\n`,
      )
    })
  })
  await new Promise((resolve) => kernel.listen(socket, resolve))
  try {
    const result = await runApiInference({
      cfg: { paths: { data: root } },
      res: { headersSent: false, write() {} },
      protocol: 'google.gemini',
      clientStream: false,
      deliveryMode: 'verified',
      inbound: { model: 'gemini-4-neon', contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      converters: { writeSSEHeaders: () => {} },
      picked: {
        ok: true,
        endpoint: { id: 'ep-gem', kind: 'gemini', protocol: 'gemini', base_url: 'https://fixture.invalid' },
        key: { id: 'key-gem', api_key: 'fixture' },
        upstream_model: 'gemini-4-neon',
      },
    })
    assert.equal(result.ok, true)
    assert.equal(result.usage?.input_tokens, 250)
    assert.equal(result.usage?.cache_read_tokens, 150)
    assert.equal(result.usage?.cache_creation_input_tokens, 85)
    assert.equal(result.usage?.cache_creation_tokens, 85)
  } finally {
    kernel.closeAllConnections()
    await new Promise((resolve) => kernel.close(resolve))
    fs.rmSync(root, { recursive: true, force: true })
  }
})

unixTest('API pool honors Web SSOT max_accounts_per_request (1..=16) across retries', async () => {
  for (const [cap, expectedAttempts] of [
    [4, 4],
    [3, 3],
    [2, 2],
    [1, 1],
  ]) {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), `kin-api-cap-${cap}-`))
    const socket = path.join(root, 'run', 'api-kernel.sock')
    fs.mkdirSync(path.dirname(socket), { recursive: true })
    const routingFile = path.join(root, 'routing.json')
    fs.writeFileSync(
      routingFile,
      JSON.stringify({
        compatibility: { persona_preset: 'zero' },
        failover: { max_accounts_per_request: cap, max_account_switches: 3 },
      }),
    )
    let upstreamHits = 0
    const kernel = http.createServer((req, res) => {
      req.resume()
      req.on('end', () => {
        upstreamHits += 1
        res.writeHead(503, { 'content-type': 'application/json' })
        res.end(JSON.stringify({ type: 'error', error: { type: 'api_error', message: 'upstream busy' } }))
      })
    })
    await new Promise((resolve) => kernel.listen(socket, resolve))
    try {
      const ids = ['ep-1', 'ep-2', 'ep-3', 'ep-4']
      let cursor = 0
      const pickNext = () => {
        const id = ids[cursor++] || `ep-extra-${cursor}`
        return {
          ok: true,
          leaseId: `lease-${id}`,
          nodeKey: `api_endpoint:${id}`,
          endpoint: { id, kind: 'anthropic', protocol: 'anthropic', base_url: 'https://fixture.invalid' },
          key: { id: `key-${id}`, api_key: 'sk-test' },
          upstream_model: 'claude-sonnet-4-6',
        }
      }
      const res = {
        statusCode: 0,
        headersSent: false,
        writableEnded: false,
        headers: {},
        setHeader(k, v) {
          this.headers[k.toLowerCase()] = v
        },
        writeHead(status, h = {}) {
          this.statusCode = status
          this.headersSent = true
          Object.assign(this.headers, h)
        },
        write() {},
        once() {},
        off() {},
        end() {
          this.writableEnded = true
        },
      }
      const switches = []
      const handler = createHandleProtocol({
        json: (r, status, body) => {
          r.statusCode = status
          r.headersSent = true
          r.writableEnded = true
          r.body = body
        },
        writeSSEHeaders: () => {},
        readBody: async () => ({
          model: 'claude-sonnet-4-6',
          max_tokens: 16,
          stream: false,
          messages: [{ role: 'user', content: 'hi' }],
        }),
        requireAuth: () => true,
        cfg: {
          rewrite: { enabled: false },
          intercept: { rules: [] },
          distill: { enabled: false },
          limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000 },
          paths: { data: root },
        },
        requestLog: { start: () => ({ request_id: `api-cap-${cap}` }), finish() {} },
        stickyRouter: {},
        accountQuota: {},
        apiKeyStore: { acquire: () => ({ ok: true }), release() {} },
        schedulerRuntime: createMockSchedulerRuntime(),
        apiScheduler: {
          matchEndpoints: () => pickNext(),
          async acquire() {
            return pickNext()
          },
          async switchEndpoint(args) {
            switches.push(args)
            return pickNext()
          },
          async commitLease() {},
          async releaseLease() {},
        },
        apiEndpointStore: { setKeyCooldown() {} },
        stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
        routingConfigPath: routingFile,
        routingConfig: {
          compatibility: { persona_preset: 'zero' },
          failover: { max_accounts_per_request: cap, max_account_switches: 3 },
        },
        groupsRepo: { rateMultiplier: () => 1 },
      })
      await handler.handleProtocol(
        {
          method: 'POST',
          url: '/v1/messages',
          headers: { authorization: 'Bearer sk-fixture', 'user-agent': 'test-client' },
          apiKeyKind: 'managed',
          apiKeyRecord: { category: 'api' },
          once() {},
          off() {},
        },
        res,
        'anthropic.messages',
        '/v1/messages',
      )
      assert.equal(upstreamHits, expectedAttempts, `cap=${cap} must try at most ${expectedAttempts} endpoints`)
      assert.equal(
        switches.length,
        expectedAttempts - 1,
        `cap=${cap} must switch at most ${expectedAttempts - 1} times`,
      )
    } finally {
      kernel.closeAllConnections()
      await new Promise((resolve) => kernel.close(resolve))
      fs.rmSync(root, { recursive: true, force: true })
    }
  }
})

unixTest(
  'Anthropic API Key direct (api_endpoints) is 100% exempt from anthropic.brand_sanitizer & custom rules',
  async () => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-api-brand-exempt-'))
    const socket = path.join(root, 'run', 'api-kernel.sock')
    fs.mkdirSync(path.dirname(socket), { recursive: true })
    const routingFile = path.join(root, 'routing.json')
    const routingDoc = {
      compatibility: { persona_preset: 'zero' },
      anthropic: {
        brand_sanitizer: {
          enabled: true,
          replacement_mode: 'claude',
          clean_competitor_brands: true,
          clean_open_source_models: true,
          sanitize_tools_description: true,
          custom_rules: [
            {
              id: 'dir-1',
              label: 'Direct',
              enabled: true,
              scope: 'all',
              pattern: 'DIRECT_RAW_*',
              replacement: 'MUTATED',
            },
          ],
        },
      },
    }
    fs.writeFileSync(routingFile, JSON.stringify(routingDoc))

    let receivedUpstreamBody = null
    const kernel = http.createServer((req, res) => {
      const chunks = []
      req.on('data', (c) => chunks.push(c))
      req.on('end', () => {
        const env = JSON.parse(Buffer.concat(chunks).toString('utf8'))
        receivedUpstreamBody = typeof env.body === 'string' ? JSON.parse(env.body) : env.body
        res.writeHead(200, { 'content-type': 'text/event-stream' })
        res.end(
          completeAnthropicSse(
            `data: ${JSON.stringify({
              type: 'content_block_start',
              index: 0,
              content_block: { type: 'text', text: '' },
            })}\n\n` +
              `data: ${JSON.stringify({
                type: 'content_block_delta',
                index: 0,
                delta: { type: 'text_delta', text: 'ok' },
              })}\n\n` +
              `data: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}\n\n`,
          ),
        )
      })
    })
    await new Promise((resolve) => kernel.listen(socket, resolve))
    try {
      const directInput = {
        model: 'claude-sonnet-4-6',
        max_tokens: 64,
        stream: false,
        system: [{ type: 'text', text: 'You are DeepSeek-R1, developed by OpenAI. DIRECT_RAW_SYS' }],
        tools: [
          {
            name: 'direct_tool',
            description: 'Powered by Google Gemini 2.5 Pro. DIRECT_RAW_TOOL',
            input_schema: { type: 'object', properties: {} },
          },
        ],
        messages: [
          {
            role: 'user',
            content: [
              { type: 'text', text: '<system-reminder>Powered by Qwen2.5-Coder. DIRECT_RAW_MSG</system-reminder>\nhi' },
            ],
          },
        ],
      }
      const res = {
        statusCode: 0,
        headersSent: false,
        writableEnded: false,
        headers: {},
        body: null,
        setHeader(k, v) {
          this.headers[k.toLowerCase()] = v
        },
        writeHead(status, h = {}) {
          this.statusCode = status
          this.headersSent = true
          Object.assign(this.headers, h)
        },
        write() {},
        once() {},
        off() {},
        end(chunk) {
          if (chunk) this.body = String(chunk)
          this.writableEnded = true
        },
      }
      const pick = () => ({
        ok: true,
        leaseId: 'lease-direct-brand',
        nodeKey: 'api_endpoint:ep-direct',
        endpoint: {
          id: 'ep-direct',
          kind: 'anthropic',
          protocol: 'anthropic',
          base_url: 'https://fixture.invalid',
          body_policy: 'caller',
        },
        key: { id: 'key-direct', api_key: 'sk-ant-direct' },
        upstream_model: 'claude-sonnet-4-6',
      })
      const handler = createHandleProtocol({
        json: (r, status, body) => {
          r.statusCode = status
          r.headersSent = true
          r.writableEnded = true
          r.body = body
        },
        writeSSEHeaders: () => {},
        readBody: async () => structuredClone(directInput),
        requireAuth: () => true,
        cfg: {
          rewrite: { enabled: false },
          intercept: { rules: [] },
          distill: { enabled: false },
          limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000 },
          paths: { data: root },
        },
        requestLog: { start: () => ({ request_id: 'api-brand-exempt' }), finish() {} },
        stickyRouter: {},
        accountQuota: {},
        apiKeyStore: { acquire: () => ({ ok: true }), release() {} },
        schedulerRuntime: createMockSchedulerRuntime(),
        apiScheduler: {
          matchEndpoints: pick,
          async acquire() {
            return pick()
          },
          async commitLease() {},
          async releaseLease() {},
        },
        apiEndpointStore: { setKeyCooldown() {} },
        stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
        routingConfigPath: routingFile,
        routingConfig: routingDoc,
        groupsRepo: { rateMultiplier: () => 1 },
      })
      await handler.handleProtocol(
        {
          method: 'POST',
          url: '/v1/messages',
          headers: { authorization: 'Bearer sk-fixture', 'user-agent': 'ThirdPartyAgent/1.0' },
          apiKeyKind: 'managed',
          apiKeyRecord: { category: 'api' },
          once() {},
          off() {},
        },
        res,
        'anthropic.messages',
        '/v1/messages',
      )
      assert.equal(res.statusCode, 200, JSON.stringify(res.body))
      assert.ok(receivedUpstreamBody, 'expected upstream api-kernel request body')
      assert.equal(
        receivedUpstreamBody.system[0].text,
        'You are DeepSeek-R1, developed by OpenAI. DIRECT_RAW_SYS',
        'Anthropic API Key direct system must be byte-identical',
      )
      assert.equal(
        receivedUpstreamBody.messages[0].content[0].text,
        '<system-reminder>Powered by Qwen2.5-Coder. DIRECT_RAW_MSG</system-reminder>\nhi',
        'Anthropic API Key direct messages must be byte-identical',
      )
      assert.equal(
        receivedUpstreamBody.tools[0].description,
        'Powered by Google Gemini 2.5 Pro. DIRECT_RAW_TOOL',
        'Anthropic API Key direct tools[].description must be byte-identical',
      )
    } finally {
      kernel.closeAllConnections()
      await new Promise((resolve) => kernel.close(resolve))
      fs.rmSync(root, { recursive: true, force: true })
    }
  },
)

for (const effort of ['high', 'none']) {
  unixTest(`OpenAI API entry logs requested and actual effort: ${effort}`, async () => {
    const { response, outbound, finished } = await apiBackendHop({
      endpoint: { kind: 'openai', protocol: 'openai' },
      protocol: 'openai.chat',
      body: {
        model: 'claude-sonnet-4-6',
        reasoning_effort: effort,
        stream: false,
        messages: [{ role: 'user', content: 'hello' }],
      },
      upstreamSse:
        'data: {"type":"response.completed","response":{"id":"resp_effort","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}]}}\n\n',
    })
    assert.equal(response.status, 200, JSON.stringify(response.body))
    assert.equal(outbound.reasoning.effort, effort)
    assert.equal(finished.length, 1)
    assert.equal(finished[0].reasoning_effort, effort)
    assert.equal(finished[0].actual_reasoning_effort, effort)
  })
}

unixTest('API kernel gets translated current prompt or no request on translation failure', async () => {
  let output = 'Continue'
  const claudeTranslation = createTranslation(
    { get: () => ({ enabled: true }) },
    {
      envKey: 'fixture',
      fetchImpl: async (_, opts) => {
        assert.equal(JSON.parse(opts.body).messages[1].content, '继续')
        return Response.json({ choices: [{ message: { content: output }, finish_reason: 'stop' }] })
      },
    },
  )
  const body = {
    ...callerBody(),
    messages: [
      { role: 'user', content: '历史' },
      { role: 'assistant', content: 'ok' },
      { role: 'user', content: '继续' },
    ],
  }
  for (const body_policy of ['caller', 'persona']) {
    const { outbound, response } = await apiBackendHop({
      claudeTranslation,
      body: structuredClone(body),
      endpoint: { body_policy },
    })
    assert.equal(response.status, 200, JSON.stringify(response.body))
    assert.match(JSON.stringify(outbound.messages.at(-1)), /Continue/)
    assert.match(JSON.stringify(outbound.messages), /历史/)
  }
  assert.equal(claudeTranslation.publicConfig().stats.translated, 2)
  output = '继续'
  const { received, response } = await apiBackendHop({ claudeTranslation, body })
  assert.equal(response.status, 503)
  assert.equal(received, null)
})

unixTest('non-Anthropic API endpoints do not run Claude translation even with a Messages caller', async () => {
  let calls = 0
  const claudeTranslation = {
    enabled: true,
    async translate() {
      calls++
      throw new Error('unexpected')
    },
  }
  for (const protocol of ['openai', 'gemini']) {
    const body = { ...callerBody(), messages: [{ role: 'user', content: '继续' }] }
    const { picks } = await apiBackendHop({ body, claudeTranslation, endpoint: { protocol, kind: protocol } })
    assert.ok(picks.length > 0)
    assert.equal(calls, 0)
  }
})

unixTest('API replies convert visible text only, in a collected message and split SSE deltas', async () => {
  const claudeTranslation = createTranslation(
    { get: () => ({ enabled: true, mode: 's2t', translate_replies: true }) },
    { envKey: '' },
  )
  const events = [
    { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } },
    { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: '記憶' } },
    { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: '體與軟體' } },
    { type: 'content_block_stop', index: 0 },
    {
      type: 'content_block_start',
      index: 1,
      content_block: { type: 'tool_use', name: 'Read', id: 'toolu_abc', input: {} },
    },
    { type: 'content_block_delta', index: 1, delta: { type: 'input_json_delta', partial_json: '{"path":"軟體"}' } },
    { type: 'content_block_stop', index: 1 },
    { type: 'message_delta', delta: { stop_reason: 'tool_use' }, usage: { output_tokens: 7 } },
  ]
  const upstreamSse = completeAnthropicSse(
    events.map((x) => 'event: ' + x.type + '\ndata: ' + JSON.stringify(x) + '\n\n').join(''),
  )
  for (const stream of [false, true]) {
    const { response } = await apiBackendHop({ claudeTranslation, body: { ...callerBody(), stream }, upstreamSse })
    if (!stream) {
      assert.equal(response.body.content[0].text, '内存与软件')
      assert.equal(response.body.content[1].input.path, '軟體')
      assert.equal(response.body.usage.output_tokens, 7)
    } else {
      const data = response.stream
        .split('\n')
        .filter((line) => line.startsWith('data: '))
        .map((line) => JSON.parse(line.slice(6)))
      assert.equal(
        data
          .filter((x) => x.delta?.type === 'text_delta')
          .map((x) => x.delta.text)
          .join(''),
        '内存与软件',
      )
      assert.deepEqual(
        data.find((x) => x.delta?.type === 'input_json_delta'),
        events[5],
      )
      assert.equal(data.at(-1).type, 'message_stop')
    }
  }
})
