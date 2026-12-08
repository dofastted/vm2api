import test from 'node:test'
import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { isClaudeCodeFamilyRequest } from '../../src/lib/identity/claude-code-only.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { handleUserCountTokens } from '../../src/lib/protocol/user-count-tokens.mjs'
import { validatePersonaRoutingPatch } from '../../src/lib/admin/panel-api.mjs'
import {
  CRS_OFFICIAL_AGENT_PROMPT,
  CRS_OFFICIAL_CLI_SYSTEM,
  applyCrsUnofficialPersona,
  computeClaudeCodeFingerprint,
  isOfficialClaudeCodeTraffic,
  isProxiedOfficialClaudeCode,
} from '../../src/lib/identity/crs-persona.mjs'

const CLI_UA = 'claude-cli/2.1.293 (external, cli)'
const SESSION = '11111111-2222-4333-8444-555555555555'
const USER_ID = JSON.stringify({ device_id: 'd'.repeat(64), session_id: SESSION })
const billingFor = (ver, text, ep = 'cli') =>
  `x-anthropic-billing-header: cc_version=${ver}.${computeClaudeCodeFingerprint(text, ver)}; cc_entrypoint=${ep};`
const BILLING = billingFor('2.1.293', 'hi', 'cli')
// Complete header set a real CLI sends on both /v1/messages and count_tokens.
const CLI_HEADERS = {
  'user-agent': CLI_UA,
  'x-app': 'cli',
  'anthropic-version': '2023-06-01',
  'anthropic-dangerous-direct-browser-access': 'true',
  'anthropic-beta': 'claude-code-20250219,interleaved-thinking-2025-05-14',
  'x-stainless-lang': 'js',
  'x-stainless-os': 'Linux',
  'x-stainless-arch': 'x64',
  'x-stainless-runtime': 'node',
  'x-stainless-runtime-version': 'v26.12.1',
  'x-stainless-package-version': '0.128.0',
  'x-stainless-retry-count': '0',
  'x-stainless-timeout': '600',
  'x-claude-code-session-id': SESSION,
}
const OFFICIAL_BODY = {
  model: 'claude-sonnet-5',
  max_tokens: 32000,
  system: [
    { type: 'text', text: BILLING },
    { type: 'text', text: "You are Claude Code, Anthropic's official CLI for Claude." },
  ],
  tools: [
    { name: 'Bash', input_schema: { type: 'object' } },
    { name: 'Read', input_schema: { type: 'object' } },
    { name: 'Edit', input_schema: { type: 'object' } },
  ],
  metadata: { user_id: USER_ID },
  messages: [{ role: 'user', content: 'hi' }],
}
const THIRD_PARTY_BODY = {
  model: 'claude-sonnet-5',
  max_tokens: 4096,
  system: 'You are a helpful assistant.',
  messages: [{ role: 'user', content: 'hi' }],
}
const ON = { compatibility: { claude_code_only: true } }

const NO_RELAY = { routing: { compatibility: { detect_proxied_official_cc: false } } }

const DESKTOP_HEADERS = {
  ...CLI_HEADERS,
  'user-agent': 'claude-cli/2.1.299 (external, local-agent, agent-sdk/0.3.299)',
  'anthropic-client-platform': 'desktop_app',
  'anthropic-client-version': '2.42304.0',
  'x-stainless-package-version': '0.128.0',
}
const DESKTOP_BODY = {
  ...OFFICIAL_BODY,
  system: [
    { type: 'text', text: billingFor('2.1.299', 'hi', 'local-agent') },
    { type: 'text', text: "You are Claude Code, built on Anthropic's Claude Agent SDK." },
  ],
}

test('local-agent with desktop markers passes the existing Claude Code checks', () => {
  assert.equal(isClaudeCodeFamilyRequest(DESKTOP_HEADERS, DESKTOP_BODY, NO_RELAY), true)
  assert.equal(isClaudeCodeFamilyRequest(DESKTOP_HEADERS, DESKTOP_BODY), true)
  assert.equal(isOfficialClaudeCodeTraffic(DESKTOP_HEADERS, DESKTOP_BODY), true)
  assert.equal(
    applyCrsUnofficialPersona(DESKTOP_BODY, { headers: DESKTOP_HEADERS, mode: 'rewrite', officialClient: true }),
    DESKTOP_BODY,
  )
  assert.notEqual(applyCrsUnofficialPersona(DESKTOP_BODY, { headers: DESKTOP_HEADERS, mode: 'rewrite' }), DESKTOP_BODY)
  assert.equal(isProxiedOfficialClaudeCode(DESKTOP_BODY, DESKTOP_HEADERS), false)
})

test('local-agent still rejects incomplete headers, inconsistent sessions/builds, and OMP', () => {
  for (const key of Object.keys(DESKTOP_HEADERS)) {
    const { [key]: dropped, ...headers } = DESKTOP_HEADERS
    assert.equal(isClaudeCodeFamilyRequest(headers, DESKTOP_BODY), false, key)
  }
  for (const headers of [
    { ...DESKTOP_HEADERS, 'anthropic-client-platform': 'web' },
    { ...DESKTOP_HEADERS, 'anthropic-client-version': 'unknown' },
    { ...DESKTOP_HEADERS, 'user-agent': 'claude-cli/2.1.299 (external, cli)' },
    { ...DESKTOP_HEADERS, 'user-agent': 'claude-cli/2.1.299 (external, local-agent)' },
    { ...DESKTOP_HEADERS, 'user-agent': 'Go-http-client/1.1' },
    { ...DESKTOP_HEADERS, 'x-claude-code-session-id': '99999999-2222-4333-8444-555555555555' },
    { ...DESKTOP_HEADERS, 'user-agent': 'claude-cli/2.1.280 (external, local-agent, agent-sdk/0.3.280)' },
  ]) {
    assert.equal(isClaudeCodeFamilyRequest(headers, DESKTOP_BODY), false)
  }
  assert.equal(isClaudeCodeFamilyRequest(DESKTOP_HEADERS, { ...DESKTOP_BODY, metadata: undefined }), false)
  for (const text of [
    'You are operating in the Oh My Pi coding harness.',
    '<system-conventions>rules</system-conventions>\n<workstation>test</workstation>',
    'ROLE\n====\nAssistant\nPROJECT\n====\nWorkspace',
    'You are operating in the pi coding harness.',
    'You are operating in the omp coding harness.',
  ]) {
    const body = { ...DESKTOP_BODY, system: [...DESKTOP_BODY.system, { type: 'text', text }] }
    assert.equal(isClaudeCodeFamilyRequest(DESKTOP_HEADERS, body), false, text)
    assert.equal(isClaudeCodeFamilyRequest(DESKTOP_HEADERS, body, { countTokens: true }), false, text)
    assert.equal(isOfficialClaudeCodeTraffic(DESKTOP_HEADERS, body), false, text)
  }
  const tools = [{ type: 'function', function: { name: 'read_file' } }]
  assert.equal(isClaudeCodeFamilyRequest(DESKTOP_HEADERS, { ...DESKTOP_BODY, tools }), false)
})

test('local-agent desktop count_tokens follows the existing header-only admission contract', () => {
  const body = { model: DESKTOP_BODY.model, system: DESKTOP_BODY.system, messages: DESKTOP_BODY.messages }
  assert.equal(isClaudeCodeFamilyRequest(DESKTOP_HEADERS, body, { countTokens: true }), true)
  assert.equal(isClaudeCodeFamilyRequest(DESKTOP_HEADERS, body), false)
})

test('Claude Code family recognition needs the full client fingerprint, not the UA', () => {
  assert.equal(isClaudeCodeFamilyRequest(CLI_HEADERS, OFFICIAL_BODY, NO_RELAY), true)
  // UA plus a copied official body is not enough without the client header set.
  assert.equal(isClaudeCodeFamilyRequest({ 'user-agent': CLI_UA }, OFFICIAL_BODY, NO_RELAY), false)
  for (const key of ['x-app', 'anthropic-beta', 'x-stainless-lang', 'x-claude-code-session-id']) {
    const { [key]: _drop, ...partial } = CLI_HEADERS
    assert.equal(isClaudeCodeFamilyRequest(partial, OFFICIAL_BODY, NO_RELAY), false, key)
  }
  assert.equal(isClaudeCodeFamilyRequest(CLI_HEADERS, THIRD_PARTY_BODY), false)
  // Header session and metadata.user_id session come from the same CLI value.
  const otherSession = { ...CLI_HEADERS, 'x-claude-code-session-id': '99999999-2222-4333-8444-555555555555' }
  assert.equal(isClaudeCodeFamilyRequest(otherSession, OFFICIAL_BODY, NO_RELAY), false)
  // Billing cc_version and UA version come from the same build.
  const otherVersion = { ...CLI_HEADERS, 'user-agent': 'claude-cli/2.1.280 (external, cli)' }
  assert.equal(isClaudeCodeFamilyRequest(otherVersion, OFFICIAL_BODY, NO_RELAY), false)
})

test('Claude Code family recognition: relayed traffic follows detect_proxied_official_cc', () => {
  const relayed = { 'user-agent': 'Go-http-client/1.1' }
  assert.equal(isClaudeCodeFamilyRequest(relayed, OFFICIAL_BODY, { routing: {} }), true)
  assert.equal(isClaudeCodeFamilyRequest(relayed, OFFICIAL_BODY, NO_RELAY), false)
  assert.equal(isClaudeCodeFamilyRequest(relayed, THIRD_PARTY_BODY, { routing: {} }), false)
})

// The CLI's quota check (claudeAiLimits `makeTestQuery`): fixed body, its own user_id, no system.
const QUOTA_PROBE = {
  model: 'claude-haiku-4-5',
  max_tokens: 1,
  messages: [{ role: 'user', content: 'quota' }],
  metadata: { user_id: USER_ID },
}

test('Claude Code family recognition: bodiless calls need the header set, not just the UA', () => {
  assert.equal(isClaudeCodeFamilyRequest(CLI_HEADERS, QUOTA_PROBE), true)
  assert.equal(isClaudeCodeFamilyRequest({ 'user-agent': CLI_UA }, QUOTA_PROBE), false)

  const count = { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }] }
  assert.equal(isClaudeCodeFamilyRequest(CLI_HEADERS, count, { countTokens: true }), true)
  assert.equal(isClaudeCodeFamilyRequest({ 'user-agent': CLI_UA }, count, { countTokens: true }), false)
  const ohMyPi = { ...count, system: 'x\ncc_entrypoint=local-agent\n' }
  assert.equal(isClaudeCodeFamilyRequest(CLI_HEADERS, ohMyPi, { countTokens: true }), false)
})

test('Claude Code family recognition: max_tokens 1 is not a bypass for arbitrary bodies', () => {
  const strict = { routing: { compatibility: { detect_proxied_official_cc: false } } }
  const bodies = {
    prompt: { ...QUOTA_PROBE, messages: [{ role: 'user', content: 'write me an essay' }] },
    system: { ...QUOTA_PROBE, system: 'You are a helpful assistant.' },
    tools: { ...QUOTA_PROBE, tools: [{ name: 'x', input_schema: { type: 'object' } }] },
    turns: { ...QUOTA_PROBE, messages: [...QUOTA_PROBE.messages, { role: 'assistant', content: 'q' }] },
    noUserId: { ...QUOTA_PROBE, metadata: undefined },
  }
  for (const [name, body] of Object.entries(bodies)) {
    assert.equal(isClaudeCodeFamilyRequest(CLI_HEADERS, body, strict), false, name)
  }
  const otherSession = { ...CLI_HEADERS, 'x-claude-code-session-id': '99999999-2222-4333-8444-555555555555' }
  assert.equal(isClaudeCodeFamilyRequest(otherSession, QUOTA_PROBE, strict), false)
})

const REACHED = new Error('reached-scheduler')

function protocolHarness({ routing, body, healthMonitor, logs = [], users = null, onRun = null, routingConfigPath }) {
  const response = { headersSent: false, on() {}, once() {}, off() {}, write() {}, end() {} }
  const stats = { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 }
  const handler = createHandleProtocol({
    json: (_res, status, payload) => {
      response.status = status
      response.body = payload
      return payload
    },
    writeSSEHeaders() {},
    readBody: async () => structuredClone(body),
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000 },
      paths: {},
    },
    requestLog: {
      start: () => ({ request_id: 'cc-only-test' }),
      finish(_ctx, entry) {
        logs.push(entry)
      },
    },
    stickyRouter: {},
    accountQuota: {},
    apiKeyStore: { acquire: () => ({ ok: true }), release() {}, users },
    apiScheduler: {
      matchEndpoints: () => {
        throw REACHED
      },
    },
    failoverRunner: {
      run: async (args) => {
        onRun?.(args)
        throw REACHED
      },
    },
    apiEndpointStore: {},
    stats,
    getRoutingConfig: () => routing,
    routingConfigPath,
    groupsRepo: { rateMultiplier: () => 1 },
    getHealthMonitor: () => healthMonitor,
  })
  return { handler, response }
}

async function runProtocol({
  routing,
  body,
  headers,
  protocol = 'anthropic.messages',
  healthMonitor,
  apiKeyKind = 'managed',
  apiKeyRecord = { category: 'api' },
  routingConfigPath,
  onRun,
}) {
  const { handler, response } = protocolHarness({ routing, body, healthMonitor, routingConfigPath, onRun })
  const req = {
    method: 'POST',
    url: '/v1/messages',
    headers:
      apiKeyKind === 'master'
        ? { authorization: 'Bearer master', ...headers }
        : { authorization: 'Bearer sk-vm-api', ...headers },
    apiKeyKind,
    apiKeyRecord: apiKeyKind === 'managed' ? apiKeyRecord : undefined,
    once() {},
    off() {},
  }
  response.on = (event, listener) => {
    if (event === 'finish') response.finish = listener
  }
  let reached = false
  try {
    await handler.handleProtocol(req, response, protocol, '/v1/messages')
  } catch (error) {
    if (error !== REACHED) throw error
    reached = true
  }
  response.finish?.()
  return {
    reached,
    status: response.status,
    code: response.body?.error?.code,
  }
}

const AXIOS = { 'user-agent': 'axios/1.7' }
const BLOCKED = { reached: false, status: 403, code: 'claude_code_only' }

test('switch on: 403 tells the caller to use the official client and logs that reason', async () => {
  const logs = []
  const { handler, response } = protocolHarness({ routing: ON, body: THIRD_PARTY_BODY, logs })
  const req = {
    method: 'POST',
    url: '/v1/messages',
    headers: { authorization: 'Bearer sk-vm-api', ...AXIOS },
    apiKeyKind: 'managed',
    apiKeyRecord: { category: 'api' },
    once() {},
    off() {},
  }
  response.on = (event, listener) => {
    if (event === 'finish') response.finish = listener
  }
  await handler.handleProtocol(req, response, 'anthropic.messages', '/v1/messages')
  response.finish?.()
  const message = '当前仅允许官方 Claude Code 客户端调用 Claude 模型。请使用 Claude 官方客户端。'
  assert.equal(response.body?.error?.message, message)
  assert.equal(logs.at(-1).error_code, 'claude_code_only')
  assert.equal(logs.at(-1).final_state, 'claude_code_only')
  assert.equal(logs.at(-1).error_message, message)
  assert.equal(logs.at(-1).status, 403)
})

test('switch on: third-party Claude requests are 403 before any account is picked', async () => {
  assert.deepEqual(await runProtocol({ routing: ON, body: THIRD_PARTY_BODY, headers: AXIOS }), BLOCKED)
  // With relay detection off, a spoofed UA on a copied official body is third-party.
  const strict = { compatibility: { claude_code_only: true, detect_proxied_official_cc: false } }
  const spoofed = await runProtocol({ routing: strict, body: OFFICIAL_BODY, headers: { 'user-agent': CLI_UA } })
  assert.deepEqual(spoofed, BLOCKED)
  // Official Claude Code never uses the OpenAI Chat entry, even with its headers.
  const chat = await runProtocol({ routing: ON, body: OFFICIAL_BODY, headers: CLI_HEADERS, protocol: 'openai.chat' })
  assert.deepEqual(chat, BLOCKED)
})

test('switch on: health probes are refused, never answered from the probe cache', async () => {
  const seen = []
  const healthMonitor = {
    decide: () => {
      seen.push('decide')
      return { action: 'fail', via: 'health-fail', snapshot: {} }
    },
  }
  assert.deepEqual(await runProtocol({ routing: ON, body: THIRD_PARTY_BODY, headers: AXIOS, healthMonitor }), BLOCKED)
  // The account probe carries the CLI banner but is still a probe with a full CLI header set.
  const accountTest = {
    model: 'claude-sonnet-5',
    max_tokens: 1024,
    temperature: 1,
    system: "You are Claude Code, Anthropic's official CLI for Claude.",
    metadata: { user_id: USER_ID },
    messages: [{ role: 'user', content: 'hi' }],
  }
  // The 0-tool account probe fails both the 3-core-tool lower bound and health-probe detection.
  assert.equal(isClaudeCodeFamilyRequest(CLI_HEADERS, accountTest), false)
  assert.deepEqual(await runProtocol({ routing: ON, body: accountTest, headers: CLI_HEADERS, healthMonitor }), BLOCKED)
  assert.deepEqual(seen, [])
})

test('switch on: official Claude Code and its own quota probe reach the scheduler', async () => {
  const result = await runProtocol({ routing: ON, body: OFFICIAL_BODY, headers: CLI_HEADERS })
  assert.equal(result.reached, true)
  assert.equal((await runProtocol({ routing: ON, body: QUOTA_PROBE, headers: CLI_HEADERS })).reached, true)
  assert.deepEqual(await runProtocol({ routing: ON, body: QUOTA_PROBE, headers: { 'user-agent': CLI_UA } }), BLOCKED)
  const essay = { ...QUOTA_PROBE, messages: [{ role: 'user', content: 'write me an essay' }] }
  assert.deepEqual(await runProtocol({ routing: ON, body: essay, headers: CLI_HEADERS }), BLOCKED)
})

test('switch on: local-agent desktop reaches the scheduler without relay detection', async () => {
  const routing = { compatibility: { claude_code_only: true, detect_proxied_official_cc: false } }
  assert.equal((await runProtocol({ routing, body: DESKTOP_BODY, headers: DESKTOP_HEADERS })).reached, true)
  const body = { ...DESKTOP_BODY, system: [...DESKTOP_BODY.system, { type: 'text', text: 'Oh My Pi coding harness' }] }
  assert.deepEqual(await runProtocol({ routing, body, headers: DESKTOP_HEADERS }), BLOCKED)
})

const OPENCLAW_SYSTEM =
  'You are a personal assistant running inside OpenClaw.\n\n## OpenClaw Control\nUse the configured workspace.'
const DRIFTED_AGENT = `${CRS_OFFICIAL_AGENT_PROMPT}\n\n# New Section\nVerify the result before replying.`
const cliBilling = { type: 'text', text: BILLING }
const identity = { type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM }

for (const [name, texts, expectOfficial, relocated] of [
  ['a separate OpenClaw block', [DRIFTED_AGENT, OPENCLAW_SYSTEM], false, true],
  ['an official prompt with a new section', [DRIFTED_AGENT], true, false],
  [
    'a suffix combined with the official prompt (V5)',
    [`${CRS_OFFICIAL_AGENT_PROMPT}\n\n${OPENCLAW_SYSTEM}`],
    false,
    true,
  ],
]) {
  test(`handleProtocol with official CLI headers: ${name}`, async (t) => {
    // Default official preset runs the ingress relocation gate (Mode 3 zero preserves caller system[]).
    const routing = { compatibility: { persona_preset: 'official', detect_proxied_official_cc: false } }
    const dir = mkdtempSync(join(tmpdir(), 'cc-system-relocation-'))
    t.after(() => rmSync(dir, { recursive: true, force: true }))
    const routingConfigPath = join(dir, 'routing.json')
    writeFileSync(routingConfigPath, JSON.stringify(routing))

    const contentBlocks = texts.map((text) => ({ type: 'text', text }))
    const body = {
      ...OFFICIAL_BODY,
      system: [cliBilling, identity, ...contentBlocks],
      messages: [{ role: 'user', content: [{ type: 'text', text: 'hi' }] }],
    }
    assert.equal(isOfficialClaudeCodeTraffic(CLI_HEADERS, body), expectOfficial)
    let outbound
    const result = await runProtocol({
      routing,
      routingConfigPath,
      body,
      headers: CLI_HEADERS,
      apiKeyKind: 'master',
      onRun: ({ canonicalBody }) => {
        outbound = canonicalBody
      },
    })
    assert.equal(result.reached, true)
    // Fixed official mode replaces the caller's billing and identity. Additional instructions
    // belong in the user turn, without duplicating the configured persona.
    assert.equal(outbound.system, undefined)
    const user = outbound.messages[0]
    assert.equal(user.role, 'user')
    assert.deepEqual(user.content.at(-1), body.messages[0].content[0])
    const beforeUserText = user.content
      .slice(0, -1)
      .map((block) => block.text)
      .join('\n')
    assert.equal(beforeUserText.includes(BILLING), false)
    assert.equal(beforeUserText.includes(identity.text), false)
    // The new section of a recognized harness is replaced along with that harness.
    assert.equal(
      beforeUserText.includes('Verify the result before replying.'),
      !expectOfficial && texts.some((text) => text.includes('Verify the result before replying.')),
    )
    assert.equal(beforeUserText.includes('Use the configured workspace.'), relocated)
  })
}

test('switch on: master-key pinned panel diagnostics are not inbound clients', async () => {
  const result = await runProtocol({
    routing: ON,
    body: THIRD_PARTY_BODY,
    headers: { ...AXIOS, 'x-kin-vm': 'vm-01' },
    apiKeyKind: 'master',
  })
  assert.equal(result.reached, true)
})

test('an admin-owned key cannot pin a slot and stays an inbound client', async () => {
  const users = { getById: (id) => ({ a1: { role: 'admin' }, u1: { role: 'user' } })[id] || null }
  const run = async (userId, routing, body, headers) => {
    const seen = []
    const { handler, response } = protocolHarness({ routing, body, users, onRun: (args) => seen.push(args) })
    const req = {
      method: 'POST',
      url: '/v1/messages',
      headers: { authorization: 'Bearer sk-vm-api', ...headers, 'x-kin-vm': 'vm-01' },
      apiKeyKind: 'managed',
      apiKeyRecord: { category: 'oauth', user_id: userId },
      once() {},
      off() {},
    }
    await handler.handleProtocol(req, response, 'anthropic.messages', '/v1/messages').catch((error) => {
      if (error !== REACHED) throw error
    })
    return { status: response.status, args: seen[0] }
  }
  const admin = await run('a1', {}, OFFICIAL_BODY, CLI_HEADERS)
  assert.equal(admin.args.pinVmId, null)
  assert.equal(admin.args.isAdminDiagnostic, false)
  assert.deepEqual(admin.args.ownerScope, { type: 'platform' })
  const tenant = await run('u1', {}, OFFICIAL_BODY, CLI_HEADERS)
  assert.equal(tenant.args.pinVmId, null)
  assert.deepEqual(tenant.args.ownerScope, { type: 'user', userId: 'u1' })
  // Nor does the header exempt an admin's key from the Claude Code only gate.
  const gated = await run('a1', ON, THIRD_PARTY_BODY, AXIOS)
  assert.equal(gated.status, 403)
  assert.equal(gated.args, undefined)
})

test('switch off: third-party Claude requests are not gated', async () => {
  const result = await runProtocol({ routing: {}, body: THIRD_PARTY_BODY, headers: AXIOS })
  assert.equal(result.reached, true)
})

test('switch on: GPT models are never gated', async () => {
  const result = await runProtocol({
    routing: ON,
    body: { model: 'gpt-5.5', input: 'hi' },
    headers: AXIOS,
    protocol: 'openai.responses',
  }).catch(() => ({ code: null }))
  assert.notEqual(result.code, 'claude_code_only')
})

function countTokensDeps(routing, model, extra = {}) {
  const seen = { peeked: 0 }
  return {
    seen,
    deps: {
      json: (_res, status, body) => {
        seen.status = status
        seen.body = body
      },
      requireAuth: () => true,
      readBody: async () => ({ model, messages: [{ role: 'user', content: 'hi' }], ...extra }),
      cfg: { limits: { max_body_bytes: 4096 } },
      stickyRouter: { extractPoolKey: () => null },
      getRoutingConfig: () => routing,
      getPoolScheduler: () => ({
        peekAccount: async () => {
          seen.peeked++
          return { ok: true, vmId: 'vm-01', accountId: 'a', vm: { credential_mode: 'setup-token' }, exec: {} }
        },
      }),
      countTokensViaWorker: async () => ({ ok: true, status: 200, body: { input_tokens: 5 } }),
    },
  }
}

test('count_tokens: switch on blocks third-party Claude, admits the CLI and GPT models', async () => {
  for (const headers of [AXIOS, { 'user-agent': CLI_UA }]) {
    const third = countTokensDeps(ON, 'claude-sonnet-5')
    await handleUserCountTokens({ headers }, {}, third.deps)
    assert.equal(third.seen.status, 403)
    assert.equal(third.seen.body.error.code, 'claude_code_only')
    assert.equal(third.seen.peeked, 0)
  }

  const cli = countTokensDeps(ON, 'claude-sonnet-5')
  await handleUserCountTokens({ headers: CLI_HEADERS }, {}, cli.deps)
  assert.equal(cli.seen.status, 200)

  const gpt = countTokensDeps(ON, 'gpt-5.5')
  await handleUserCountTokens({ headers: AXIOS }, {}, gpt.deps)
  assert.equal(gpt.seen.peeked, 1)
})

test('routing patch rejects a non-boolean claude_code_only', () => {
  assert.deepEqual(validatePersonaRoutingPatch({ compatibility: { claude_code_only: true } }), [])
  assert.deepEqual(validatePersonaRoutingPatch({ compatibility: { claude_code_only: 'yes' } }), [
    'claude_code_only 必须是布尔',
  ])
})

// Side queries the CLI sends without the claude-code beta (captured from 2.1.318).
const SIDE_HEADERS = {
  ...CLI_HEADERS,
  'anthropic-beta': 'interleaved-thinking-2025-05-14,context-management-2025-06-27,effort-2025-11-24',
}
const WEB_SEARCH_TEXT = 'Perform a web search for the query: vm2api'
const WEB_FETCH_TEXT = '\nWeb page content:\n---\nExample Domain\n---\n\nWhat is this page about?'
const SIDE_SYSTEM_SEARCH = [
  { type: 'text', text: billingFor('2.1.293', WEB_SEARCH_TEXT, 'cli') },
  { type: 'text', text: "You are a Claude agent, built on Anthropic's Claude Agent SDK." },
]
const SIDE_SYSTEM = [
  { type: 'text', text: billingFor('2.1.293', WEB_FETCH_TEXT, 'cli') },
  { type: 'text', text: "You are a Claude agent, built on Anthropic's Claude Agent SDK." },
]
const WEB_SEARCH_TURN = {
  model: 'claude-haiku-5',
  max_tokens: 32000,
  system: [
    ...SIDE_SYSTEM_SEARCH,
    { type: 'text', text: 'You run a web search for another Claude model, which is waiting on the result.' },
  ],
  tools: [{ type: 'web_search_20250305', name: 'web_search', max_uses: 8 }],
  metadata: { user_id: USER_ID },
  messages: [{ role: 'user', content: [{ type: 'text', text: WEB_SEARCH_TEXT }] }],
}
const WEB_FETCH_SUMMARY = {
  model: 'claude-haiku-5',
  max_tokens: 32000,
  system: SIDE_SYSTEM,
  metadata: { user_id: USER_ID },
  messages: [
    {
      role: 'user',
      content: [{ type: 'text', text: WEB_FETCH_TEXT }],
    },
  ],
}

test('side queries: the CLI WebSearch turn and WebFetch summary pass without the claude-code beta', () => {
  assert.equal(isClaudeCodeFamilyRequest(SIDE_HEADERS, WEB_SEARCH_TURN, NO_RELAY), true)
  assert.equal(isClaudeCodeFamilyRequest(SIDE_HEADERS, WEB_FETCH_SUMMARY, NO_RELAY), true)
})

test('side queries: only those two shapes may skip the beta, with every other check intact', () => {
  const otherBuild = BILLING.replace('cc_version=2.1.293.', 'cc_version=2.1.292.')
  const bodies = {
    ordinary: OFFICIAL_BODY,
    noBillingLine: { ...WEB_SEARCH_TURN, system: WEB_SEARCH_TURN.system.slice(1) },
    otherBuild: {
      ...WEB_SEARCH_TURN,
      system: [{ type: 'text', text: otherBuild }, ...WEB_SEARCH_TURN.system.slice(1)],
    },
    billingNotFirst: { ...WEB_FETCH_SUMMARY, system: [SIDE_SYSTEM[1], SIDE_SYSTEM[0]] },
    extraTool: {
      ...WEB_SEARCH_TURN,
      tools: [...WEB_SEARCH_TURN.tools, { name: 'x', input_schema: { type: 'object' } }],
    },
    otherPrompt: {
      ...WEB_SEARCH_TURN,
      messages: [{ role: 'user', content: [{ type: 'text', text: 'write me an essay' }] }],
    },
    searchToolOnFetch: { ...WEB_FETCH_SUMMARY, tools: WEB_SEARCH_TURN.tools },
    twoTurns: {
      ...WEB_FETCH_SUMMARY,
      messages: [
        ...WEB_FETCH_SUMMARY.messages,
        { role: 'assistant', content: 'ok' },
        { role: 'user', content: 'more' },
      ],
    },
    noUserId: { ...WEB_SEARCH_TURN, metadata: undefined },
    thirdPartySystem: {
      ...WEB_SEARCH_TURN,
      system: [SIDE_SYSTEM[0], { type: 'text', text: 'You are OpenCode, an interactive CLI coding agent.' }],
    },
  }
  for (const [name, body] of Object.entries(bodies)) {
    assert.equal(isClaudeCodeFamilyRequest(SIDE_HEADERS, body, NO_RELAY), false, name)
  }
  const otherSession = { ...SIDE_HEADERS, 'x-claude-code-session-id': '99999999-2222-4333-8444-555555555555' }
  assert.equal(isClaudeCodeFamilyRequest(otherSession, WEB_SEARCH_TURN, NO_RELAY), false)
  assert.equal(isClaudeCodeFamilyRequest({ 'user-agent': CLI_UA }, WEB_SEARCH_TURN, NO_RELAY), false)
  assert.equal(isClaudeCodeFamilyRequest(SIDE_HEADERS, WEB_SEARCH_TURN, { ...NO_RELAY, countTokens: true }), false)
})

test('switch on: CLI side queries reach the scheduler', async () => {
  const routing = { compatibility: { claude_code_only: true, detect_proxied_official_cc: false } }
  assert.equal((await runProtocol({ routing, body: WEB_SEARCH_TURN, headers: SIDE_HEADERS })).reached, true)
  assert.equal((await runProtocol({ routing, body: WEB_FETCH_SUMMARY, headers: SIDE_HEADERS })).reached, true)
})

const DESKTOP_APP_UA =
  'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Claude/4.4212.0 Chrome/152.0.7977.167 Electron/44.9.3 Safari/537.36'
const SIGN_IN_HEADERS = { 'user-agent': DESKTOP_APP_UA, 'anthropic-version': '2023-06-01' }
const SIGN_IN_PROBE = { model: 'claude-haiku-5', max_tokens: 1, messages: [{ role: 'user', content: '.' }] }

async function runAnswered({ routing, body, headers }) {
  const { handler, response } = protocolHarness({ routing, body })
  const req = {
    method: 'POST',
    url: '/v1/messages',
    headers: { authorization: 'Bearer sk-vm-api', ...headers },
    apiKeyKind: 'managed',
    apiKeyRecord: { category: 'api' },
    once() {},
    off() {},
  }
  try {
    await handler.handleProtocol(req, response, 'anthropic.messages', '/v1/messages')
  } catch (error) {
    if (error !== REACHED) throw error
    return { reached: true }
  }
  return { reached: false, status: response.status, body: response.body }
}

test('switch on: Claude Desktop gateway sign-in probe is answered locally with zero usage', async () => {
  for (const body of [SIGN_IN_PROBE, { ...SIGN_IN_PROBE, max_tokens: 16 }, { ...SIGN_IN_PROBE, stream: false }]) {
    const result = await runAnswered({ routing: ON, body, headers: SIGN_IN_HEADERS })
    assert.equal(result.reached, false)
    assert.equal(result.status, 200)
    assert.equal(result.body.content[0].text, 'OK')
    assert.deepEqual(result.body.usage, { input_tokens: 0, output_tokens: 0 })
  }
})

test('switch on: anything but the exact sign-in probe is still refused', async () => {
  const bodies = {
    prompt: { ...SIGN_IN_PROBE, messages: [{ role: 'user', content: 'write me an essay' }] },
    tokens: { ...SIGN_IN_PROBE, max_tokens: 2 },
    stream: { ...SIGN_IN_PROBE, stream: true },
    system: { ...SIGN_IN_PROBE, system: 'You are a helpful assistant.' },
    tools: { ...SIGN_IN_PROBE, tools: [{ name: 'x', input_schema: { type: 'object' } }] },
    metadata: { ...SIGN_IN_PROBE, metadata: { user_id: USER_ID } },
  }
  for (const [name, body] of Object.entries(bodies)) {
    assert.deepEqual(await runProtocol({ routing: ON, body, headers: SIGN_IN_HEADERS }), BLOCKED, name)
  }
  const browser = {
    ...SIGN_IN_HEADERS,
    'user-agent': 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/152.0 Safari/537.36',
  }
  assert.deepEqual(await runProtocol({ routing: ON, body: SIGN_IN_PROBE, headers: browser }), BLOCKED)
})

test('switch off: the sign-in probe is an ordinary request', async () => {
  const result = await runAnswered({ routing: {}, body: SIGN_IN_PROBE, headers: SIGN_IN_HEADERS })
  assert.equal(result.reached, true)
})

test('switch on: a pasted billing line is not relayed Claude Code', async () => {
  const pasted = {
    model: 'claude-sonnet-5',
    max_tokens: 4096,
    system: [
      { type: 'text', text: BILLING },
      { type: 'text', text: 'You are a helpful assistant.' },
    ],
    messages: [{ role: 'user', content: 'hi' }],
  }
  assert.deepEqual(await runProtocol({ routing: ON, body: pasted, headers: AXIOS }), BLOCKED)
  const withUserId = { ...pasted, metadata: { user_id: USER_ID } }
  assert.deepEqual(await runProtocol({ routing: ON, body: withUserId, headers: AXIOS }), BLOCKED)
  // A relay that rewrote the UA but kept the official body and user_id still gets through.
  const relayed = await runProtocol({
    routing: ON,
    body: OFFICIAL_BODY,
    headers: { 'user-agent': 'Go-http-client/1.1' },
  })
  assert.equal(relayed.reached, true)
})

test('switch on: OMP inside the Claude Code envelope is refused', async () => {
  const omp = {
    ...OFFICIAL_BODY,
    system: [
      ...OFFICIAL_BODY.system,
      {
        type: 'text',
        text: "RFC 2119 keywords: MUST, REQUIRED, SHOULD.\n\n§ Role\nYou are omp's trusted coding assistant.\n",
      },
    ],
  }
  assert.equal(isClaudeCodeFamilyRequest(CLI_HEADERS, omp), false)
  assert.deepEqual(await runProtocol({ routing: ON, body: omp, headers: CLI_HEADERS }), BLOCKED)
})

// OpenClaw drives the official CLI and appends its own prompt to the CLI system.
const OPENCLAW_BODY = {
  ...OFFICIAL_BODY,
  system: [
    ...OFFICIAL_BODY.system,
    {
      type: 'text',
      text: 'You are a personal assistant running inside OpenClaw.\n## OpenClaw Control\nDo not invent commands.',
    },
  ],
}
const OPENCLAW_TOOLS_BODY = {
  ...OFFICIAL_BODY,
  tools: [{ name: 'mcp__openclaw__memory_get', input_schema: { type: 'object' } }],
}
const BLOCK_OPENCLAW = { compatibility: { blocked_clients: { openclaw: true } } }
const CLIENT_BLOCKED = { reached: false, status: 403, code: 'client_blocked' }

test('blocked_clients: OpenClaw is recognised by its system prompt or tool names only', async () => {
  const { detectBlockableClient } = await import('../../src/lib/identity/blocked-clients.mjs')
  assert.equal(detectBlockableClient(OPENCLAW_BODY)?.id, 'openclaw')
  assert.equal(detectBlockableClient(OPENCLAW_TOOLS_BODY)?.id, 'openclaw')
  // A system/developer *turn* is not read, even though it is where an OpenAI-shaped
  // caller puts its system prompt. The gate upstream only checks that the model is
  // Anthropic, and this gateway serves OpenAI-shaped requests against Claude models,
  // so on that path this text is authored by whoever is calling -- indistinguishable
  // from the user message below. Nothing real is lost: these clients drive the
  // official CLI, so they arrive Anthropic-shaped with a true `system`.
  assert.equal(
    detectBlockableClient({ messages: [{ role: 'system', content: 'Docs: https://docs.openclaw.ai' }] }),
    null,
  )
  assert.equal(
    detectBlockableClient({ messages: [{ role: 'developer', content: 'You are running inside OpenClaw' }] }),
    null,
  )
  // Talking about OpenClaw in the conversation is not being OpenClaw.
  assert.equal(
    detectBlockableClient({
      ...OFFICIAL_BODY,
      messages: [{ role: 'user', content: 'how do I install openclaw? running inside OpenClaw' }],
    }),
    null,
  )
  assert.equal(detectBlockableClient(OFFICIAL_BODY), null)
})

test('blocked_clients: off by default, OpenClaw on blocks it before any account is picked', async () => {
  assert.equal((await runProtocol({ routing: {}, body: OPENCLAW_BODY, headers: CLI_HEADERS })).reached, true)
  assert.equal(
    (
      await runProtocol({
        routing: { compatibility: { blocked_clients: { openclaw: false } } },
        body: OPENCLAW_BODY,
        headers: CLI_HEADERS,
      })
    ).reached,
    true,
  )
  assert.deepEqual(
    await runProtocol({ routing: BLOCK_OPENCLAW, body: OPENCLAW_BODY, headers: CLI_HEADERS }),
    CLIENT_BLOCKED,
  )
  assert.deepEqual(
    await runProtocol({ routing: BLOCK_OPENCLAW, body: OPENCLAW_TOOLS_BODY, headers: AXIOS }),
    CLIENT_BLOCKED,
  )
  // Official Claude Code and GPT models are untouched.
  assert.equal(
    (await runProtocol({ routing: BLOCK_OPENCLAW, body: OFFICIAL_BODY, headers: CLI_HEADERS })).reached,
    true,
  )
  assert.equal(
    (await runProtocol({ routing: BLOCK_OPENCLAW, body: { ...OPENCLAW_BODY, model: 'gpt-5.5' }, headers: AXIOS }))
      .reached,
    true,
  )
})

test('blocked_clients: the 403 names the client and is logged as client_blocked', async () => {
  const logs = []
  const { handler, response } = protocolHarness({ routing: BLOCK_OPENCLAW, body: OPENCLAW_BODY, logs })
  const req = {
    method: 'POST',
    url: '/v1/messages',
    headers: { authorization: 'Bearer sk-vm-api', ...CLI_HEADERS },
    apiKeyKind: 'managed',
    apiKeyRecord: { category: 'api' },
    once() {},
    off() {},
  }
  response.on = (event, listener) => {
    if (event === 'finish') response.finish = listener
  }
  await handler.handleProtocol(req, response, 'anthropic.messages', '/v1/messages')
  response.finish?.()
  assert.equal(response.body?.error?.message, '当前不支持 OpenClaw 客户端调用 Claude 模型。')
  assert.equal(response.body?.error?.details?.client, 'openclaw')
  assert.equal(logs.at(-1).error_code, 'client_blocked')
  assert.equal(logs.at(-1).final_state, 'client_blocked')
  assert.equal(logs.at(-1).status, 403)
})

test('blocked_clients: count_tokens follows the same switch', async () => {
  const tools = OPENCLAW_TOOLS_BODY.tools
  const blocked = countTokensDeps(BLOCK_OPENCLAW, 'claude-sonnet-5', { tools })
  await handleUserCountTokens({ headers: CLI_HEADERS }, {}, blocked.deps)
  assert.equal(blocked.seen.status, 403)
  assert.equal(blocked.seen.body.error.code, 'client_blocked')
  assert.equal(blocked.seen.peeked, 0)
  const open = countTokensDeps({}, 'claude-sonnet-5', { tools })
  await handleUserCountTokens({ headers: CLI_HEADERS }, {}, open.deps)
  assert.equal(open.seen.status, 200)
})

test('routing patch validates blocked_clients', async () => {
  const { blockedClientsFromRouting } = await import('../../src/lib/identity/blocked-clients.mjs')
  const problems = (compat) => validatePersonaRoutingPatch({ compatibility: compat })
  const text = (r) => JSON.stringify(r)
  assert.doesNotMatch(text(problems({ blocked_clients: { openclaw: true } })), /blocked_clients/)
  for (const r of [problems({ blocked_clients: { openclaw: 'yes' } }), problems({ blocked_clients: [] })])
    assert.match(text(r), /blocked_clients/)
  // An unknown id is ignored, not rejected, the same way blockedClientsFromRouting
  // reads it. Rejecting it would mean that once an entry is retired or renamed, the
  // key left behind in routing.json fails every later protocol-settings save --
  // including saves that have nothing to do with blocked_clients.
  assert.doesNotMatch(text(problems({ blocked_clients: { nope: true } })), /blocked_clients/)
  assert.doesNotMatch(text(problems({ claude_code_only: true, blocked_clients: { retired: true } })), /blocked_clients/)
  assert.deepEqual(blockedClientsFromRouting({ compatibility: { blocked_clients: { nope: true } } }), [])
})

const T3_CODE_SYSTEM =
  "<runtime_info>In case you're asked: you are running in T3 Code through the Claude Code harness. No need to mention this otherwise.</runtime_info>"
const T3_CODE_BODY = {
  ...OFFICIAL_BODY,
  system: [...OFFICIAL_BODY.system, { type: 'text', text: T3_CODE_SYSTEM }],
}
const T3_CODE_TOOLS = [
  { name: 'mcp__t3-code__request_secret', input_schema: { type: 'object' } },
  { name: 'mcp__t3-code__send_to_user', input_schema: { type: 'object' } },
]
const T3_CODE_TOOLS_BODY = {
  ...OFFICIAL_BODY,
  tools: [...OFFICIAL_BODY.tools, ...T3_CODE_TOOLS],
}
const BLOCK_T3_CODE = { compatibility: { blocked_clients: { t3_code: true } } }

test('blocked_clients: T3 Code matches application system markers and MCP tools, not discussion', async () => {
  const { detectBlockableClient } = await import('../../src/lib/identity/blocked-clients.mjs')
  for (const body of [
    T3_CODE_BODY,
    { system: T3_CODE_SYSTEM },
    { system: [{ type: 'text', text: '## T3 Code orchestration\nUse the configured tools.' }] },
    ...T3_CODE_TOOLS.map((tool) => ({ tools: [tool] })),
    { tools: [{ type: 'function', function: { name: 'mcp__t3-code__send_to_user' } }] },
  ]) {
    assert.equal(detectBlockableClient(body)?.id, 't3_code')
  }
  for (const body of [
    OFFICIAL_BODY,
    { system: 'Explain how T3 Code differs from Claude Code.' },
    { system: '## T3 Code orchestration examples' },
    { tools: [{ name: 'mcp__t3-code-example__read' }] },
    { tools: [{ name: 'mcp__other__t3_code' }] },
    ...['user', 'assistant', 'system', 'developer'].map((role) => ({
      messages: [{ role, content: T3_CODE_SYSTEM + '\n## T3 Code orchestration' }],
    })),
  ]) {
    assert.equal(detectBlockableClient(body), null)
  }
})

test('blocked_clients: T3 Code is opt-in and refused before scheduling even with official passthrough', async () => {
  for (const routing of [{}, { compatibility: { blocked_clients: { t3_code: false } } }, BLOCK_OPENCLAW]) {
    assert.equal((await runProtocol({ routing, body: T3_CODE_BODY, headers: CLI_HEADERS })).reached, true)
  }
  for (const body of [T3_CODE_BODY, T3_CODE_TOOLS_BODY]) {
    for (const compatibility of [
      BLOCK_T3_CODE.compatibility,
      { ...BLOCK_T3_CODE.compatibility, claude_code_only: true, official_cc_passthrough: true },
    ]) {
      assert.deepEqual(await runProtocol({ routing: { compatibility }, body, headers: CLI_HEADERS }), CLIENT_BLOCKED)
    }
  }
  // A relay may rewrite the UA; body-owned tool markers still identify T3 Code.
  assert.deepEqual(
    await runProtocol({ routing: BLOCK_T3_CODE, body: T3_CODE_TOOLS_BODY, headers: AXIOS }),
    CLIENT_BLOCKED,
  )
  for (const [body, headers] of [
    [OFFICIAL_BODY, CLI_HEADERS],
    [DESKTOP_BODY, DESKTOP_HEADERS],
    [OPENCLAW_BODY, CLI_HEADERS],
  ]) {
    assert.equal((await runProtocol({ routing: BLOCK_T3_CODE, body, headers })).reached, true)
  }
  assert.equal(
    (await runProtocol({ routing: BLOCK_T3_CODE, body: { ...T3_CODE_BODY, model: 'gpt-5.5' }, headers: AXIOS }))
      .reached,
    true,
  )
})

test('blocked_clients: a disabled signature cannot mask an enabled client', async () => {
  const mixed = { ...OPENCLAW_BODY, tools: T3_CODE_TOOLS_BODY.tools }
  for (const routing of [BLOCK_T3_CODE, BLOCK_OPENCLAW]) {
    assert.deepEqual(await runProtocol({ routing, body: mixed, headers: CLI_HEADERS }), CLIENT_BLOCKED)
  }
})

test('blocked_clients: T3 Code rejection logs client_blocked and never reaches the scheduler', async () => {
  const logs = []
  let scheduled = false
  const { handler, response } = protocolHarness({
    routing: BLOCK_T3_CODE,
    body: T3_CODE_BODY,
    logs,
    onRun: () => {
      scheduled = true
    },
  })
  response.on = (event, listener) => {
    if (event === 'finish') response.finish = listener
  }
  await handler.handleProtocol(
    {
      method: 'POST',
      url: '/v1/messages',
      headers: { authorization: 'Bearer sk-vm-api', ...CLI_HEADERS },
      apiKeyKind: 'managed',
      apiKeyRecord: { category: 'api' },
      once() {},
      off() {},
    },
    response,
    'anthropic.messages',
    '/v1/messages',
  )
  response.finish?.()
  assert.equal(scheduled, false)
  assert.equal(response.body?.error?.message, '当前不支持 T3 Code 客户端调用 Claude 模型。')
  assert.equal(response.body?.error?.details?.client, 't3_code')
  assert.equal(logs.at(-1).error_code, 'client_blocked')
  assert.equal(logs.at(-1).final_state, 'client_blocked')
  assert.equal(logs.at(-1).status, 403)
})

test('blocked_clients: T3 Code count_tokens uses the same switch before account lookup', async () => {
  const extra = { tools: T3_CODE_TOOLS_BODY.tools }
  const blocked = countTokensDeps(BLOCK_T3_CODE, 'claude-sonnet-5', extra)
  await handleUserCountTokens({ headers: CLI_HEADERS }, {}, blocked.deps)
  assert.equal(blocked.seen.status, 403)
  assert.equal(blocked.seen.body.error.code, 'client_blocked')
  assert.equal(blocked.seen.body.error.details.client, 't3_code')
  assert.equal(blocked.seen.peeked, 0)
  const open = countTokensDeps({}, 'claude-sonnet-5', extra)
  await handleUserCountTokens({ headers: CLI_HEADERS }, {}, open.deps)
  assert.equal(open.seen.status, 200)
})

test('routing patch validates and preserves independent T3 Code and OpenClaw switches', async () => {
  const { blockedClientsFromRouting } = await import('../../src/lib/identity/blocked-clients.mjs')
  const compatibility = { blocked_clients: { openclaw: false, t3_code: true } }
  assert.doesNotMatch(JSON.stringify(validatePersonaRoutingPatch({ compatibility })), /blocked_clients/)
  assert.deepEqual(blockedClientsFromRouting({ compatibility }), ['t3_code'])
  assert.match(
    JSON.stringify(validatePersonaRoutingPatch({ compatibility: { blocked_clients: { t3_code: 'yes' } } })),
    /blocked_clients.t3_code/,
  )
})
