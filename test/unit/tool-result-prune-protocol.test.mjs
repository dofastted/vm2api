import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { claudeLargeColdQuotaGate } from '../../src/lib/scheduler/node-gates.mjs'
import { FailoverRunner } from '../../src/lib/pool/failover-runner.mjs'
import { buildRouting, validatePersonaRoutingPatch } from '../../src/lib/admin/panel-api.mjs'
import { ToolResultPruneCache } from '../../src/lib/protocol/tool-result-prune-cache.mjs'
import { createFailoverMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'

const ORIGINAL = 'file output\n' + '0123456789abcdef'.repeat(900)
const PRUNED = ORIGINAL.slice(0, 4096) + '\n\n[... tool result middle pruned ...]\n\n' + ORIGINAL.slice(-1024)
const resultText = (body) =>
  body.messages
    .flatMap((message) => (Array.isArray(message.content) ? message.content : []))
    .find((block) => block.type === 'tool_result' && block.tool_use_id === 'read-1')?.content

function payload(protocol, content, next = false) {
  const tail = next
    ? [
        { role: 'assistant', content: 'Read it.' },
        { role: 'user', content: 'Continue.' },
      ]
    : []
  if (protocol === 'openai.chat')
    return {
      model: 'claude-opus-5',
      max_tokens: 1024,
      stream: false,
      tools: [{ type: 'function', function: { name: 'read', parameters: { type: 'object' } } }],
      messages: [
        { role: 'user', content: 'Inspect this file.' },
        {
          role: 'assistant',
          content: null,
          tool_calls: [{ id: 'read-1', type: 'function', function: { name: 'read', arguments: '{"path":"a"}' } }],
        },
        { role: 'tool', tool_call_id: 'read-1', content },
        ...tail,
      ],
    }
  return {
    model: 'claude-opus-5',
    max_tokens: 1024,
    stream: false,
    tools: [{ name: 'read', input_schema: { type: 'object' } }],
    messages: [
      { role: 'user', content: 'Inspect this file.' },
      { role: 'assistant', content: [{ type: 'tool_use', id: 'read-1', name: 'read', input: { path: 'a' } }] },
      { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'read-1', content }] },
      ...tail,
    ],
  }
}

async function fixture(
  t,
  {
    enabled = true,
    failSeed = false,
    cacheMib,
    toolPruneCache,
    onQuotaRequest,
    usage,
    sessionMode = 'passthrough',
  } = {},
) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'tool-prune-protocol-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const routing = {
    sticky: { outbound_session: sessionMode },
    compatibility: {
      persona_preset: 'official_full',
      overlay_preset: 'off',
      preserve_pruned_tool_results: enabled,
      ...(cacheMib !== undefined ? { tool_result_prune_cache_mib: cacheMib } : {}),
    },
  }
  const routingFile = path.join(root, 'routing.json')
  fs.writeFileSync(routingFile, JSON.stringify(routing))
  const posted = []
  const logged = []
  let sequence = 0
  const vm = { id: 'fixture-slot', official_cc_inference: 'cli-hop' }
  const scheduler = {
    async selectAndReserve() {
      return { ok: true, vmId: vm.id, accountId: vm.id, vm, exec: { vmId: vm.id, vm, homeDir: root }, release() {} }
    },
    markSuccess() {},
    markCooldown() {},
    releaseAccountSessions() {},
  }
  const runner = new FailoverRunner({
    scheduler,
    schedulerRuntime: createFailoverMockSchedulerRuntime({ scheduler }),
    config: { max_same_account_retries: 0 },
  })
  const handler = createHandleProtocol({
    json(res, status, body) {
      res.statusCode = status
      res.body = body
      return body
    },
    writeSSEHeaders() {},
    readBody: async (req) => {
      if (req.disconnectDuringRead === 'close') req.response.emit('close')
      if (req.disconnectDuringRead === 'aborted') req.emit('aborted')
      return structuredClone(req.body)
    },
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000 },
      paths: { data: root, project: root },
    },
    requestLog: { start: () => ({ request_id: `prune-${++sequence}` }), finish: (_ctx, row) => logged.push(row) },
    stickyRouter: { extractPoolKey: () => null, collectPoolKeys: () => [] },
    accountQuota: { ingestHeaders() {} },
    apiKeyStore: { acquire: () => ({ ok: true }), release() {}, recordUsage() {} },
    apiScheduler: {},
    apiEndpointStore: {},
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfigPath: routingFile,
    routingConfig: routing,
    ...(toolPruneCache ? { toolPruneCache } : {}),
    groupsRepo: { rateMultiplier: () => 1 },
    failoverRunner: {
      run(opts) {
        onQuotaRequest?.(opts.quotaRequest)
        return runner.run({
          ...opts,
          callAttempt({ body }) {
            posted.push(structuredClone(body))
            if (failSeed && posted.length === 1)
              return {
                ok: false,
                status: 400,
                terminalState: 'rejected',
                body: { type: 'error', error: { type: 'invalid_request_error', message: 'fixture rejection' } },
              }
            return {
              ok: true,
              status: 200,
              terminalState: 'verified',
              body: {
                id: 'fixture',
                type: 'message',
                role: 'assistant',
                model: body.model,
                content: [{ type: 'text', text: 'OK' }],
                stop_reason: 'end_turn',
                usage: usage || { input_tokens: 20000, output_tokens: 10 },
              },
            }
          },
        })
      },
    },
  })
  return {
    posted,
    logged,
    routing,
    async request(
      body,
      protocol,
      key = 'test-key',
      session = 'session-00000000-0000-4000-8000-000000000001',
      disconnectDuringRead = null,
    ) {
      const req = Object.assign(new EventEmitter(), {
        method: 'POST',
        url: '/v1/messages',
        body,
        headers: {
          authorization: `Bearer ${key}`,
          'user-agent': 'deepseek-harness/0.2.1',
          'x-client-request-id': session,
          'x-session-id': 'fixture-route',
        },
        apiKeyKind: 'managed',
        apiKeyRecord: { id: key },
        presentedApiKey: key,
      })
      const res = Object.assign(new EventEmitter(), { statusCode: 200, headersSent: false, write() {}, end() {} })
      req.response = res
      req.disconnectDuringRead = disconnectDuringRead
      await handler.handleProtocol(req, res, protocol, req.url)
      if (!disconnectDuringRead) {
        res.emit('finish')
        res.emit('close')
      }
      return res
    },
  }
}

for (const protocol of ['anthropic.messages', 'openai.chat']) {
  test(`${protocol}: restores before persona and quota preparation without mutating caller history`, async (t) => {
    const f = await fixture(t)
    assert.equal((await f.request(payload(protocol, ORIGINAL), protocol)).statusCode, 200)
    const request = payload(protocol, PRUNED, true)
    const before = structuredClone(request)
    assert.equal((await f.request(request, protocol)).statusCode, 200)
    assert.equal(resultText(f.posted[0]), ORIGINAL)
    assert.equal(resultText(f.posted[1]), ORIGINAL)
    assert.deepEqual(request, before)
    assert.deepEqual(f.logged[1].hop_meta.tool_result_prune, { restored: 1, reason: 'restored' })
  })
}

test('disabled protection forwards the caller-pruned text unchanged', async (t) => {
  const f = await fixture(t, { enabled: false })
  await f.request(payload('anthropic.messages', ORIGINAL), 'anthropic.messages')
  await f.request(payload('anthropic.messages', PRUNED, true), 'anthropic.messages')
  assert.equal(resultText(f.posted[1]), PRUNED)
  assert.equal(f.logged[1].hop_meta?.tool_result_prune, undefined)
})

test('a rejected upstream request cannot seed original text', async (t) => {
  const f = await fixture(t, { failSeed: true })
  assert.equal((await f.request(payload('anthropic.messages', ORIGINAL), 'anthropic.messages')).statusCode, 400)
  await f.request(payload('anthropic.messages', PRUNED, true), 'anthropic.messages')
  assert.equal(resultText(f.posted[1]), PRUNED)
})

test('the transport integration isolates different authenticated keys', async (t) => {
  const f = await fixture(t)
  await f.request(payload('anthropic.messages', ORIGINAL), 'anthropic.messages', 'key-a')
  await f.request(payload('anthropic.messages', PRUNED, true), 'anthropic.messages', 'key-b')
  assert.equal(resultText(f.posted[1]), PRUNED)
})

for (const earlyEvent of ['close', 'aborted']) {
  test(`an early ${earlyEvent} before prepare cannot strand the session transaction`, async (t) => {
    const f = await fixture(t)
    const session = 'session-00000000-0000-4000-8000-000000000099'
    await f.request(payload('anthropic.messages', ORIGINAL), 'anthropic.messages', 'test-key', session, earlyEvent)
    await f.request(payload('anthropic.messages', ORIGINAL), 'anthropic.messages', 'test-key', session)
    await f.request(payload('anthropic.messages', PRUNED, true), 'anthropic.messages', 'test-key', session)
    assert.equal(f.logged.length, 2)
    assert.equal(f.logged[0].hop_meta.tool_result_prune.reason, 'cold')
    assert.deepEqual(f.logged[1].hop_meta.tool_result_prune, { restored: 1, reason: 'restored' })
    assert.equal(resultText(f.posted.at(-1)), ORIGINAL)
  })
}

test('routing tool_result_prune_cache_mib applies live to ToolResultPruneCache and validates cleanly', async (t) => {
  const cache = new ToolResultPruneCache()
  assert.equal(cache.maxBytes, 32 * 1024 * 1024)
  const f = await fixture(t, { cacheMib: 64, toolPruneCache: cache })
  await f.request(payload('anthropic.messages', ORIGINAL), 'anthropic.messages')
  assert.equal(cache.maxBytes, 64 * 1024 * 1024)

  f.routing.compatibility.tool_result_prune_cache_mib = 128
  await f.request(payload('anthropic.messages', PRUNED, true), 'anthropic.messages')
  assert.equal(cache.maxBytes, 128 * 1024 * 1024)

  f.routing.compatibility.tool_result_prune_cache_mib = 16
  await f.request(payload('anthropic.messages', ORIGINAL), 'anthropic.messages')
  assert.equal(cache.maxBytes, 16 * 1024 * 1024)

  for (const mib of [16, 32, 64, 128]) {
    assert.deepEqual(
      validatePersonaRoutingPatch({
        compatibility: { preserve_pruned_tool_results: true, tool_result_prune_cache_mib: mib },
      }),
      [],
    )
  }
  assert.match(
    validatePersonaRoutingPatch({ compatibility: { preserve_pruned_tool_results: 'yes' } })[0],
    /preserve_pruned_tool_results/,
  )
  for (const bad of [0, 8, 24, 256, '32', true]) {
    assert.match(
      validatePersonaRoutingPatch({ compatibility: { tool_result_prune_cache_mib: bad } })[0],
      /tool_result_prune_cache_mib/,
    )
  }

  const presentedDefault = await buildRouting({
    routingConfig: { compatibility: {} },
    stickyRouter: { stats: () => ({}) },
  })
  assert.equal(presentedDefault.data.compatibility.preserve_pruned_tool_results, false)
  assert.equal(presentedDefault.data.compatibility.tool_result_prune_cache_mib, 32)

  const presentedCustom = await buildRouting({
    routingConfig: { compatibility: { preserve_pruned_tool_results: true, tool_result_prune_cache_mib: 128 } },
    stickyRouter: { stats: () => ({}) },
  })
  assert.equal(presentedCustom.data.compatibility.preserve_pruned_tool_results, true)
  assert.equal(presentedCustom.data.compatibility.tool_result_prune_cache_mib, 128)
})

test('a verified large cache read protects a short continuation across outbound session IDs', async (t) => {
  const protocol = 'anthropic.messages'
  const first = payload(protocol, 'tail')
  first.messages[0].content = 'history'.repeat(50000)
  const follow = structuredClone(first)
  follow.messages.push({ role: 'assistant', content: 'OK' }, { role: 'user', content: 'Continue.' })
  let observed
  const f = await fixture(t, {
    sessionMode: 'rebuild',
    enabled: false,
    usage: { input_tokens: 7, cache_read_input_tokens: 110000, output_tokens: 1 },
    onQuotaRequest: (quotaRequest) => {
      observed = ['fixture-slot', 'other-account'].map((accountId) =>
        claudeLargeColdQuotaGate({
          vm: { id: 'fixture-slot' },
          account: { unified: { account_tier: 'pro', headers: { '5h': { utilization: 0.87, status: 'allowed' } } } },
          accountId,
          routing: { quota: { block_on_5h: true }, tiers: { pro: { limit_5h: 0.9 } } },
          quotaRequest,
        }),
      )
    },
  })
  assert.equal((await f.request(first, protocol, 'quota-guard-test')).statusCode, 200)
  assert.equal(observed[0], 'quota_guard_request_too_large')
  assert.equal((await f.request(follow, protocol, 'quota-guard-test')).statusCode, 200)
  assert.equal(observed[0], null)
  assert.equal(observed[1], 'quota_guard_request_too_large')
  await f.request(follow, protocol, 'unrelated-key')
  assert.equal(observed[0], 'quota_guard_request_too_large')
})
