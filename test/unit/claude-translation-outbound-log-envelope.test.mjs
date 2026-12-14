import test, { before, after } from 'node:test'
import { createTranslation } from '../../src/lib/translation/translate.mjs'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { ThinkingOwnerStore } from '../../src/lib/pool/thinking-owner.mjs'
import { activateFixture, seedEncryptedPackage } from '../fixtures/crag-license.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

let sharedThinkingTestDb = null

before(async () => {
  sharedThinkingTestDb = await openTestDatabase({ prefix: 'outbound_env' })
})

after(async () => {
  await sharedThinkingTestDb?.close()
  sharedThinkingTestDb = null
})

const unixTest = process.platform === 'win32' ? test.skip : test

async function fakeKernel({ health = {}, tool, finalBody } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-outbound-log-'))
  const runDir = path.join(root, 'vm-01', 'run')
  const homeDir = path.join(root, 'vm-01', 'cli-home')
  fs.mkdirSync(runDir, { recursive: true })
  fs.mkdirSync(homeDir, { recursive: true })
  const tokenFile = path.join(runDir, 'internal.token')
  fs.writeFileSync(tokenFile, 'internal-test\n', { mode: 0o600 })
  const socket = path.join(runDir, 'kernel.sock')
  const posted = []
  const requests = []
  let reportFinalHeaders = true
  const server = http.createServer(async (req, res) => {
    requests.push({ method: req.method, url: req.url, token: req.headers['x-kin-internal-token'] })
    if (req.url === '/internal/health') {
      res.setHeader('content-type', 'application/json')
      res.end(JSON.stringify({ ok: true, engine: 'rust', healthy: true, ready_slots: 4, ...health }))
      return
    }
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    posted.push(JSON.parse(Buffer.concat(chunks).toString('utf8')))
    res.setHeader('content-type', 'text/event-stream')
    const send = (event) => res.write(`event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`)
    if (reportFinalHeaders) {
      send({ type: 'kin_outbound_headers', headers: { accept: 'superseded-attempt' } })
      send({
        type: 'kin_outbound_headers',
        ...(finalBody ? { body: finalBody } : {}),
        headers: {
          accept: 'application/json, text/event-stream',
          'accept-encoding': 'gzip, br',
          'content-length': String(1000 + posted.length),
          authorization: 'Bearer must-not-be-logged',
        },
      })
    }
    send({
      type: 'message_start',
      message: {
        id: `msg_log_${posted.length}`,
        type: 'message',
        role: 'assistant',
        model: 'claude-haiku-4-5',
        content: [],
        usage: { input_tokens: 1, output_tokens: 0 },
      },
    })
    const issued = posted.length === 1 && tool
    if (issued) {
      send({ type: 'content_block_start', index: 0, content_block: { ...issued, input: {} } })
      const input = JSON.stringify(issued.input)
      for (const partial_json of [input.slice(0, 3), input.slice(3)]) {
        send({ type: 'content_block_delta', index: 0, delta: { type: 'input_json_delta', partial_json } })
      }
    } else {
      send({ type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } })
      send({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'ok' } })
    }
    send({ type: 'content_block_stop', index: 0 })
    send({
      type: 'message_delta',
      delta: { stop_reason: issued ? 'tool_use' : 'end_turn' },
      usage: { output_tokens: 1 },
    })
    send({ type: 'message_stop' })
    res.end()
  })
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(socket, resolve)
  })
  const vm = {
    id: 'vm-01',
    dataplane: 'wrap',
    runtime: { worker_socket: socket, kernel_socket: socket, worker_run_dir: runDir, worker_token_file: tokenFile },
  }
  return {
    root,
    posted,
    requests,
    setReportFinalHeaders(value) {
      reportFinalHeaders = value
    },
    selected: { vmId: 'vm-01', accountId: 'account-a', vm, exec: { vmId: 'vm-01', homeDir, vm } },
    async close() {
      await new Promise((resolve) => server.close(resolve))
      fs.rmSync(root, { recursive: true, force: true })
    },
  }
}

function fakeResponse() {
  const listeners = {}
  const writes = []
  return {
    writes,
    headersSent: false,
    statusCode: 200,
    on(event, fn) {
      listeners[event] = fn
    },
    once() {},
    off() {},
    setHeader() {},
    writeHead(status) {
      this.statusCode = status
      this.headersSent = true
    },
    write(chunk) {
      writes.push(String(chunk))
      return true
    },
    end(chunk) {
      if (chunk != null) writes.push(String(chunk))
    },
    finish() {
      listeners.finish?.()
    },
  }
}

function protocolHarness(
  kernel,
  routing = { compatibility: {}, failover: {} },
  interceptRules = [],
  admitCragInference,
) {
  const finished = []
  const preparedCandidates = []
  const handler = createHandleProtocol({
    claudeTranslation: kernel.claudeTranslation,
    admitCragInference,
    json: (res, status, body) => {
      res.statusCode = status
      res.setHeader('content-type', 'application/json')
      res.end(JSON.stringify(body))
      return status
    },
    writeSSEHeaders(res) {
      res.writeHead(200, { 'content-type': 'text/event-stream' })
    },
    readBody: async (req) => req.body,
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: interceptRules },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 5000, stream_idle_timeout_ms: 5000 },
      paths: { data: kernel.root, project: kernel.root },
    },
    requestLog: {
      start: () => ({ request_id: 'outbound-log', mode: 'debug', capture_outbound: true }),
      finish: (_ctx, extra) => finished.push(extra),
    },
    stickyRouter: { extractPoolKey: () => null, collectPoolKeys: () => [] },
    accountQuota: { ingestHeaders() {} },
    apiKeyStore: { acquire: () => ({ ok: true }), release() {} },
    apiScheduler: {},
    apiEndpointStore: {},
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfigPath: path.join(kernel.root, 'routing.json'),
    routingConfig: routing,
    groupsRepo: { rateMultiplier: () => 1 },
    thinkingOwners: new ThinkingOwnerStore({ db: sharedThinkingTestDb.db }),
    failoverRunner: {
      async run(opts) {
        preparedCandidates.push(structuredClone(kernel.selected.exec.workerStatus))
        const prepared = await opts.applyAttempt(opts.canonicalBody, kernel.selected)
        const hop = await opts.callAttempt({
          candidate: kernel.selected,
          body: prepared.body,
          attemptMeta: prepared.meta,
          deliveryMode: 'realtime',
          signal: new AbortController().signal,
          onCommit() {},
        })
        return { ...hop, accountId: kernel.selected.accountId, vmId: kernel.selected.vmId }
      },
    },
  })
  const request = (body) => ({
    method: 'POST',
    url: '/v1/messages',
    headers: { authorization: 'Bearer sk-vm-x', 'user-agent': 'claude-cli/2.1.304 (external, cli)' },
    apiKeyKind: 'managed',
    apiKeyRecord: { id: 'key-1' },
    body,
    once() {},
    off() {},
  })
  return { handler, finished, preparedCandidates, request }
}

const ordinaryHealth = { runtime_variant: 'cli-node', capabilities: [] }

const publicCwd = '/synthetic/public-cwd-must-not-win'

async function protocolKernelFixture(
  t,
  { health, staleHealth, preset = 'official_full', interceptRules, tool, claudeTranslation },
) {
  const kernel = await fakeKernel({ health, tool })
  kernel.claudeTranslation = claudeTranslation
  const previous = process.env.KIN_KERNEL_BIN
  t.after(async () => {
    if (previous === undefined) delete process.env.KIN_KERNEL_BIN
    else process.env.KIN_KERNEL_BIN = previous
    await kernel.close()
  })
  if (health.runtime_variant === 'crag-v2') {
    seedEncryptedPackage(kernel.root)
    activateFixture(kernel.root, kernel.selected.vm)
    kernel.selected.exec.projectRoot = kernel.root
  }
  process.env.KIN_KERNEL_BIN = path.join(kernel.root, 'kin-kernel')
  kernel.setReportFinalHeaders(false)
  kernel.selected.exec.workerStatus = structuredClone(staleHealth)
  fs.writeFileSync(path.join(kernel.root, 'vm-01', 'run', 'kernel.json'), JSON.stringify(staleHealth))
  const routing = {
    inference: { engine: 'rust', health_ttl_ms: 0 },
    compatibility: {
      persona_preset: preset,
      crag_persona_preset: preset,
      overlay_preset: 'off',
      persona_env_presets: { [preset]: false },
    },
    failover: {},
  }
  fs.writeFileSync(path.join(kernel.root, 'routing.json'), JSON.stringify(routing))
  const { handler, finished, preparedCandidates, request } = protocolHarness(kernel, routing, interceptRules)
  return {
    async send(
      body,
      candidateHealth = staleHealth,
      { protocol = 'anthropic.messages', headers = {}, status = 200, keyId = 'key-1' } = {},
    ) {
      kernel.selected.exec.workerStatus = structuredClone(candidateHealth)
      const postedBefore = kernel.posted.length
      const finishedBefore = finished.length
      const requestsBefore = kernel.requests.length
      const response = fakeResponse()
      const req = request(body)
      req.apiKeyRecord.id = keyId
      Object.assign(req.headers, headers)
      if (protocol === 'openai.responses') req.url = '/v1/responses'
      if (protocol === 'openai.chat') req.url = '/v1/chat/completions'
      await handler.handleProtocol(req, response, protocol, req.url)
      response.finish()
      assert.equal(response.statusCode, status, response.writes.join(''))
      if (status !== 200) {
        assert.equal(kernel.posted.length, postedBefore)
        return JSON.parse(response.writes.join(''))
      }
      assert.deepEqual(preparedCandidates.at(-1), candidateHealth)
      assert.equal(kernel.posted.length, postedBefore + 1)
      assert.equal(finished.length, finishedBefore + 1)
      const requests = kernel.requests.slice(requestsBefore)
      assert.deepEqual(
        requests.map(({ method, url }) => ({ method, url })),
        [
          { method: 'GET', url: '/internal/health' },
          { method: 'POST', url: '/internal/v1/messages' },
        ],
      )
      assert.equal(requests[1].token, 'internal-test')
      const envelope = kernel.posted.at(-1)
      const extra = finished.at(-1)
      assert.deepEqual(JSON.parse(JSON.stringify(extra.outbound_body)), envelope.body)
      assert.deepEqual(extra.worker_envelope_headers, envelope.headers ?? null)
      assert.equal(Object.hasOwn(envelope.body, 'caller_cwd'), false)
      assert.equal(Object.hasOwn(extra, 'caller_cwd'), false)
      assert.equal(Object.hasOwn(extra.outbound_body, 'caller_cwd'), false)
      assert.equal(JSON.stringify(envelope).includes(publicCwd), false)
      assert.equal(JSON.stringify(extra.outbound_body).includes(publicCwd), false)
      return { envelope, extra, publicBody: response.writes.join('') }
    },
  }
}

unixTest('slot receives only the translated current text across protocols', async (t) => {
  let output = 'Continue'
  const claudeTranslation = createTranslation(
    { get: () => ({ enabled: true, on_failure: 'reject' }) },
    {
      envKey: 'fixture',
      fetchImpl: async (_, opts) => {
        assert.equal(JSON.parse(opts.body).messages[1].content, '继续')
        return Response.json({ choices: [{ message: { content: output }, finish_reason: 'stop' }] })
      },
    },
  )
  const fixture = await protocolKernelFixture(t, {
    health: ordinaryHealth,
    staleHealth: ordinaryHealth,
    claudeTranslation,
  })
  const messages = [
    { role: 'user', content: '历史' },
    { role: 'assistant', content: 'ok' },
    { role: 'user', content: '继续' },
  ]
  const base = { model: 'claude-sonnet-5-5', stream: true, max_tokens: 1024 }
  for (const protocol of ['anthropic.messages', 'openai.chat', 'openai.responses']) {
    const body = protocol === 'openai.responses' ? { ...base, input: messages } : { ...base, messages }
    const { envelope, extra } = await fixture.send(structuredClone(body), ordinaryHealth, { protocol })
    assert.match(JSON.stringify(envelope.body.messages.at(-1)), /Continue/)
    assert.match(JSON.stringify(envelope.body.messages), /历史/)
    assert.equal(extra.hop_meta.translation.status, 'translated')
  }
  const ordinary = await fixture.send({ ...base, messages, stream: false })
  assert.match(JSON.stringify(ordinary.envelope.body.messages.at(-1)), /Continue/)
  assert.doesNotMatch(JSON.stringify(ordinary.envelope.body.messages.at(-1)), /继续/)
  assert.equal(claudeTranslation.publicConfig().stats.translated, 4)
  output = '继续'
  await fixture.send({ ...base, messages }, ordinaryHealth, { status: 503 })
})

unixTest(
  'optional reverse translation runs before public stream encoding and leaves historical inputs alone',
  async (t) => {
    const seen = []
    const claudeTranslation = createTranslation(
      { get: () => ({ enabled: true, translate_replies: true }) },
      {
        envKey: 'fixture',
        fetchImpl: async (_, opts) => {
          const [system, user] = JSON.parse(opts.body).messages
          // The current prompt goes to English; replies go to Chinese.
          if (/into natural English/.test(system.content))
            return Response.json({ choices: [{ message: { content: 'Continue' }, finish_reason: 'stop' }] })
          seen.push(user.content)
          return Response.json({ choices: [{ message: { content: '好的' }, finish_reason: 'stop' }] })
        },
      },
    )
    const fixture = await protocolKernelFixture(t, {
      health: ordinaryHealth,
      staleHealth: ordinaryHealth,
      claudeTranslation,
    })
    const messages = [
      { role: 'user', content: '历史' },
      { role: 'assistant', content: '原样' },
      { role: 'user', content: '继续' },
    ]
    for (const protocol of ['anthropic.messages', 'openai.chat', 'openai.responses']) {
      for (const stream of [true, false]) {
        const base = { model: 'claude-sonnet-5-5', stream, max_tokens: 1024 }
        const body = protocol === 'openai.responses' ? { ...base, input: messages } : { ...base, messages }
        const { envelope, publicBody } = await fixture.send(structuredClone(body), ordinaryHealth, { protocol })
        assert.match(JSON.stringify(envelope.body.messages), /原样/)
        assert.match(JSON.stringify(envelope.body.messages.at(-1)), /Continue/)
        assert.match(publicBody, /好的/, protocol + ' stream=' + stream + ' ' + publicBody.slice(0, 300))
        assert.match(publicBody, /vm2api:en/, protocol + ' stream=' + stream)
        assert.match(publicBody, /ok/, protocol + ' stream=' + stream)
      }
    }
    assert.deepEqual(seen, Array(6).fill('ok'))
  },
)

unixTest('adaptive kernel request discards a truncated draft and preserves the next turn', async (t) => {
  const calls = []
  const claudeTranslation = createTranslation(
    { get: () => ({ enabled: true, adaptive_prompt: true, split_prompt: true }) },
    {
      envKey: 'fixture',
      fetchImpl: async (_, opts) => {
        calls.push(JSON.parse(opts.body).messages[1].content)
        return Response.json({
          choices: [
            {
              message: { content: calls.length === 1 ? 'Draft.' : 'Continue.' },
              finish_reason: calls.length === 1 ? 'length' : 'stop',
            },
          ],
        })
      },
    },
  )
  const fixture = await protocolKernelFixture(t, {
    health: ordinaryHealth,
    staleHealth: ordinaryHealth,
    claudeTranslation,
  })
  const messages = [{ role: 'user', content: '检查' }]
  const send = (stream) =>
    fixture.send(
      { model: 'claude-sonnet-5-5', stream, max_tokens: 1024, messages: structuredClone(messages) },
      ordinaryHealth,
    )
  const first = await send(true)
  assert.equal(first.extra.hop_meta.translation.status, 'degraded')
  assert.doesNotMatch(JSON.stringify(first.envelope.body.messages), /Draft|vm2api:/)
  messages.push({ role: 'assistant', content: 'OK' }, { role: 'user', content: '继续' })
  const next = await send(false)
  const packet = JSON.stringify(next.envelope.body.messages)
  assert.equal(packet.split('检查').length, 2)
  assert.equal(packet.split('Continue.').length, 2)
  assert.doesNotMatch(packet, /继续|Draft|vm2api:/)
  assert.deepEqual(calls, ['检查', '继续'])
})
