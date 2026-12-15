import test from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { toUsageLogRow } from '../../src/lib/db/repos/usage-logs-view.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { RequestLogStore } from '../../src/lib/admin/request-log.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import {
  isOfficialClaudeCodeTraffic,
  CRS_OFFICIAL_SYSTEM,
  CRS_OFFICIAL_AGENT_PROMPT,
} from '../../src/lib/identity/crs-persona.mjs'
import { classifyClient } from '../../src/lib/protocol/client-fingerprint.mjs'
import {
  runVmTestChat,
  runVmCountTokensLoopback,
  buildVmTestInbound,
  syncCodexCatalog,
  testChatCredentialMode,
  resolveSelfLoopbackBaseUrl,
} from '../../src/lib/admin/vm-test-chat.mjs'
import { CODEX_USER_AGENT } from '../../src/lib/protocol/codex-models.mjs'

function seedVm(root, id = 'vm-01') {
  const vms = path.join(root, 'vms')
  fs.mkdirSync(vms, { recursive: true })
  fs.writeFileSync(
    path.join(vms, `${id}.json`),
    JSON.stringify({
      id,
      name: id,
      status: 'running',
      schedulable: true,
      proxy_cli_enabled: true,
      proxy: { id: `proxy-${id}`, url: 'socks5h://127.0.0.1:1080', host: '127.0.0.1', port: 1080 },
      claude: {
        access_token: 'sk-ant-oat01-test',
        refresh_token: 'sk-ant-ort01-test',
        expires_at: Math.floor(Date.now() / 1000) + 3600,
        account_uuid: 'acct-test',
      },
    }),
  )
}

function seedRouting(root, routing = {}) {
  const configDir = path.join(root, 'src', 'config')
  fs.mkdirSync(configDir, { recursive: true })
  fs.writeFileSync(path.join(configDir, 'routing.json'), JSON.stringify(routing))
}

function seedCodexVm(root, id = 'vm-codex-01') {
  const vms = path.join(root, 'vms')
  fs.mkdirSync(path.join(vms, id), { recursive: true })
  fs.writeFileSync(
    path.join(vms, `${id}.json`),
    JSON.stringify({
      id,
      name: id,
      status: 'running',
      schedulable: true,
      platform: 'openai',
      family: 'codex',
      proxy_cli_enabled: true,
      proxy: { id: `proxy-${id}`, url: 'socks5h://127.0.0.1:1080', host: '127.0.0.1', port: 1080 },
      codex: { has_access: true },
    }),
  )
  fs.writeFileSync(
    path.join(vms, id, 'codex-credentials.json'),
    JSON.stringify({ accounts: [{ access_token: 'codex-access', refresh_token: 'codex-refresh' }] }),
  )
}

async function startLoopbackServer(t, respond) {
  const calls = []
  const server = http.createServer(async (req, res) => {
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    const body = JSON.parse(Buffer.concat(chunks).toString('utf8'))
    calls.push({
      url: `http://${req.headers.host}${req.url}`,
      headers: req.headers,
      body,
    })
    const reply = respond()
    res.writeHead(reply.status, { 'content-type': 'application/json' })
    res.end(JSON.stringify(reply.body))
  })
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', resolve)
  })
  t.after(() => new Promise((resolve) => server.close(resolve)))
  return { baseUrl: `http://127.0.0.1:${server.address().port}`, calls }
}

test('runVmTestChat without project/vm does not invent a panel request_log', async (t) => {
  const pg = await openTestDatabase({ global: true, prefix: 'kin_testchat' })
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-testchat-'))
  t.after(async () => {
    await pg.close()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  const store = new RequestLogStore({ db: pg.db, dataDir: dir, mode: 'normal' })
  const result = await runVmTestChat({ vmId: 'vm-01', requestLog: store })
  assert.equal(result.ok, false)
  assert.equal(result.error?.code, 'invalid_request')
  assert.equal(store.listNormal({ limit: 5 }).length, 0)
})

test('runVmTestChat loopbacks /v1/messages with x-kin-vm pin and never calls a worker', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-testchat-v1-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedVm(root)
  seedRouting(root)

  const { baseUrl, calls } = await startLoopbackServer(t, () => ({
    status: 200,
    body: {
      type: 'message',
      role: 'assistant',
      model: 'claude-haiku-4-5-20251001',
      content: [{ type: 'text', text: 'hello back' }],
      usage: { input_tokens: 12, output_tokens: 4 },
      stop_reason: 'end_turn',
      kin: { vm_id: 'vm-01' },
    },
  }))

  const result = await runVmTestChat({
    projectRoot: root,
    vmId: 'vm-01',
    model: 'claude-haiku-4-5',
    prompt: 'hello',
    max_tokens: 64,
    baseUrl,
    apiKey: 'test-master-key',
  })

  assert.equal(result.ok, true)
  assert.equal(result.via, 'v1-loopback')
  assert.equal(result.text, 'hello back')
  assert.equal(calls.length, 1)
  assert.equal(calls[0].url, `${baseUrl}/v1/messages`)
  assert.equal(calls[0].headers['x-kin-vm'], 'vm-01')
  assert.equal(calls[0].headers.authorization, 'Bearer test-master-key')
  assert.equal(calls[0].headers.connection, 'close')
  assert.equal(calls[0].headers['user-agent'], 'kin-console-test/1.0')
  assert.equal(calls[0].headers['anthropic-beta'], undefined)
  assert.equal(calls[0].body.stream, true)
  assert.match(String(calls[0].body.messages[0].content || ''), /hello/)
  assert.equal(calls[0].body.system, undefined)
  assert.deepEqual(calls[0].body.thinking, { type: 'disabled' })
  assert.equal(calls[0].body.max_tokens, 64)
  assert.equal(result.official_cc_inference, 'cli-hop')
  assert.ok(result.log.some((l) => /\/v1\/messages/.test(l.message)))
  assert.ok(!result.log.some((l) => /Go slot worker|streamGoWorker|callGoWorker/i.test(l.message)))
})

for (const [label, codex, expectedUa] of [
  ['follows the panel codex.user_agent', { user_agent: 'panel-ua/9.9.9 (x)' }, 'panel-ua/9.9.9 (x)'],
  ['keeps the built-in User-Agent for auto', { user_agent: 'auto' }, 'codex_cli_rs/0.180.0 (linux x86_64)'],
]) {
  test(`runVmTestChat Codex slot 401 token refresh ${label}`, async (t) => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-testchat-codex-401-ua-'))
    t.after(() => fs.rmSync(root, { recursive: true, force: true }))
    seedCodexVm(root)
    seedRouting(root, { codex })
    let hits = 0
    const { baseUrl } = await startLoopbackServer(t, () => {
      hits += 1
      if (hits === 1) {
        return {
          status: 502,
          body: { error: { type: 'api_error', code: 'upstream_transport', message: 'HTTP error: 401 Unauthorized' } },
        }
      }
      return {
        status: 200,
        body: { id: 'resp_ua', object: 'response', model: 'gpt-5.4', output_text: 'ok', status: 'completed' },
      }
    })
    const tokenCalls = []
    const result = await runVmTestChat({
      projectRoot: root,
      vmId: 'vm-codex-01',
      model: 'gpt-5.4',
      prompt: 'hello',
      max_tokens: 16,
      baseUrl,
      apiKey: 'test-master-key',
      fetchImpl: async (url, init = {}) => {
        if (String(url).includes('/oauth/token')) {
          tokenCalls.push(init.headers?.['user-agent'])
          return {
            ok: true,
            status: 200,
            json: async () => ({ access_token: 'at-new', refresh_token: 'rt-new', expires_in: 60 }),
          }
        }
        throw new Error(`unexpected fetch ${url}`)
      },
    })
    assert.equal(result.ok, true)
    assert.deepEqual(tokenCalls, [expectedUa])
  })
}

test('syncCodexCatalog sends the panel User-Agent on its 401 token refresh (catalog stays 401, no policy write)', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-sync-codex-ua-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedCodexVm(root)
  const run = async (userAgent) => {
    const tokenUserAgents = []
    const result = await syncCodexCatalog({
      projectRoot: root,
      vmId: 'vm-codex-01',
      rotate: true,
      catalogClientVersion: '0.158.0',
      ...(userAgent === undefined ? {} : { userAgent }),
      fetchImpl: async (url, init = {}) => {
        if (String(url).includes('/oauth/token')) {
          tokenUserAgents.push(init.headers?.['user-agent'])
          return {
            ok: true,
            status: 200,
            json: async () => ({ access_token: 'at-rotated', refresh_token: 'rt-rotated', expires_in: 60 }),
          }
        }
        return { ok: false, status: 401, json: async () => ({}) }
      },
    })
    assert.equal(result.ok, false)
    return tokenUserAgents
  }
  assert.deepEqual(await run('panel-ua/9.9.9'), ['panel-ua/9.9.9'])
  assert.deepEqual(await run(undefined), [CODEX_USER_AGENT])
})

test('testChatCredentialMode treats inference-only as official-setup-token', () => {
  assert.equal(testChatCredentialMode({ claude: { mode: 'setup-token' } }), 'setup-token')
  assert.equal(testChatCredentialMode({ claude: { mode: 'oauth', scope: 'user:inference' } }), 'official-setup-token')
  assert.equal(testChatCredentialMode({ claude: { mode: 'oauth', scope: 'user:profile user:inference' } }), 'oauth')
  assert.equal(testChatCredentialMode({ claude: { mode: 'apikey' } }), 'apikey')
  assert.equal(
    testChatCredentialMode({ claude: { mode: 'setup-token', source: 'claude-setup-token', scope: 'user:inference' } }),
    'official-setup-token',
  )
})

test('runVmTestChat uses unofficial inbound for setup-token', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-testchat-st-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedVm(root, 'vm-05')
  seedRouting(root)
  const vmPath = path.join(root, 'vms', 'vm-05.json')
  const vm = JSON.parse(fs.readFileSync(vmPath, 'utf8'))
  vm.claude.mode = 'setup-token'
  vm.claude.scope = 'user:inference'
  delete vm.claude.refresh_token
  fs.writeFileSync(vmPath, JSON.stringify(vm))

  const { baseUrl, calls } = await startLoopbackServer(t, () => ({
    status: 401,
    body: {
      error: { type: 'authentication_error', message: 'OAuth access token is invalid.', code: 'upstream_auth_error' },
    },
  }))

  const result = await runVmTestChat({
    projectRoot: root,
    vmId: 'vm-05',
    model: 'claude-haiku-4-5',
    prompt: 'hello',
    max_tokens: 64,
    baseUrl,
    apiKey: 'test-master-key',
  })

  assert.equal(result.ok, false)
  assert.equal(result.credential_mode, 'official-setup-token')
  assert.equal(result.debug.inbound_class, 'cli_hop_passthrough')
  assert.equal(calls[0].headers['user-agent'], 'kin-console-test/1.0')
  assert.equal(calls[0].headers['anthropic-beta'], undefined)
  assert.match(result.error.message, /Setup Token/)
})

test('buildVmTestInbound stays Claude Code shaped for /v1 loopback', () => {
  const { inbound, headers } = buildVmTestInbound({
    model: 'claude-haiku-4-5',
    prompt: 'hello',
    maxTokens: 8192,
    sessionId: 'vm-test-vm-01',
  })
  assert.match(headers['user-agent'], /^claude-cli\//)
  assert.equal(headers['anthropic-beta'], undefined)
  assert.equal(inbound.stream, true)
})

test('VM connectivity probes explicitly select disabled or model-required adaptive thinking', () => {
  for (const [model, type] of [
    ['claude-haiku-4-5', 'disabled'],
    ['claude-sonnet-5-5', 'adaptive'],
  ]) {
    const { inbound } = buildVmTestInbound({ model, prompt: 'hello', maxTokens: 64 })
    assert.deepEqual(inbound.thinking, { type })
    assert.equal(inbound.max_tokens, 64)
  }
})

test('health probe mode uses the full official Claude Code prompt', () => {
  const { inbound, headers } = buildVmTestInbound({
    model: 'claude-haiku-4-5',
    prompt: 'hello',
    maxTokens: 64,
    sessionId: 'health-probe-vm-01',
    personaMode: 'overwrite',
    rewrite: true,
  })
  assert.equal(inbound.system.length, 4)
  assert.equal(inbound.system[0].text, CRS_OFFICIAL_SYSTEM)
  assert.equal(inbound.system[1].text, CRS_OFFICIAL_AGENT_PROMPT)
  assert.deepEqual(inbound.system[1].cache_control, { type: 'ephemeral', ttl: '1h' })
  assert.match(inbound.system[2].text, /# Environment/)
  assert.deepEqual(inbound.system[2].cache_control, { type: 'ephemeral', ttl: '1h' })
  // Incomplete synthetic probe stub (non-UUIDv4 sessionId, no anthropic-beta / Stainless retry+timeout)
  // must fail closed under strict official Claude Code verification.
  assert.equal(isOfficialClaudeCodeTraffic(headers, inbound), false)

  // A full realistic official Claude Code header bundle + UUIDv4 session passes strict verification.
  const fullSessionId = '11111111-2222-4333-8444-555555555555'
  const fullHeaders = {
    ...headers,
    'anthropic-beta': 'claude-code-20250219,oauth-2025-04-20',
    'anthropic-dangerous-direct-browser-access': 'true',
    'x-stainless-retry-count': '0',
    'x-stainless-timeout': '600',
    'x-claude-code-session-id': fullSessionId,
  }
  const fullInbound = {
    ...inbound,
    tools: [
      { name: 'Bash', input_schema: { type: 'object' } },
      { name: 'Read', input_schema: { type: 'object' } },
      { name: 'Edit', input_schema: { type: 'object' } },
    ],
    metadata: {
      user_id: JSON.stringify({
        device_id: 'a'.repeat(64),
        account_uuid: '',
        session_id: fullSessionId,
      }),
    },
  }
  assert.equal(isOfficialClaudeCodeTraffic(fullHeaders, fullInbound), true)
})

test('runVmTestChat reports cli-hop when slot engine is rust', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-testchat-cli-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedVm(root, 'vm-13')
  fs.mkdirSync(path.join(root, 'src/config'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'src/config/routing.json'),
    JSON.stringify({ inference: { engine: 'rust', fallback_to_go: false, strict: true } }),
  )
  const { baseUrl, calls } = await startLoopbackServer(t, () => ({
    status: 200,
    body: {
      type: 'message',
      role: 'assistant',
      model: 'claude-haiku-4-5-20251001',
      content: [{ type: 'text', text: 'hi' }],
      usage: { input_tokens: 8, output_tokens: 2 },
      stop_reason: 'end_turn',
    },
  }))
  const result = await runVmTestChat({
    projectRoot: root,
    vmId: 'vm-13',
    model: 'claude-haiku-4-5',
    prompt: 'hello',
    max_tokens: 64,
    baseUrl,
    apiKey: 'test-master-key',
  })
  assert.equal(result.ok, true)
  assert.equal(result.inference_engine, 'rust')
  assert.equal(result.dataplane, 'wrap')
  assert.equal(result.official_cc_inference, 'cli-hop')
  assert.equal(result.debug.inbound_class, 'cli_hop_passthrough')
  assert.equal(calls[0].headers['user-agent'], 'kin-console-test/1.0')
  assert.equal(calls[0].body.system, undefined)
  assert.ok(result.log.some((l) => /cli-node \+ wrap kernel/.test(l.message)))
  assert.ok(result.log.some((l) => /cli-hop · CLI 官方提示词/.test(l.message)))
})

test('runVmTestChat reports crag dataplane when routing says crag', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-testchat-crag-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedVm(root, 'vm-13')
  fs.mkdirSync(path.join(root, 'src/config'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'src/config/routing.json'),
    JSON.stringify({
      inference: { engine: 'rust', dataplane: 'crag', crag_kernel_version: 'v2', fallback_to_go: false, strict: true },
    }),
  )
  const { baseUrl } = await startLoopbackServer(t, () => ({
    status: 200,
    body: {
      type: 'message',
      role: 'assistant',
      model: 'claude-haiku-4-5-20251001',
      content: [{ type: 'text', text: 'hi' }],
      usage: { input_tokens: 8, output_tokens: 2 },
      stop_reason: 'end_turn',
    },
  }))
  const result = await runVmTestChat({
    projectRoot: root,
    vmId: 'vm-13',
    model: 'claude-haiku-4-5',
    prompt: 'hello',
    max_tokens: 64,
    baseUrl,
    apiKey: 'test-master-key',
  })
  assert.equal(result.ok, true)
  assert.equal(result.dataplane, 'crag')
  assert.ok(result.log.some((l) => /CRAG v2 原生内核/.test(l.message)))
  assert.equal(
    result.log.some((l) => /cli-hop/.test(l.message)),
    false,
  )
})

test('runVmTestChat never spoofs official Claude Code headers or bypasses system prompt config even when caller passes personaMode/unofficial overrides', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-testchat-no-spoof-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  seedVm(root, 'vm-oauth-01')
  fs.mkdirSync(path.join(root, 'src/config'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'src/config/routing.json'),
    JSON.stringify({
      compatibility: { persona_preset: 'official_full' },
    }),
  )

  const { baseUrl, calls } = await startLoopbackServer(t, () => ({
    status: 200,
    body: {
      type: 'message',
      role: 'assistant',
      model: 'claude-haiku-4-5-20251001',
      content: [{ type: 'text', text: 'ok' }],
      usage: { input_tokens: 15, output_tokens: 2 },
      stop_reason: 'end_turn',
    },
  }))

  const result = await runVmTestChat({
    projectRoot: root,
    vmId: 'vm-oauth-01',
    model: 'claude-haiku-4-5',
    prompt: 'hello',
    max_tokens: 64,
    baseUrl,
    apiKey: 'test-master-key',
    personaMode: 'rewrite',
    unofficial: false,
  })

  assert.equal(result.ok, true)
  assert.equal(result.debug.rewritten, false)
  assert.notEqual(result.debug.inbound_class, 'claude_code_official')
  assert.equal(calls.length, 1)
  assert.equal(calls[0].url, `${baseUrl}/v1/messages`)
  assert.equal(calls[0].headers['x-kin-vm'], 'vm-oauth-01')
  assert.equal(calls[0].headers['user-agent'], 'kin-console-test/1.0')
  assert.equal(calls[0].headers['anthropic-beta'], undefined)
  assert.equal(calls[0].body.system, undefined)
})

test('runVmCountTokensLoopback routes count-tokens through /v1/messages/count_tokens with pin headers', async (t) => {
  const { baseUrl, calls } = await startLoopbackServer(t, () => ({
    status: 200,
    body: { input_tokens: 42 },
  }))

  const res = await runVmCountTokensLoopback({
    baseUrl,
    apiKey: 'test-master-key',
    vmId: 'vm-ct-01',
    body: { model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hello' }] },
  })

  assert.equal(res.ok, true)
  assert.equal(res.via, 'v1-loopback')
  assert.equal(res.body.input_tokens, 42)
  assert.equal(calls.length, 1)
  assert.equal(calls[0].url, `${baseUrl}/v1/messages/count_tokens`)
  assert.equal(calls[0].headers['x-kin-pin-vm'], 'vm-ct-01')
  assert.equal(calls[0].headers['x-kin-vm'], 'vm-ct-01')
  assert.equal(calls[0].headers['user-agent'], 'kin-console-test/1.0')
  assert.equal(calls[0].headers.authorization, 'Bearer test-master-key')
})

test('resolveSelfLoopbackBaseUrl respects non-wildcard bind HOST and maps wildcards to 127.0.0.1', () => {
  assert.equal(resolveSelfLoopbackBaseUrl({ port: 8787 }, {}), 'http://127.0.0.1:8787')
  assert.equal(resolveSelfLoopbackBaseUrl({ host: '0.0.0.0', port: 8789 }, {}), 'http://127.0.0.1:8789')
  assert.equal(resolveSelfLoopbackBaseUrl({ host: '::', port: 8789 }, {}), 'http://127.0.0.1:8789')
  assert.equal(resolveSelfLoopbackBaseUrl({ host: '[::]', port: 8789 }, {}), 'http://127.0.0.1:8789')
  assert.equal(resolveSelfLoopbackBaseUrl({ host: '198.51.100.2', port: 8789 }, {}), 'http://198.51.100.2:8789')
  assert.equal(resolveSelfLoopbackBaseUrl({ host: '2001:db8::2', port: 8789 }, {}), 'http://[2001:db8::2]:8789')
  assert.equal(resolveSelfLoopbackBaseUrl({ host: '[2001:db8::2]', port: 8789 }, {}), 'http://[2001:db8::2]:8789')
  assert.equal(resolveSelfLoopbackBaseUrl({ host: '::1', port: 8787 }, {}), 'http://[::1]:8787')
  assert.equal(resolveSelfLoopbackBaseUrl({}, { HOST: '198.51.100.2', PORT: '8789' }), 'http://198.51.100.2:8789')
  assert.equal(resolveSelfLoopbackBaseUrl({ host: '', port: 8789 }, { HOST: '198.51.100.2' }), 'http://127.0.0.1:8789')
  // Embedded behind Rust kin-gateway: loopback must dial outer gateway port, not internal Node :8788
  assert.equal(
    resolveSelfLoopbackBaseUrl(
      { host: '127.0.0.1', port: 8788 },
      { KIN_GATEWAY_EMBEDDED: '1', KIN_GATEWAY_LISTEN_HOST: '0.0.0.0', KIN_GATEWAY_LISTEN_PORT: '8787' },
    ),
    'http://127.0.0.1:8787',
  )
  assert.equal(
    resolveSelfLoopbackBaseUrl(
      { host: '127.0.0.1', port: 8788 },
      { KIN_GATEWAY_EMBEDDED: '1', KIN_GATEWAY_LISTEN_HOST: '198.51.100.9', KIN_GATEWAY_LISTEN_PORT: '9000' },
    ),
    'http://198.51.100.9:9000',
  )
  assert.equal(
    resolveSelfLoopbackBaseUrl(
      { host: '127.0.0.1', port: 8788 },
      { KIN_GATEWAY_EMBEDDED: '1', KIN_GATEWAY_LISTEN_HOST: '::1', KIN_GATEWAY_LISTEN_PORT: '8787' },
    ),
    'http://[::1]:8787',
  )
})

test('handleProtocol with master x-kin-vm pin never falls back to API channel even when backend is all', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-pin-no-api-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const routingFile = path.join(root, 'routing.json')
  fs.writeFileSync(
    routingFile,
    JSON.stringify({ inference: { backend: 'all' }, compatibility: { persona_preset: 'official_full' } }),
  )

  let apiChecked = 0
  let apiSelected = 0
  const poolCalls = []
  const responses = []

  const handler = createHandleProtocol({
    json: (_res, status, payload) => {
      responses.push({ status, payload })
      return payload
    },
    writeSSEHeaders: () => {},
    readBody: async () => ({
      model: 'claude-sonnet-5-5',
      max_tokens: 64,
      messages: [{ role: 'user', content: 'hello' }],
    }),
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 5000 },
      paths: { data: root, project: root },
    },
    requestLog: {
      start: () => ({ id: 'req-pin-test', bindLifecycle() {} }),
      finish() {},
      abort() {},
      updatePhase() {},
    },
    stickyRouter: { extractPoolKey: () => null },
    accountQuota: {},
    apiKeyStore: { acquire: () => ({ ok: true }), release() {}, recordUsage() {} },
    apiScheduler: {
      hasOwnedEndpoints: () => {
        apiChecked += 1
        return true
      },
      select: () => {
        apiSelected += 1
        return { ok: true, endpoint: { id: 'ep-should-never-run' } }
      },
    },
    getFailoverRunner: () => ({
      run: async (opts) => {
        poolCalls.push(opts)
        return {
          ok: false,
          error: {
            code: 'pinned_vm_unavailable',
            status: 503,
            message: 'pinned vm offline',
          },
        }
      },
    }),
    poolScheduler: {
      hasSchedulableVm: () => false,
    },
    apiEndpointStore: { listRaw: () => [{ id: 'ep-1', enabled: true }] },
    refusalGuards: { get: () => undefined, remember() {} },
    settings: { get: (_key, fallback) => fallback },
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfigPath: routingFile,
    routingConfig: { inference: { backend: 'all' }, failover: {} },
    groupsRepo: { rateMultiplier: () => 1 },
  })

  const req = {
    method: 'POST',
    url: '/v1/messages',
    headers: {
      'user-agent': 'kin-console-test/1.0',
      'x-kin-vm': 'vm-pin-01',
    },
    apiKeyKind: 'master',
    on() {},
    once() {},
    off() {},
  }
  const res = {
    headersSent: false,
    writableEnded: false,
    setHeader() {},
    on() {},
    once() {},
    off() {},
    end() {
      this.writableEnded = true
    },
  }

  await handler.handleProtocol(req, res, 'anthropic.messages', '/v1/messages')

  assert.equal(apiChecked, 0, 'pinned VM request must never probe API endpoints as fallback')
  assert.equal(apiSelected, 0, 'pinned VM request must never select an API endpoint')
  assert.ok(poolCalls.length >= 1, 'pinned VM request must stay on the VM pool path')
  assert.equal(poolCalls[0].pinVmId, 'vm-pin-01')
  assert.ok(responses.length >= 1)
  assert.equal(responses[0].status, 503)
})

test('toUsageLogRow computes actualInputTokens from cached + raw upstream attempt usage without changing billed inputTokens', () => {
  const emptyNames = { users: new Map(), keys: new Map(), vms: new Map(), accounts: new Map(), slots: new Map() }

  const cachedRow = toUsageLogRow(
    {
      id: 'log_cached',
      request_id: 'req-cached',
      created_at: '2026-12-07T00:00:00Z',
      input_tokens: 13,
      output_tokens: 20,
      cache_creation_tokens: 12400,
      cache_read_tokens: 0,
      total_cost: 0.05,
    },
    emptyNames,
    [],
    [],
    [],
  )
  assert.equal(cachedRow.inputTokens, 13)
  assert.equal(cachedRow.actualInputTokens, 12413)
  assert.equal(cachedRow.costUsd, 0.05)

  const hiddenRow = toUsageLogRow(
    {
      id: 'log_hidden',
      request_id: 'req-hidden',
      created_at: '2026-12-07T00:00:01Z',
      input_tokens: 13,
      output_tokens: 20,
      cache_creation_tokens: 0,
      cache_read_tokens: 0,
      total_cost: 0.001,
    },
    emptyNames,
    [],
    [],
    [
      {
        attempt_no: 1,
        downstream_committed: 1,
        usage_json: JSON.stringify({
          input_tokens: 13,
          cache_creation_input_tokens: 11800,
          cache_read_input_tokens: 0,
          output_tokens: 20,
        }),
      },
    ],
  )
  assert.equal(hiddenRow.inputTokens, 13)
  assert.equal(hiddenRow.cacheCreationInputTokens, 0)
  assert.equal(hiddenRow.actualInputTokens, 11813)
  assert.equal(hiddenRow.costUsd, 0.001)

  const openaiRow = toUsageLogRow(
    {
      id: 'log_oai',
      request_id: 'req-oai',
      created_at: '2026-12-07T00:00:02Z',
      input_tokens: 823,
      output_tokens: 58,
      cache_creation_tokens: null,
      cache_read_tokens: 2400,
    },
    emptyNames,
    [],
    [],
    [
      {
        attempt_no: 1,
        downstream_committed: 1,
        usage_json: JSON.stringify({
          input_tokens: 3223,
          input_tokens_details: { cached_tokens: 2400 },
          output_tokens: 58,
        }),
      },
    ],
  )
  assert.equal(openaiRow.actualInputTokens, 3223)
})
