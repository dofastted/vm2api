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
import { CRS_OFFICIAL_CLI_SYSTEM } from '../../src/lib/identity/crs-persona.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

let sharedThinkingTestDb = null
before(async () => {
  sharedThinkingTestDb = await openTestDatabase({ prefix: 'outbound_env' })
})
after(async () => {
  await sharedThinkingTestDb?.close()
  sharedThinkingTestDb = null
})

// Unix socket 在 Windows 上不可用，和 go-worker-client.test.mjs 的 unixTest 保持一致。
const unixTest = process.platform === 'win32' ? test.skip : test

/**
 * 假槽位 kernel：/internal/health 报告就绪，推理路由记下收到的 envelope 并回一段完整 SSE。
 * Body remains the worker envelope; headers must come from the CLI send boundary.
 */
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

unixTest('public JSON and SSE requests reject before worker POST, then resume when admission recovers', async (t) => {
  const kernel = await fakeKernel({ health: { runtime_variant: 'crag-v2', ready_slots: 1 } })
  const previous = process.env.KIN_KERNEL_BIN
  t.after(async () => {
    if (previous === undefined) delete process.env.KIN_KERNEL_BIN
    else process.env.KIN_KERNEL_BIN = previous
    await kernel.close()
  })
  process.env.KIN_KERNEL_BIN = path.join(kernel.root, 'kin-kernel')
  seedEncryptedPackage(kernel.root)
  activateFixture(kernel.root, kernel.selected.vm)
  kernel.selected.exec.projectRoot = kernel.root
  const code = 'license_crag_host_over_quota'
  let overQuota = true
  const { handler } = protocolHarness(kernel, { inference: { engine: 'rust' }, failover: {} }, [], () =>
    overQuota
      ? {
          ok: false,
          status: 403,
          terminalState: 'rejected',
          upstreamExecutions: 0,
          committed: false,
          body: { type: 'error', error: { type: 'permission_error', code, message: 'CRAG host capacity exceeded' } },
        }
      : null,
  )
  const server = http.createServer(async (req, res) => {
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    req.body = JSON.parse(Buffer.concat(chunks))
    req.apiKeyKind = 'managed'
    req.apiKeyRecord = { id: 'key-1' }
    await handler.handleProtocol(req, res, 'anthropic.messages', '/v1/messages')
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  t.after(() => new Promise((resolve) => server.close(resolve)))
  const send = (stream) =>
    fetch(`http://127.0.0.1:${server.address().port}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'user-agent': 'claude-cli/2.1.304 (external, cli)' },
      body: JSON.stringify({
        model: 'claude-haiku-4-5',
        max_tokens: 32,
        stream,
        messages: [{ role: 'user', content: 'pong' }],
      }),
    })
  for (const stream of [false, true]) {
    const response = await send(stream)
    assert.equal(response.status, 403)
    assert.equal((await response.json()).error.code, code)
  }
  assert.equal(kernel.posted.length, 0)
  overQuota = false
  for (const stream of [false, true]) {
    const response = await send(stream)
    assert.equal(response.status, 200)
    assert.match(await response.text(), /message/)
  }
  assert.equal(kernel.posted.length, 2)
})

unixTest('debug log uses final CLI headers, hides internal events and never substitutes envelope headers', async () => {
  const kernel = await fakeKernel({ health: { runtime_variant: 'cli-node', dataplane: 'wrap' } })
  const { handler, finished, request } = protocolHarness(kernel, {
    inference: { dataplane: 'wrap', health_ttl_ms: 0 },
    compatibility: {},
    failover: {},
  })
  // 路由只检查宿主 kernel 路径非空才放行这一跳；真正接请求的是上面的假 kernel socket。
  const prevKernelBin = process.env.KIN_KERNEL_BIN
  process.env.KIN_KERNEL_BIN = path.join(kernel.root, 'kin-kernel')
  try {
    // 非流式走 streamAndAssembleClaudeMessage，流式走 dispatchStreamInference，两条路都要记 envelope。
    for (const stream of [false, true, false, true]) {
      kernel.setReportFinalHeaders(finished.length < 2)
      const res = fakeResponse()
      await handler.handleProtocol(
        request({ model: 'claude-haiku-4-5', stream, max_tokens: 64, messages: [{ role: 'user', content: 'hi' }] }),
        res,
        'anthropic.messages',
        '/v1/messages',
      )
      res.finish()
      assert.equal(res.writes.join('').includes('kin_outbound_headers'), false)
      assert.equal(res.writes.join('').includes('must-not-be-logged'), false)
    }
    assert.equal(
      kernel.posted.length,
      4,
      JSON.stringify(finished.map((f) => [f.status, f.error_code, f.error_message])),
    )
    assert.equal(finished.length, 4)
    for (const [i, extra] of finished.entries()) {
      const sent = kernel.posted[i]
      assert.deepEqual(JSON.parse(JSON.stringify(extra.outbound_body)), sent.body)
      // cli-hop 在固定 official_full 模式下清空 outbound_body.system，交由 cli-node 按 envelope.prompt_spec 渲染 2.1.321。
      assert.ok(Array.isArray(extra.outbound_body.betas))
      assert.equal(extra.outbound_body.system, undefined)
      assert.equal(sent.prompt_spec?.mode, 'official_full')
      assert.equal(sent.prompt_spec?.passthrough, false)
      assert.deepEqual(sent.prompt_spec?.caller_system, { policy: 'replace', strip_official_identity: true })
      assert.deepEqual(extra.worker_envelope_headers, sent.headers)
      if (i < 2) {
        assert.deepEqual(extra.outbound_headers, {
          accept: 'application/json, text/event-stream',
          'accept-encoding': 'gzip, br',
          'content-length': String(1001 + i),
          authorization: '***REDACTED***',
        })
        assert.equal(extra.outbound_headers_source, 'cli_final')
      } else {
        assert.equal(extra.outbound_headers, null)
        assert.equal(extra.outbound_headers_source, 'unavailable')
      }
    }
  } finally {
    if (prevKernelBin === undefined) delete process.env.KIN_KERNEL_BIN
    else process.env.KIN_KERNEL_BIN = prevKernelBin
    await kernel.close()
  }
})

const printCapabilities = ['prompt_append', 'prompt_replace', 'model_directive', 'caller_cwd']
const printHealth = { runtime_variant: 'crag-v2', capabilities: printCapabilities }
const ordinaryHealth = { runtime_variant: 'cli-node', capabilities: [] }
const trustedCwd = '/synthetic/trusted-workspace'
const publicCwd = '/synthetic/public-cwd-must-not-win'
const cwdTag = (cwd) => `<cwd>\n${cwd}\n</cwd>`
// The public handler relocates a non Claude Code caller's system (these
// fixtures do not send official Claude Code headers) to the head of the first
// user message before any hop renders (third-party-system.mjs). A valid <cwd>
// declaration still becomes caller_cwd and is not relocated with the text.
//
// What is left in `system` after that relocation is only the official CLI
// identity line the gateway itself injects. Since #1731 that placeholder is
// dropped instead of forwarded as crag_prompt: the CRAG kernel *is* the
// official CLI and already carries that identity, so sending it again only
// bills Extra Usage (crag-whitelist-automode.test.mjs covers the unit side).
// Both presets collapse to the same thing -- 'replace' would have replaced the
// kernel identity with that very same line -- so no prompt reaches CRAG here.
function assertIdentityPlaceholderOmitted(envelope) {
  assert.equal(Object.hasOwn(envelope.body, 'crag_prompt'), false)
  assert.equal(Object.hasOwn(envelope.body, 'system'), false)
  assert.equal(JSON.stringify(envelope.body).includes(CRS_OFFICIAL_CLI_SYSTEM), false)
}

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

unixTest('native CRAG receives caller tool names and structured system cache blocks', async (t) => {
  const fixture = await protocolKernelFixture(t, {
    health: {
      ...printHealth,
      capabilities: [...printCapabilities, 'generation_controls_v3', 'system_text_cache_v3', 'linux_tui_native_queue'],
    },
    staleHealth: ordinaryHealth,
  })
  const anchor = { type: 'ephemeral', ttl: '1h' }
  const system = [
    { type: 'text', text: 'Policy alpha', cache_control: anchor },
    { type: 'text', text: 'Policy beta', cache_control: anchor },
    { type: 'text', text: 'Supplementary policy' },
  ]
  const tools = ['lookup', 'mcp__lookup', 'mcp_legacy'].map((name) => ({
    name,
    input_schema: { type: 'object' },
  }))
  const messages = [
    { role: 'user', content: [{ type: 'text', text: 'Look up the entry' }] },
    { role: 'assistant', content: [{ type: 'tool_use', id: 'toolu_fixture', name: 'lookup', input: {} }] },
    {
      role: 'user',
      content: [
        { type: 'tool_result', tool_use_id: 'toolu_fixture', content: 'result' },
        { type: 'text', text: 'Summarize it', cache_control: { type: 'ephemeral' } },
      ],
    },
  ]
  const { envelope, extra } = await fixture.send({
    model: 'claude-sonnet-5-5',
    max_tokens: 32000,
    stream: true,
    system,
    tools,
    messages,
    tool_choice: { type: 'auto' },
  })
  assert.equal(Object.hasOwn(envelope, 'headers'), false)
  assert.equal(extra.worker_envelope_headers, null)
  // failover.eager_tool_streaming defaults on, so the gateway marks every custom
  // tool before the hop and the CRAG whitelist passes the key through
  // (CUSTOM_TOOL_KEYS). Caller tool names and schemas are otherwise untouched.
  assert.deepEqual(
    envelope.body.tools,
    tools.map((tool) => ({ ...tool, eager_input_streaming: true })),
  )
  // The structured caller blocks keep their cache markers at the head of the first user turn.
  // With system_text_cache_v3 the identity line would have ridden in `system` to be
  // cached; #1731 omits it there too, so neither channel carries it.
  assertIdentityPlaceholderOmitted(envelope)
  // Omitted caller TTLs are filled from the request's resolved cache TTL (1h here,
  // taken from the caller's own system anchors) before the hop renders; explicit
  // caller values are kept as-is.
  const fillTtl = (block) =>
    block.cache_control && block.cache_control.ttl === undefined
      ? { ...block, cache_control: { ...block.cache_control, ttl: '1h' } }
      : block
  const wrapReminder = (block) => ({ ...block, text: `<system-reminder>\n${block.text}\n</system-reminder>` })
  assert.deepEqual(envelope.body.messages, [
    { ...messages[0], content: [...system.map(wrapReminder), ...messages[0].content].map(fillTtl) },
    ...messages.slice(1).map((message) => ({ ...message, content: message.content.map(fillTtl) })),
  ])
  assert.deepEqual(envelope.body.tool_choice, { type: 'auto' })
  assert.equal(envelope.body.max_tokens, 32000)
})

unixTest('zero CRAG sends mixed Responses tools and structured system to the capable worker', async (t) => {
  const fixture = await protocolKernelFixture(t, {
    health: {
      ...printHealth,
      capabilities: [
        ...printCapabilities,
        'generation_controls_v3',
        'provider_managed_tools_v1',
        'linux_tui_native_queue',
      ],
    },
    staleHealth: ordinaryHealth,
    preset: 'zero',
  })
  const search = { type: 'web_search_20260209', name: 'web_search', max_uses: 2, allowed_domains: ['example.org'] }
  const { envelope } = await fixture.send(
    {
      model: 'claude-sonnet-5-5',
      instructions: 'Caller policy',
      input: 'Sample',
      tools: [
        ...Array.from({ length: 47 }, (_, index) => ({
          type: 'function',
          name: `client_${index}`,
          parameters: { type: 'object' },
        })),
        search,
      ],
    },
    ordinaryHealth,
    { protocol: 'openai.responses' },
  )
  assert.equal(Object.hasOwn(envelope, 'headers'), false)
  assert.equal(envelope.body.tools.length, 48)
  assert.deepEqual(envelope.body.tools[47], search)
  // Mode 3 (zero) preserves caller system verbatim in system[] without relocating to messages[0]
  // or injecting an official identity placeholder.
  assert.deepEqual(envelope.body.system, [{ type: 'text', text: 'Caller policy' }])
  assert.deepEqual(envelope.body.messages[0].content[0], { type: 'text', text: 'Sample' })
  assert.equal(envelope.body.crag_prompt, undefined)
})

for (const runtime of ['crag-v2', 'cli-node']) {
  unixTest(`Three protocol entrances send structured tool continuation before ${runtime} dispatch`, async (t) => {
    const health =
      runtime === 'crag-v2'
        ? { ...printHealth, capabilities: [...printCapabilities, 'generation_controls_v3', 'system_text_cache_v3'] }
        : ordinaryHealth
    const fixture = await protocolKernelFixture(t, { health, staleHealth: ordinaryHealth })
    const { envelope } = await fixture.send(
      {
        model: 'claude-sonnet-5-5',
        max_output_tokens: 32000,
        instructions: 'Caller policy',
        input: [
          { type: 'message', role: 'user', content: [{ type: 'input_text', text: 'Find it' }] },
          {
            type: 'additional_tools',
            role: 'developer',
            tools: [{ type: 'function', name: 'fixture_lookup', parameters: { type: 'object' } }],
          },
          {
            type: 'function_call',
            id: 'fc_different',
            call_id: 'call_existing',
            name: 'fixture_lookup',
            arguments: '{"file":"sample"}',
          },
          { type: 'function_call_output', call_id: 'call_existing', output: 'Here it is' },
        ],
      },
      ordinaryHealth,
      { protocol: 'openai.responses', headers: { 'user-agent': 'codex_cli_rs/0.0.0' } },
    )
    const expectedName = runtime === 'crag-v2' ? 'fixture_lookup' : 'mcp__fixture_lookup'
    assert.equal(envelope.body.tools[0].name, expectedName)
    assert.deepEqual(envelope.body.tools[0].input_schema, { type: 'object' })
    assert.equal(envelope.body.max_tokens, 32000)
    assert.equal(envelope.body.input, undefined)
    const blocks = envelope.body.messages.flatMap((message) => message.content)
    assert.deepEqual(
      blocks.find((block) => block.type === 'tool_use'),
      {
        type: 'tool_use',
        id: 'call_existing',
        name: expectedName,
        input: { file: 'sample' },
      },
    )
    const result = blocks.find((block) => block.type === 'tool_result')
    assert.equal(result.tool_use_id, 'call_existing')
    assert.deepEqual(result.content, [{ type: 'text', text: 'Here it is' }])

    const messages = [
      { role: 'user', content: 'Find it' },
      {
        role: 'assistant',
        content: null,
        tool_calls: [
          {
            type: 'function',
            id: 'call_existing',
            function: { name: 'fixture_lookup', arguments: '{"file":"sample"}' },
          },
        ],
      },
      { role: 'tool', tool_call_id: 'call_existing', content: 'Here it is' },
    ]
    const tools = [{ type: 'function', function: { name: 'fixture_lookup', parameters: { type: 'object' } } }]
    for (const protocol of ['anthropic.messages', 'openai.chat']) {
      const { envelope: converted } = await fixture.send(
        { model: 'claude-sonnet-5-5', max_tokens: 32000, messages, tools },
        ordinaryHealth,
        { protocol },
      )
      const name = converted.body.tools[0].name
      assert.match(name, /^(mcp__)?fixture_lookup$/)
      assert.deepEqual(converted.body.tools[0].input_schema, { type: 'object' })
      assert.ok(converted.body.messages.every((message) => message.role !== 'tool' && !message.tool_calls))
      const history = converted.body.messages.flatMap((message) => message.content)
      assert.deepEqual(
        history.find((block) => block.type === 'tool_use'),
        { ...blocks.find((block) => block.type === 'tool_use'), name },
      )
      assert.equal(history.find((block) => block.type === 'tool_result')?.tool_use_id, 'call_existing')
    }
    const invalid = await fixture.send(
      { model: 'claude-sonnet-5-5', messages: messages.slice(0, 2), tools },
      ordinaryHealth,
      { status: 400 },
    )
    assert.equal(invalid.error.code, 'invalid_messages_conversion')
    assert.equal(invalid.error.param, 'messages[1].tool_calls[0].id')
  })
}

function cwdRequest(stream, fields = {}) {
  return {
    model: 'claude-haiku-4-5',
    stream,
    max_tokens: 64,
    caller_cwd: publicCwd,
    messages: [{ role: 'user', content: 'hi' }],
    ...fields,
  }
}

for (const stream of [false, true]) {
  for (const [preset, mode] of [
    ['official_full', 'append'],
    ['zero', 'replace'],
  ]) {
    unixTest(
      `public handler ${stream ? 'stream' : 'nonstream'}: live CRAG overrides ordinary candidate (${mode})`,
      async (t) => {
        const fixture = await protocolKernelFixture(t, { health: printHealth, staleHealth: ordinaryHealth, preset })
        const { envelope, extra } = await fixture.send(
          cwdRequest(stream, {
            system: `${cwdTag(trustedCwd)}\ncaller guidance`,
          }),
        )
        assert.equal(envelope.caller_cwd, trustedCwd)
        if (preset === 'zero') {
          // Mode 3 (zero) never relocates caller system into messages[0]; legacy CRAG carries it via crag_prompt replace.
          assert.deepEqual(envelope.body.crag_prompt, { mode: 'replace', text: 'caller guidance' })
          assert.deepEqual(envelope.body.messages[0].content[0], { type: 'text', text: 'hi' })
        } else {
          assertIdentityPlaceholderOmitted(envelope)
          assert.deepEqual(envelope.body.messages[0].content[0], {
            type: 'text',
            text: '<system-reminder>\ncaller guidance\n</system-reminder>',
          })
        }
        assert.equal(envelope.body.crag_model.id, 'claude-haiku-4-5-20251001')
        assert.equal(JSON.stringify(envelope.body).includes(trustedCwd), false)
        assert.equal(JSON.stringify(extra.outbound_body).includes(trustedCwd), false)
        assert.equal(extra.official_cc_inference, 'crag-print')
        assert.equal(extra.crag_print.prompt_mode, preset === 'zero' ? 'replace' : 'default')
      },
    )

    unixTest(
      `public handler ${stream ? 'stream' : 'nonstream'}: CRAG preserves same-cwd lifted history (${mode})`,
      async (t) => {
        const fixture = await protocolKernelFixture(t, { health: printHealth, staleHealth: ordinaryHealth, preset })
        const history = `historical instructions\n${cwdTag(trustedCwd)}\nkeep this history verbatim`
        const { envelope, extra } = await fixture.send(
          cwdRequest(stream, {
            system: `${cwdTag(trustedCwd)}\ncaller guidance`,
            messages: [
              { role: 'system', content: history },
              { role: 'user', content: 'hi' },
            ],
          }),
        )
        assert.equal(envelope.caller_cwd, trustedCwd)
        if (preset === 'zero') {
          // Mode 3 (zero) never relocates caller system (including lifted role=system history) into messages[0];
          // legacy CRAG receives the caller system verbatim via crag_prompt replace, keeping history's <cwd> intact.
          assert.deepEqual(envelope.body.crag_prompt, { mode: 'replace', text: `caller guidance\n\n${history}` })
          assert.deepEqual(
            envelope.body.messages[0].content.slice(0, 1).map((block) => block.text),
            ['hi'],
          )
          assert.deepEqual(extra.outbound_body.crag_prompt.text, `caller guidance\n\n${history}`)
        } else {
          assertIdentityPlaceholderOmitted(envelope)
          // The declaration leaves with caller_cwd; the lifted history keeps its own copy wrapped in <system-reminder>.
          const wrappedHistory = `<system-reminder>\n${history}\n</system-reminder>`
          assert.deepEqual(
            envelope.body.messages[0].content.slice(0, 2).map((block) => block.text),
            ['<system-reminder>\ncaller guidance\n</system-reminder>', wrappedHistory],
          )
          assert.deepEqual(extra.outbound_body.messages[0].content[1].text, wrappedHistory)
        }
        assert.equal(JSON.stringify(envelope.body).split(trustedCwd).length - 1, 1)
        assert.equal(Object.hasOwn(envelope.body, 'system'), false)
        assert.equal(
          envelope.body.messages.some((message) => message.role === 'system'),
          false,
        )
      },
    )

    unixTest(
      `public handler ${stream ? 'stream' : 'nonstream'}: old native CRAG omits unsupported fields (${mode})`,
      async (t) => {
        const fixture = await protocolKernelFixture(t, {
          health: { runtime_variant: 'crag-v2', capabilities: [] },
          staleHealth: printHealth,
          preset,
        })
        const { envelope, extra } = await fixture.send(
          cwdRequest(stream, {
            system: `${cwdTag(trustedCwd)}\ncaller guidance`,
          }),
        )
        assert.equal(extra.official_cc_inference, 'crag-print')
        assert.equal(extra.crag_print.prompt_mode, 'default')
        assert.equal(Object.hasOwn(envelope, 'caller_cwd'), false)
        for (const body of [envelope.body, extra.outbound_body]) {
          assert.equal(Object.hasOwn(body, 'crag_prompt'), false)
          assert.equal(Object.hasOwn(body, 'crag_model'), false)
          assert.equal(Object.hasOwn(body, 'system'), false)
          assert.equal(JSON.stringify(body).includes(trustedCwd), false)
        }
      },
    )
  }

  unixTest(
    `public handler ${stream ? 'stream' : 'nonstream'}: live ordinary overrides CRAG candidate without changing its body`,
    async (t) => {
      const fixture = await protocolKernelFixture(t, {
        health: ordinaryHealth,
        staleHealth: printHealth,
        preset: 'zero',
      })
      const body = cwdRequest(stream, { system: `${cwdTag(trustedCwd)}\ncaller guidance` })
      const baseline = await fixture.send(structuredClone(body), ordinaryHealth)
      const stale = await fixture.send(structuredClone(body))
      for (const { envelope, extra } of [baseline, stale]) {
        assert.equal(Object.hasOwn(envelope, 'caller_cwd'), false)
        assert.equal(Object.hasOwn(envelope.body, 'crag_prompt'), false)
        assert.equal(Object.hasOwn(envelope.body, 'crag_model'), false)
        assert.equal(extra.official_cc_inference, 'cli-hop')
        assert.equal(Object.hasOwn(extra, 'crag_print'), false)
        // cli-node Mode 3 (zero) preserves caller system verbatim in system[] (never relocated into messages[0]).
        assert.equal(envelope.body.system[1].text, `${cwdTag(trustedCwd)}\ncaller guidance`)
        assert.equal(envelope.body.messages[0].content[0].text, 'hi')
      }
      const stableSystem = ({ envelope }) => {
        const [billing, ...system] = envelope.body.system
        const promptId = /\bcc_prompt_id=[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12};/
        assert.match(billing.text, promptId)
        return [{ ...billing, text: billing.text.replace(promptId, 'cc_prompt_id=<per-request>;') }, ...system]
      }
      assert.deepEqual(stableSystem(stale), stableSystem(baseline))
      assert.deepEqual(stale.envelope.body.messages, baseline.envelope.body.messages)
      assert.equal(stale.envelope.body.model, baseline.envelope.body.model)
      assert.deepEqual(stale.envelope.body.betas, baseline.envelope.body.betas)
    },
  )

  for (const [name, fields, preserved] of [
    ['absent system', {}, null],
    ['no declaration', { system: 'caller guidance' }, 'caller guidance'],
    ['inline declaration', { system: `<cwd>${trustedCwd}</cwd>\ncaller guidance` }, `<cwd>${trustedCwd}</cwd>`],
    ['relative path', { system: `${cwdTag('synthetic/relative')}\ncaller guidance` }, cwdTag('synthetic/relative')],
    ['duplicate declarations', { system: `${cwdTag(trustedCwd)}\n${cwdTag(trustedCwd)}` }, cwdTag(trustedCwd)],
    [
      'split declaration',
      {
        system: [
          { type: 'text', text: `<cwd>\n${trustedCwd}` },
          { type: 'text', text: '</cwd>\ncaller guidance' },
        ],
      },
      'caller guidance',
    ],
    [
      'lifted history only',
      {
        messages: [
          { role: 'system', content: `historical instructions\n${cwdTag(trustedCwd)}` },
          { role: 'user', content: 'hi' },
        ],
      },
      cwdTag(trustedCwd),
    ],
    ['user message only', { messages: [{ role: 'user', content: cwdTag(trustedCwd) }] }, null],
  ]) {
    unixTest(
      `public handler ${stream ? 'stream' : 'nonstream'}: CRAG does not infer cwd from ${name} or public caller_cwd`,
      async (t) => {
        const fixture = await protocolKernelFixture(t, { health: printHealth, staleHealth: ordinaryHealth })
        const { envelope, extra } = await fixture.send(cwdRequest(stream, fields))
        assert.equal(extra.official_cc_inference, 'crag-print')
        assert.equal(Object.hasOwn(envelope, 'caller_cwd'), false)
        assertIdentityPlaceholderOmitted(envelope)
        // A preserved declaration stays as text in the relocated history either way.
        if (preserved) {
          assert.ok(envelope.body.messages[0].content.some((block) => block.text?.includes(preserved)))
        }
      },
    )
  }
}

for (const phase of ['before_convert', 'before_upstream']) {
  unixTest(`CRAG does not extract or remove declarations from ${phase} replacement blocks`, async (t) => {
    const replacementText = `${cwdTag(trustedCwd)}\nreplacement guidance`
    const replacement = cwdRequest(false, { system: [{ type: 'text', text: replacementText }] })
    const fixture = await protocolKernelFixture(t, {
      health: printHealth,
      staleHealth: ordinaryHealth,
      interceptRules: [{ phase, action: { replace_body_json: replacement } }],
    })
    const original = cwdRequest(false, { system: [{ type: 'text', text: replacementText }] })
    for (const [body, expectedCwd] of [
      [original, trustedCwd],
      [cwdRequest(false), undefined],
    ]) {
      const { envelope } = await fixture.send(body)
      assert.equal(envelope.caller_cwd, expectedCwd)
      assertIdentityPlaceholderOmitted(envelope)
      assert.equal(
        envelope.body.messages[0].content[0].text,
        `<system-reminder>\n${replacementText}\n</system-reminder>`,
      )
    }
  })
}

for (const stream of [false, true]) {
  unixTest(
    `CRAG print replays public ${stream ? 'SSE' : 'JSON'} tool history after client normalization`,
    async (t) => {
      const tool = {
        type: 'tool_use',
        id: 'call-issued',
        name: 'lookup',
        input: { term: 'item' },
        caller: { type: 'direct' },
        extension: { trace: 'one' },
      }
      const fixture = await protocolKernelFixture(t, {
        health: {
          ...printHealth,
          capabilities: [...printCapabilities, 'generation_controls_v3', 'system_text_cache_v3'],
        },
        staleHealth: ordinaryHealth,
        tool: stream ? tool : { ...tool, extension: { trace: 'upstream-only' } },
        interceptRules: stream
          ? []
          : [
              {
                phase: 'before_client',
                action: {
                  replace_body_json: { type: 'message', role: 'assistant', content: [tool], stop_reason: 'tool_use' },
                },
              },
            ],
      })
      const session = '22222222-2222-4222-8222-222222222222'
      const base = {
        model: 'claude-sonnet-5-5',
        max_tokens: 128,
        metadata: { user_id: JSON.stringify({ device_id: 'a'.repeat(64), session_id: session }) },
        tools: [{ name: 'lookup', input_schema: { type: 'object' } }],
      }
      const prefix = [{ role: 'user', content: 'look up an item' }]
      const first = await fixture.send({ ...base, stream, messages: prefix })
      assert.match(first.publicBody, /call-issued/)
      assert.match(first.publicBody, /"caller":\{"type":"direct"\}/)
      assert.equal(first.extra.official_cc_inference, 'crag-print')
      // metadata is in CRAG_SILENT_STRIP_TOP_KEYS since #1731, so the caller's
      // session_id cannot reach CRAG at all -- stricter than the rewrite this
      // used to assert. Checking the whole body keeps the leak covered.
      assert.equal(Object.hasOwn(first.envelope.body, 'metadata'), false)
      assert.equal(JSON.stringify(first.envelope.body).includes(session), false)
      const echo = stream
        ? { type: 'tool_use', id: 'client-id', name: 'lookup', input: { term: 'item' } }
        : { type: 'tool_use', id: tool.id, name: 'changed', input: { term: 'wrong' } }
      const result = { type: 'tool_result', tool_use_id: echo.id, content: 'no item', is_error: true }
      const continuation = {
        ...base,
        stream: false,
        messages: [...prefix, { role: 'assistant', content: [echo] }, { role: 'user', content: [result] }],
      }
      const { envelope } = await fixture.send(continuation)
      const history = envelope.body.messages.flatMap((m) => m.content)
      assert.deepEqual(
        history.find((b) => b.type === 'tool_use'),
        tool,
      )
      assert.deepEqual(
        history.find((b) => b.type === 'tool_result'),
        { ...result, tool_use_id: tool.id },
      )
      const other = await fixture.send(continuation, ordinaryHealth, { keyId: 'key-2' })
      assert.deepEqual(
        other.envelope.body.messages.flatMap((m) => m.content).find((b) => b.type === 'tool_use'),
        echo,
      )
    },
  )
}

unixTest('CRAG forwards the same Bash history in a parent continuation and a fresh fork', async (t) => {
  const tool = { type: 'tool_use', id: 'tool-cwd', name: 'Bash', input: { command: 'cd /example && pwd' } }
  const fixture = await protocolKernelFixture(t, {
    health: { ...printHealth, capabilities: [...printCapabilities, 'generation_controls_v3', 'system_text_cache_v3'] },
    staleHealth: ordinaryHealth,
    tool,
  })
  const base = {
    model: 'claude-sonnet-5-5',
    max_tokens: 128,
    stream: true,
    metadata: { user_id: JSON.stringify({ session_id: '22222222-2222-4222-8222-222222222222' }) },
    tools: [{ name: 'Bash', input_schema: { type: 'object' } }],
  }
  const prefix = [{ role: 'user', content: 'Show the current directory.' }]
  const first = await fixture.send({ ...base, messages: prefix })
  assert.equal(first.extra.official_cc_inference, 'crag-print')

  const echo = { ...tool, input: { command: 'pwd' } }
  const result = { type: 'tool_result', tool_use_id: tool.id, content: '/example' }
  const messages = [...prefix, { role: 'assistant', content: [echo] }, { role: 'user', content: [result] }]
  const parent = await fixture.send({ ...base, messages })
  const fork = await fixture.send(
    {
      ...base,
      messages: [
        ...messages,
        { role: 'assistant', content: 'The directory check is complete.' },
        { role: 'user', content: 'Continue in the fork.' },
      ],
    },
    ordinaryHealth,
    { headers: { 'x-claude-code-agent-id': 'fork-test' } },
  )
  const parentHistory = parent.envelope.body.messages
  assert.deepEqual(fork.envelope.body.messages.slice(0, parentHistory.length), parentHistory)
  assert.deepEqual(
    parentHistory.flatMap((m) => m.content).find((b) => b.type === 'tool_use'),
    echo,
  )
})

test('first upstream 400 preserves recordUpstream400SessionBlock risk fields in logBag.error_details across mapProtocolClientError and stream error', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-400-logbag-'))
  try {
    const finished = []
    let mode = 'nonstream_400'
    const blockedSessions = []
    const refusalDevices = {
      findBan: () => null,
      blockSession: (_identity, opts) => {
        blockedSessions.push(opts?.reason || '')
        return {
          device_id: 'session:test-3144',
          expires_at: new Date((opts?.now || Date.now()) + (opts?.ttlMs || 600_000)).toISOString(),
        }
      },
    }
    const { handleProtocol } = createHandleProtocol({
      cfg: {
        paths: { data: root, project: root },
        limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 5000, stream_idle_timeout_ms: 5000 },
        rewrite: { enabled: false },
        intercept: { rules: [] },
        distill: { enabled: false },
      },
      stats: { errors: 0, requests: 0, by_route: {} },
      requestLog: {
        start: () => ({ request_id: `req-3144-${finished.length}`, mode: 'normal' }),
        finish: (_ctx, extra) => finished.push(extra),
      },
      requireAuth: () => true,
      readBody: async (r) => r.body,
      json: (res, status, body) => {
        res.statusCode = status
        res.setHeader('content-type', 'application/json')
        res.end(JSON.stringify(body))
        return status
      },
      writeSSEHeaders: (res) => {
        res.headersSent = true
        res.writeHead(200, { 'content-type': 'text/event-stream' })
      },
      getRouting: () => ({ compatibility: {}, failover: {} }),
      settings: {
        get: (key, fallback) => {
          if (key === 'refusal_guard_enabled') return true
          if (key === 'refusal_session_block_enabled') return true
          if (key === 'refusal_device_block_enabled') return false
          return fallback
        },
      },
      refusalDevices,
      stickyRouter: { extractPoolKey: () => null, collectPoolKeys: () => [] },
      accountQuota: { ingestHeaders() {} },
      apiKeyStore: { acquire: () => ({ ok: true }), release() {} },
      groupsRepo: { rateMultiplier: () => 1 },
      thinkingOwners: new ThinkingOwnerStore({ db: sharedThinkingTestDb.db }),
      failoverRunner: {
        async run({ onUpstreamRisk }) {
          const message =
            mode === 'context_too_long_400'
              ? 'prompt is too long: 210000 tokens > 200000 maximum'
              : 'messages.2.content: text content blocks must be non-empty'
          const result400 = {
            ok: false,
            status: 400,
            upstreamStatus: 400,
            attemptCount: 1,
            finalState: 'upstream_error',
            body: {
              type: 'error',
              error: {
                type: 'invalid_request_error',
                message,
              },
            },
          }
          if (mode === 'stream_after_headers_400') {
            onUpstreamRisk?.(result400)
          }
          return result400
        },
      },
    })

    // 1. Non-stream: afterHop -> recordUpstream400SessionBlock -> mapProtocolClientError
    const res1 = fakeResponse()
    await handleProtocol(
      {
        method: 'POST',
        url: '/v1/messages',
        headers: {
          authorization: 'Bearer sk-vm-x',
          'x-claude-code-session-id': '33333333-3333-4333-8333-333333333333',
        },
        apiKeyKind: 'managed',
        apiKeyRecord: { id: 'key-3144' },
        body: { model: 'claude-sonnet-4-6', max_tokens: 64, messages: [{ role: 'user', content: 'hi' }] },
        once() {},
        off() {},
      },
      res1,
      'anthropic.messages',
      '/v1/messages',
    )
    assert.equal(res1.statusCode, 400)
    res1.finish()
    assert.equal(finished.length, 1)
    assert.equal(finished[0].upstream_type, 'invalid_request_error')
    assert.equal(finished[0].error_details?.upstream_type, 'invalid_request_error')
    assert.equal(finished[0].error_details?.upstream_400_category, 'message_structure_invalid')
    assert.equal(finished[0].error_details?.upstream_400_action, 'session_10m')
    assert.equal(finished[0].error_details?.punishment, 'session_10m_400')

    // 2. Stream after headersSent: onUpstreamRisk -> streamErr merge must preserve risk fields too
    mode = 'stream_after_headers_400'
    const res2 = fakeResponse()
    await handleProtocol(
      {
        method: 'POST',
        url: '/v1/messages',
        headers: {
          authorization: 'Bearer sk-vm-x',
          'x-claude-code-session-id': '44444444-4444-4444-8444-444444444444',
        },
        apiKeyKind: 'managed',
        apiKeyRecord: { id: 'key-3144' },
        body: {
          model: 'claude-sonnet-4-6',
          max_tokens: 64,
          stream: true,
          messages: [{ role: 'user', content: 'hi' }],
        },
        once() {},
        off() {},
      },
      res2,
      'anthropic.messages',
      '/v1/messages',
    )
    res2.finish()
    assert.equal(finished.length, 2)
    assert.equal(finished[1].upstream_type, 'invalid_request_error')
    assert.equal(finished[1].error_details?.upstream_type, 'invalid_request_error')
    assert.equal(finished[1].error_details?.upstream_400_category, 'message_structure_invalid')
    assert.equal(finished[1].error_details?.upstream_400_action, 'session_10m')
    assert.equal(finished[1].error_details?.punishment, 'session_10m_400')
    assert.equal(blockedSessions.length, 2)

    // 3. Anthropic `context_too_long` (#3146): logs `skipped` without 10m session punishment so `/compact` works
    mode = 'context_too_long_400'
    const res3 = fakeResponse()
    await handleProtocol(
      {
        method: 'POST',
        url: '/v1/messages',
        headers: {
          authorization: 'Bearer sk-vm-x',
          'x-claude-code-session-id': '55555555-5555-4555-8555-555555555555',
        },
        apiKeyKind: 'managed',
        apiKeyRecord: { id: 'key-3144' },
        body: { model: 'claude-sonnet-4-6', max_tokens: 64, messages: [{ role: 'user', content: 'hi' }] },
        once() {},
        off() {},
      },
      res3,
      'anthropic.messages',
      '/v1/messages',
    )
    assert.equal(res3.statusCode, 400)
    res3.finish()
    assert.equal(finished.length, 3)
    assert.equal(finished[2].upstream_type, 'invalid_request_error')
    assert.equal(finished[2].error_details?.upstream_type, 'invalid_request_error')
    assert.equal(finished[2].error_details?.upstream_400_category, 'context_too_long')
    assert.equal(finished[2].error_details?.upstream_400_action, 'skipped')
    assert.equal(finished[2].error_details?.punishment, undefined)
    assert.equal(blockedSessions.length, 2)
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})

test('normalizeDebugRecord preserves compact inbound headers on oversized _truncated rows and drops oversized headers safely', async () => {
  const { normalizeDebugRecord } = await import('../../src/lib/db/pg/pg-log-writer.mjs')
  const cap = 1024
  const compact = normalizeDebugRecord(
    'req_trunc_hdr_1',
    '2026-12-07T06:00:00.000Z',
    {
      request_id: 'req_trunc_hdr_1',
      status: 200,
      model: 'gemini-4-hydrogen-medium',
      headers: { 'user-agent': 'Go-http-client/1.1', 'content-type': 'application/json' },
      inbound_body: 'x'.repeat(4000),
    },
    cap,
  )
  assert.ok(Buffer.byteLength(compact.record_json, 'utf8') <= cap)
  const parsedCompact = JSON.parse(compact.record_json)
  assert.equal(parsedCompact._truncated, true)
  assert.deepEqual(parsedCompact.headers, {
    'user-agent': 'Go-http-client/1.1',
    'content-type': 'application/json',
  })

  const hugeHdr = normalizeDebugRecord(
    'req_trunc_hdr_2',
    '2026-12-07T06:00:00.000Z',
    {
      request_id: 'req_trunc_hdr_2',
      status: 200,
      headers: { 'x-huge': 'h'.repeat(9000) },
      inbound_body: 'x'.repeat(10_000),
    },
    cap,
  )
  assert.ok(Buffer.byteLength(hugeHdr.record_json, 'utf8') <= cap)
  assert.equal(JSON.parse(hugeHdr.record_json).headers, undefined)

  // NUL bytes in header keys/values, circular refs, and tight cap boundary (`base + headers + preview:"" == cap - 1`).
  const nulAndCirc = { ['x-k\0ey']: 'v\0al', 'user-agent': 'Go-http-client/1.1' }
  nulAndCirc.self = nulAndCirc
  const sanitized = normalizeDebugRecord(
    'req_trunc_hdr_3',
    '2026-12-07T06:00:00.000Z',
    { request_id: 'req_trunc_hdr_3', headers: nulAndCirc, inbound_body: 'x'.repeat(4000) },
    512,
  )
  assert.ok(Buffer.byteLength(sanitized.record_json, 'utf8') <= 512)
  assert.equal(sanitized.record_json.includes('\0'), false)
  assert.equal(sanitized.record_json.includes('\\u0000'), false)
  const parsedSanitized = JSON.parse(sanitized.record_json)
  assert.equal(parsedSanitized.headers['x-key'], 'val')

  const tightHdr = { 'user-agent': 'Go-http-client/1.1' }
  const tightRec = { headers: tightHdr, inbound_body: '"'.repeat(4000) }
  const origBytes = Buffer.byteLength(JSON.stringify(tightRec), 'utf8')
  const probeBytes = Buffer.byteLength(
    JSON.stringify({ _truncated: true, _original_bytes: origBytes, _max_bytes: 200, headers: tightHdr, preview: '' }),
    'utf8',
  )
  for (let delta = 0; delta <= 4; delta += 1) {
    const tightCap = probeBytes + delta
    const out = normalizeDebugRecord('req_trunc_tight', '2026-12-07T06:00:00.000Z', tightRec, tightCap)
    assert.ok(Buffer.byteLength(out.record_json, 'utf8') <= tightCap)
  }

  // Oversized or cap-crowding scalar `path` must not drop `request_id` or compact `headers`.
  for (const pathLen of [2000, 385]) {
    const out = normalizeDebugRecord(
      'req_big_path',
      '2026-12-07T06:00:00.000Z',
      {
        request_id: 'req_big_path',
        path: '/'.repeat(pathLen),
        headers: { 'user-agent': 'Go-http-client/1.1' },
        inbound_body: 'x'.repeat(4000),
      },
      512,
    )
    assert.ok(Buffer.byteLength(out.record_json, 'utf8') <= 512)
    const parsed = JSON.parse(out.record_json)
    assert.equal(parsed.request_id, 'req_big_path')
    assert.equal(parsed.path, undefined)
    assert.deepEqual(parsed.headers, { 'user-agent': 'Go-http-client/1.1' })
  }

  // String `record_json` input retains compact `headers` (including `{}`) and strips JSON-escaped `\u0000`.
  const fromStr = normalizeDebugRecord(
    {
      request_id: 'req_str_rec',
      ts: '2026-12-07T06:00:00.000Z',
      record_json: `{"request_id":"req_str_rec","headers":{"x-k\\u0000ey":"v\\u0000al"},"inbound_body":"${'x'.repeat(4000)}"}`,
    },
    undefined,
    undefined,
    512,
  )
  assert.ok(Buffer.byteLength(fromStr.record_json, 'utf8') <= 512)
  assert.equal(fromStr.record_json.includes('\0'), false)
  const parsedStr = JSON.parse(fromStr.record_json)
  assert.equal(parsedStr.request_id, 'req_str_rec')
  assert.deepEqual(parsedStr.headers, { 'x-key': 'val' })
  assert.equal(JSON.stringify(parsedStr.headers).includes('\\u0000'), false)
  const emptyFromStr = normalizeDebugRecord(
    {
      request_id: 'req_str_empty_hdr',
      ts: '2026-12-07T06:00:00.000Z',
      record_json: JSON.stringify({ request_id: 'req_str_empty_hdr', headers: {}, inbound_body: 'x'.repeat(4000) }),
    },
    undefined,
    undefined,
    512,
  )
  assert.deepEqual(JSON.parse(emptyFromStr.record_json).headers, {})

  // Object `headers` whose custom `toJSON()` yields a non-object is skipped safely.
  const badToJson = normalizeDebugRecord(
    'req_bad_tojson',
    '2026-12-07T06:00:00.000Z',
    {
      request_id: 'req_bad_tojson',
      headers: { toJSON: () => ['not-an-object'] },
      inbound_body: 'x'.repeat(4000),
    },
    512,
  )
  assert.equal(JSON.parse(badToJson.record_json).headers, undefined)
})

for (const stream of [false, true]) {
  for (const finalBody of [undefined, { model: 'claude-sonnet-4-6', output_config: { effort: 'low' } }]) {
    unixTest(
      `Claude entry logs requested effort and ${finalBody ? 'cli_final' : 'envelope'} effort (stream=${stream})`,
      async (t) => {
        const kernel = await fakeKernel({ health: { runtime_variant: 'cli-node', dataplane: 'wrap' }, finalBody })
        const previous = process.env.KIN_KERNEL_BIN
        t.after(async () => {
          if (previous === undefined) delete process.env.KIN_KERNEL_BIN
          else process.env.KIN_KERNEL_BIN = previous
          await kernel.close()
        })
        process.env.KIN_KERNEL_BIN = path.join(kernel.root, 'kin-kernel')
        kernel.setReportFinalHeaders(!!finalBody)
        const { handler, finished, request } = protocolHarness(kernel, {
          inference: { dataplane: 'wrap', health_ttl_ms: 0 },
          compatibility: {},
          failover: {},
        })
        const res = fakeResponse()
        const req = request({
          model: 'claude-sonnet-4-6',
          reasoning_effort: 'ultra',
          stream,
          max_tokens: 32768,
          messages: [{ role: 'user', content: 'hi' }],
        })
        req.url = '/v1/chat/completions'
        await handler.handleProtocol(req, res, 'openai.chat', req.url)
        res.finish()
        assert.equal(res.statusCode, 200, res.writes.join(''))
        assert.equal(finished.length, 1)
        assert.equal(finished[0].reasoning_effort, 'ultra')
        assert.equal(finished[0].actual_reasoning_effort, finalBody ? 'low' : 'high')
        assert.equal(kernel.posted.length, 1)
        assert.equal(kernel.posted[0].body.thinking.budget_tokens, 8192)
        if (finalBody) assert.equal(finished[0].outbound_body_source, 'cli_final')
      },
    )
  }
}

unixTest('slot receives only the translated current text across protocols', async (t) => {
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
          seen.push(JSON.parse(opts.body).messages[1].content)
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
      { role: 'user', content: 'Continue' },
    ]
    for (const protocol of ['anthropic.messages', 'openai.chat', 'openai.responses']) {
      for (const stream of [true, false]) {
        const base = { model: 'claude-sonnet-5-5', stream, max_tokens: 1024 }
        const body = protocol === 'openai.responses' ? { ...base, input: messages } : { ...base, messages }
        const { envelope, publicBody } = await fixture.send(structuredClone(body), ordinaryHealth, { protocol })
        assert.match(JSON.stringify(envelope.body.messages), /原样/)
        assert.match(publicBody, /好的/, protocol + ' stream=' + stream + ' ' + publicBody.slice(0, 300))
      }
    }
    assert.deepEqual(seen, Array(6).fill('ok'))
  },
)
