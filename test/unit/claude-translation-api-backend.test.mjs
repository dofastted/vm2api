import test, { beforeEach, afterEach } from 'node:test'
import { createTranslation } from '../../src/lib/translation/translate.mjs'
import assert from 'node:assert/strict'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import fs from 'node:fs'
import http from 'node:http'
import { EventEmitter } from 'node:events'
import os from 'node:os'
import path from 'node:path'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'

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

const unixTest = process.platform === 'win32' ? test.skip : test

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

unixTest('API kernel gets translated current prompt or no request on translation failure', async () => {
  let output = 'Continue'
  let policy = 'reject'
  const claudeTranslation = createTranslation(
    { get: () => ({ enabled: true, on_failure: policy }) },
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
  // forward policy: the original prompt reaches the kernel instead of a 503.
  policy = 'forward'
  const forwarded = createTranslation(
    { get: () => ({ enabled: true, on_failure: policy }) },
    {
      envKey: 'fixture',
      fetchImpl: async () => Response.json({ choices: [{ message: { content: '继续' }, finish_reason: 'stop' }] }),
    },
  )
  const degraded = await apiBackendHop({ claudeTranslation: forwarded, body: structuredClone(body) })
  assert.equal(degraded.response.status, 200, JSON.stringify(degraded.response.body))
  assert.match(JSON.stringify(degraded.outbound.messages.at(-1)), /继续/)
  assert.equal(forwarded.publicConfig().stats.degraded, 1)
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

unixTest('adaptive API request sends a single oversized original then resumes English', async () => {
  const input = '查'.repeat(64001)
  const calls = []
  const claudeTranslation = createTranslation(
    { get: () => ({ enabled: true, adaptive_prompt: true, split_prompt: true }) },
    {
      envKey: 'fixture',
      fetchImpl: async (_, opts) => {
        calls.push(JSON.parse(opts.body).messages[1].content)
        return Response.json({ choices: [{ message: { content: 'Continue.' }, finish_reason: 'stop' }] })
      },
    },
  )
  const messages = [{ role: 'user', content: input }]
  const send = () =>
    apiBackendHop({ claudeTranslation, body: { ...callerBody(), messages: structuredClone(messages) } })
  const first = await send()
  assert.equal(first.response.status, 200)
  const visible = (packet) =>
    packet.messages.map(({ role, content }) => {
      if (typeof content === 'string') return { role, content }
      const fields = content.map((block) => {
        assert.equal(block.type, 'text')
        return block.text
      })
      if (fields.length === 2)
        assert.equal(fields.shift(), '<system-reminder>\n' + CALLER_SYSTEM + '\n</system-reminder>')
      assert.equal(fields.length, 1)
      return { role, content: fields[0] }
    })
  assert.deepEqual(visible(first.outbound), messages)
  messages.push({ role: 'assistant', content: 'OK' }, { role: 'user', content: '继续' })
  const next = await send()
  assert.equal(next.response.status, 200)
  assert.deepEqual(visible(next.outbound), [...messages.slice(0, 2), { role: 'user', content: 'Continue.' }])
  assert.deepEqual(calls, ['继续'])
})
