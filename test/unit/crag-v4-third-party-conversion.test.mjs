import { OFFICIAL_CLI_VERSION } from '../../src/lib/identity/vm-identity.mjs'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { SchedulerPoolsRepo } from '../../src/lib/db/repos/scheduler-pools-repo.mjs'
import { sealClaudeCodeCch } from '../../src/lib/identity/cch.mjs'
import {
  CRS_OFFICIAL_CLI_SYSTEM,
  applyCrsUnofficialPersona,
  computeClaudeCodeFingerprint,
} from '../../src/lib/identity/crs-persona.mjs'
import { computeFingerprintFromTextUtf16 } from '../../src/lib/identity/official-cc-verifier.mjs'
import { FailoverRunner } from '../../src/lib/pool/failover-runner.mjs'
import { restoreToolNames, restoreToolNamesInSSELine } from '../../src/lib/protocol/anthropic-policy.mjs'
import { prepareCragPrintBody } from '../../src/lib/protocol/crag-print-prompt.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { prepareCliHopBody, prepareOutboundEnvelope } from '../../src/lib/protocol/outbound-attempt.mjs'
import { resolvePoolSystemPromptPolicy } from '../../src/lib/protocol/pool-prompt-policy.mjs'
import { dedupAndRelocateSystemForFixedOfficial } from '../../src/lib/protocol/third-party-system.mjs'
import { prepareWorkerPayload } from '../../src/lib/transport/go-worker-client.mjs'
import { clearRustHealthCache, rememberRustHealth } from '../../src/lib/transport/kernel-router.mjs'
import { createFailoverMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'

import { useGlobalTestDatabase } from '../lib/pg-test-db.mjs'

useGlobalTestDatabase()

const HEADLESS_V4_CAPS = [
  'generation_controls_v3',
  'headless_claude_bridge_v1',
  'count_tokens_v1',
  'native_handoff_v1',
  'provider_result_v2',
  'provider_managed_tools_v1',
  'request_safeguards',
  'request_speed',
]

const LEGACY_V3_CAPS = [
  'generation_controls_v3',
  'linux_tui_native_queue',
  'prompt_append',
  'prompt_replace',
  'prompt_replace_empty',
]

function makeCragHealth(capabilities = HEADLESS_V4_CAPS, extra = {}) {
  return {
    ok: true,
    ready: true,
    status: 'ready',
    cli_pid: 22222,
    ready_slots: 10,
    runtime_variant: 'crag-v2',
    transport: capabilities.includes('headless_claude_bridge_v1') ? 'headless_bridge' : 'print',
    capabilities,
    ...extra,
  }
}

function makePoolsRepo(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-v4-pools-db-'))
  const store = new ApiKeyStore({ dataDir: dir })
  t.after(() => {
    try {
      store.close?.()
    } catch {}
    try {
      store.db?.close?.()
    } catch {}
    fs.rmSync(dir, { recursive: true, force: true })
  })
  return new SchedulerPoolsRepo(store.db)
}

function makeCherryStudio19Tools() {
  const unprefixed = [
    {
      name: 'automation_repl',
      description: 'Execute automation in cherry-browser and cherry-computer.',
      input_schema: { type: 'object', properties: { code: { type: 'string' } } },
      eager_input_streaming: true,
    },
    {
      name: 'automation_repl_reset',
      description: 'Reset automation REPL state.',
      input_schema: { type: 'object', properties: {} },
      eager_input_streaming: true,
    },
    {
      name: 'fs_read',
      description: 'Read file content.',
      input_schema: { type: 'object', properties: { path: { type: 'string' } } },
      eager_input_streaming: true,
    },
    {
      name: 'mcp_resource_list',
      description: 'List MCP resources.',
      input_schema: { type: 'object', properties: {} },
      eager_input_streaming: true,
    },
    {
      name: 'mcp_resource_read',
      description: 'Read MCP resource.',
      input_schema: { type: 'object', properties: { uri: { type: 'string' } } },
      eager_input_streaming: true,
    },
  ]
  const prefixed = [
    {
      name: 'mcp__CherryPython__pythonExecute_1',
      description: 'Run python snippet.',
      input_schema: { type: 'object', properties: { code: { type: 'string' } } },
      eager_input_streaming: true,
    },
    ...Array.from({ length: 13 }, (_, i) => ({
      name: `mcp__grokSearch__tool_${i + 1}`,
      description: `Grok search tool ${i + 1}.`,
      input_schema: { type: 'object', properties: { q: { type: 'string' } } },
      eager_input_streaming: true,
    })),
  ]
  return [...unprefixed, ...prefixed]
}

function makeResponse() {
  const res = {
    headersSent: false,
    statusCode: 0,
    status: 0,
    headers: {},
    body: null,
    chunks: [],
    writableEnded: false,
    destroyed: false,
    setHeader(k, v) {
      res.headers[String(k).toLowerCase()] = v
    },
    writeHead(status, headers = {}) {
      res.statusCode = status
      res.status = status
      res.headersSent = true
      for (const [k, v] of Object.entries(headers)) res.headers[String(k).toLowerCase()] = v
    },
    write(chunk) {
      res.headersSent = true
      res.chunks.push(String(chunk))
      return true
    },
    end(chunk) {
      if (chunk) res.write(chunk)
      res.headersSent = true
      res.writableEnded = true
    },
    on() {},
    once() {},
    off() {},
  }
  return res
}

function createProtocolHarness(
  t,
  { routing, vm, health, rustPromptPolicy = null, resolvedPoolId = null, poolsRepo = null, onCallAttempt },
) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'crag-v4-3p-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  clearRustHealthCache()
  t.after(() => clearRustHealthCache())

  const routingFile = path.join(root, 'routing.json')
  fs.writeFileSync(routingFile, JSON.stringify(routing))

  const exec = { vmId: vm.id, vm, homeDir: root, workerStatus: health }
  if (health) rememberRustHealth(exec, { ok: true, health })

  const scheduler = {
    async selectAndReserve() {
      return {
        ok: true,
        vmId: vm.id,
        accountId: vm.id,
        vm,
        exec,
        ...(resolvedPoolId ? { resolvedPoolId } : {}),
        ...(rustPromptPolicy ? { promptPolicy: rustPromptPolicy } : {}),
        release() {},
      }
    },
    markSuccess() {},
    markCooldown() {},
    releaseAccountSessions() {},
  }
  const baseRt = createFailoverMockSchedulerRuntime({ scheduler })
  const schedulerRuntime = {
    ...baseRt,
    async acquireNode(params, opts) {
      const lease = await baseRt.acquireNode(params, opts)
      return {
        ...lease,
        ...(resolvedPoolId ? { resolved_pool_id: resolvedPoolId } : {}),
        ...(rustPromptPolicy ? { prompt_policy: rustPromptPolicy } : {}),
      }
    },
  }
  const runner = new FailoverRunner({
    scheduler,
    schedulerRuntime,
    config: { max_same_account_retries: 0 },
  })

  return async function invoke({
    body,
    headers,
    apiKeyRecord = { id: 'key_test' },
    protocol = 'anthropic.messages',
    rawBodyBytes,
  }) {
    const res = makeResponse()
    const captured = []
    const handler = createHandleProtocol({
      json(_res, status, payload) {
        res.status = status
        res.statusCode = status
        res.body = payload
        return payload
      },
      writeSSEHeaders(_res, extraHeaders = {}) {
        res.writeHead(200, { 'content-type': 'text/event-stream', ...(extraHeaders || {}) })
      },
      readBody: async () => structuredClone(body),
      requireAuth: () => true,
      cfg: {
        rewrite: { enabled: false },
        intercept: { rules: [] },
        distill: { enabled: false },
        limits: { max_body_bytes: 2 * 1024 * 1024, upstream_timeout_ms: 2000 },
        paths: { data: root, project: root },
      },
      ...(poolsRepo ? { poolsRepo } : {}),
      vms: [vm],
      requestLog: { start: () => ({ request_id: 'crag-v4-test-req' }), finish() {} },
      stickyRouter: { extractPoolKey: () => null, collectPoolKeys: () => [] },
      accountQuota: { ingestHeaders() {} },
      apiKeyStore: { acquire: () => ({ ok: true }), release() {}, recordUsage() {} },
      apiScheduler: {},
      apiEndpointStore: {},
      stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
      routingConfigPath: routingFile,
      routingConfig: routing,
      groupsRepo: { rateMultiplier: () => 1 },
      failoverRunner: {
        run(opts) {
          return runner.run({
            ...opts,
            async callAttempt(callCtx) {
              captured.push({
                hopBody: structuredClone(callCtx.body),
                attemptMeta: callCtx.attemptMeta,
              })
              if (onCallAttempt) return onCallAttempt(callCtx, { exec, routing, headers })
              return {
                ok: true,
                status: 200,
                terminalState: 'verified',
                body: {
                  id: 'msg_ok',
                  type: 'message',
                  role: 'assistant',
                  model: body.model,
                  content: [{ type: 'text', text: 'ok' }],
                  stop_reason: 'end_turn',
                  usage: { input_tokens: 10, output_tokens: 2 },
                },
              }
            },
          })
        },
      },
    })

    await handler.handleProtocol(
      {
        method: 'POST',
        url: '/v1/messages',
        headers,
        ...(rawBodyBytes !== undefined ? { rawBodyBytes } : {}),
        apiKeyKind: 'managed',
        apiKeyRecord,
        once() {},
        off() {},
      },
      res,
      protocol,
      '/v1/messages',
    )
    return { res, captured }
  }
}

test('RC-3 + RC-2 live 74d26aa4 reproduction: Cherry Studio / magpie/dev 19 tools rewrite to mcp__ on CRAG V4 (with & without system) and restore on JSON & SSE', async (t) => {
  const vm = {
    id: 'vm-34',
    node_id: 'node-ph24',
    dataplane: 'wrap',
    official_cc_inference: 'cli-hop',
    timezone: 'Asia/Shanghai',
    locale: 'en_US.UTF-8',
  }
  const health = makeCragHealth(HEADLESS_V4_CAPS)
  const routing = {
    sticky: { outbound_session: 'passthrough' },
    compatibility: {
      persona_preset: 'official_full',
      official_cc_passthrough: false,
      claude_code_only: false,
      crag_strict_passthrough: false,
      cache_ttl: '1h',
    },
  }
  const tools19 = makeCherryStudio19Tools()
  assert.equal(tools19.length, 19)

  const invoke = createProtocolHarness(t, {
    routing,
    vm,
    health,
    onCallAttempt({ body, attemptMeta }) {
      const wireResponse = {
        id: 'msg_74d26aa4_fixed',
        type: 'message',
        role: 'assistant',
        model: body.model,
        content: [
          { type: 'tool_use', id: 'toolu_1', name: 'mcp__automation_repl', input: { code: '1+1' } },
          { type: 'tool_use', id: 'toolu_2', name: 'mcp__resource_list', input: {} },
          {
            type: 'tool_search_tool_result',
            tool_use_id: 'srvtoolu_1',
            tool_references: [{ type: 'tool_reference', tool_name: 'mcp__fs_read' }],
          },
        ],
        stop_reason: 'tool_use',
        usage: { input_tokens: 100, output_tokens: 20 },
      }
      return {
        ok: true,
        status: 200,
        terminalState: 'verified',
        body: restoreToolNames(wireResponse, attemptMeta?.toolNames || {}),
      }
    },
  })

  // 1. Exact 74d26aa4 payload: no system, adaptive thinking, 19 Cherry Studio tools, magpie/dev + structured-outputs beta
  const baseBody = {
    model: 'claude-opus-5-5',
    max_tokens: 128000,
    stream: false,
    thinking: { type: 'adaptive', display: 'summarized' },
    tools: tools19,
    messages: [
      { role: 'user', content: [{ type: 'text', text: 'hi', cache_control: { type: 'ephemeral' } }] },
      {
        role: 'assistant',
        content: [
          { type: 'tool_use', id: 'toolu_prev', name: 'fs_read', input: { path: '/etc/hosts' } },
          {
            type: 'tool_search_tool_result',
            tool_use_id: 'srv_prev',
            tool_references: [{ type: 'tool_reference', tool_name: 'mcp_resource_list' }],
          },
        ],
      },
      {
        role: 'user',
        content: [{ type: 'tool_result', tool_use_id: 'toolu_prev', content: '127.0.0.1 localhost' }],
      },
    ],
  }
  const magpieHeaders = {
    authorization: 'Bearer sk-vm-test',
    'user-agent': 'magpie/dev',
    'anthropic-version': '2023-06-01',
    'anthropic-beta': 'structured-outputs-2025-11-13',
  }

  const runNoSys = await invoke({ body: baseBody, headers: magpieHeaders })
  assert.equal(runNoSys.res.status, 200, JSON.stringify(runNoSys.res.body))
  const sentNoSys = runNoSys.captured[0].hopBody
  const sentNames = sentNoSys.tools.map((tool) => tool.name)
  assert.deepEqual(sentNames.slice(0, 5), [
    'mcp__automation_repl',
    'mcp__automation_repl_reset',
    'mcp__fs_read',
    'mcp__resource_list',
    'mcp__resource_read',
  ])
  assert.equal(sentNames[5], 'mcp__CherryPython__pythonExecute_1')
  assert.ok(sentNames.every((name) => name.startsWith('mcp__')))
  assert.equal(sentNoSys.messages[1].content[0].name, 'mcp__fs_read')
  assert.equal(sentNoSys.messages[1].content[1].tool_references[0].tool_name, 'mcp__resource_list')
  assert.equal(sentNoSys.crag_persona_preset, 'official_full')
  assert.equal('system' in sentNoSys, false)
  assert.equal(runNoSys.captured[0].attemptMeta.stripClientBeta, true)

  // Non-stream JSON response restored to client tool names
  assert.equal(runNoSys.res.body.content[0].name, 'automation_repl')
  assert.equal(runNoSys.res.body.content[1].name, 'mcp_resource_list')
  assert.equal(runNoSys.res.body.content[2].tool_references[0].tool_name, 'fs_read')

  // Forced tool_choice also rewrites to mcp__<name> (model supporting disabled thinking)
  const runForcedChoice = await invoke({
    body: {
      ...baseBody,
      model: 'claude-sonnet-4-6',
      thinking: { type: 'disabled' },
      tool_choice: { type: 'tool', name: 'automation_repl' },
    },
    headers: magpieHeaders,
  })
  assert.equal(runForcedChoice.res.status, 200, JSON.stringify(runForcedChoice.res.body))
  assert.equal(runForcedChoice.captured[0].hopBody.tool_choice.name, 'mcp__automation_repl')

  // SSE restoration restores both tool_use and tool_search_tool_result.tool_references
  const toolNamesMap = runNoSys.captured[0].attemptMeta.toolNames
  const sseToolUse = restoreToolNamesInSSELine(
    `data: ${JSON.stringify({
      type: 'content_block_start',
      index: 0,
      content_block: { type: 'tool_use', id: 'toolu_sse_1', name: 'mcp__automation_repl', input: {} },
    })}`,
    toolNamesMap,
  )
  assert.equal(JSON.parse(sseToolUse.slice(5)).content_block.name, 'automation_repl')

  const sseSearchRef = restoreToolNamesInSSELine(
    `data: ${JSON.stringify({
      type: 'content_block_start',
      index: 1,
      content_block: {
        type: 'tool_search_tool_result',
        tool_use_id: 'srv_sse_1',
        tool_references: [
          { type: 'tool_reference', tool_name: 'mcp__resource_list' },
          { type: 'tool_reference', tool_name: 'mcp__fs_read' },
        ],
      },
    })}`,
    toolNamesMap,
  )
  assert.deepEqual(
    JSON.parse(sseSearchRef.slice(5)).content_block.tool_references.map((r) => r.tool_name),
    ['mcp_resource_list', 'fs_read'],
  )

  // 2. With third-party system prompt: system is relocated into messages[0], client prose scrubbed (V13), AND 1-line placeholder is stripped (RC-2)
  const runWithSys = await invoke({
    body: {
      ...baseBody,
      system: [{ type: 'text', text: 'You are Cherry Studio, an AI desktop assistant.' }],
    },
    headers: magpieHeaders,
  })
  assert.equal(runWithSys.res.status, 200, JSON.stringify(runWithSys.res.body))
  const sentWithSys = runWithSys.captured[0].hopBody
  assert.equal(
    'system' in sentWithSys,
    false,
    '1-line official CLI placeholder must be stripped so CRAG V4 injects tui_system_template',
  )
  assert.equal(sentWithSys.crag_persona_preset, 'official_full')
  assert.equal(
    sentWithSys.messages[0].content[0].text,
    '<system-reminder>\nYou are Cherry Studio, an AI desktop assistant.\n</system-reminder>',
  )
  assert.ok(sentWithSys.tools.every((tool) => tool.name.startsWith('mcp__')))
})

test('RC-3: Official CC tools stay untouched on CRAG V4 (only stray mcp_* normalized), and legacy CRAG V3 keeps preserveToolNames=true', async (t) => {
  const routing = {
    sticky: { outbound_session: 'passthrough' },
    compatibility: {
      persona_preset: 'official_full',
      official_cc_passthrough: false,
      crag_strict_passthrough: false,
    },
  }
  const vm = { id: 'vm-cc', node_id: 'node-1', dataplane: 'wrap', official_cc_inference: 'cli-hop' }

  const invokeV4 = createProtocolHarness(t, {
    routing,
    vm,
    health: makeCragHealth(HEADLESS_V4_CAPS),
  })
  const sessionId = '11111111-1111-4111-8111-111111111111'
  const deviceId = '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'
  const officialRes = await invokeV4({
    body: {
      model: 'claude-sonnet-5-5',
      max_tokens: 1024,
      stream: false,
      system: [{ type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM }],
      tools: [
        { name: 'Bash', input_schema: { type: 'object' } },
        { name: 'Read', input_schema: { type: 'object' } },
        { name: 'Edit', input_schema: { type: 'object' } },
        { name: 'mcp__server__stray_tool', input_schema: { type: 'object' } },
      ],
      messages: [{ role: 'user', content: 'hi' }],
      metadata: {
        user_id: JSON.stringify({ device_id: deviceId, account_uuid: '', session_id: sessionId }),
      },
    },
    headers: {
      authorization: 'Bearer sk-cc',
      'user-agent': 'claude-cli/2.1.321 (external, cli)',
      'anthropic-version': '2023-06-01',
      'anthropic-dangerous-direct-browser-access': 'true',
      'anthropic-beta': 'claude-code-20250219,oauth-2025-04-20',
      'x-app': 'cli',
      'x-stainless-lang': 'js',
      'x-stainless-os': 'Linux',
      'x-stainless-arch': 'x64',
      'x-stainless-runtime': 'node',
      'x-stainless-runtime-version': 'v24.3.0',
      'x-stainless-package-version': '0.128.0',
      'x-stainless-retry-count': '0',
      'x-stainless-timeout': '600',
      'x-claude-code-session-id': sessionId,
    },
  })
  assert.equal(officialRes.res.status, 200, JSON.stringify(officialRes.res.body))
  assert.deepEqual(
    officialRes.captured[0].hopBody.tools.map((tool) => tool.name),
    ['Bash', 'Read', 'Edit', 'mcp__server__stray_tool'],
  )

  // Legacy CRAG V3 (without headless_claude_bridge_v1) still preserves raw tool names for its CLI MCP wrapper
  const invokeV3 = createProtocolHarness(t, {
    routing,
    vm: { ...vm, id: 'vm-v3' },
    health: makeCragHealth(LEGACY_V3_CAPS),
  })
  const v3Res = await invokeV3({
    body: {
      model: 'claude-sonnet-5-5',
      max_tokens: 1024,
      stream: false,
      tools: [{ name: 'automation_repl', input_schema: { type: 'object' } }],
      messages: [{ role: 'user', content: 'hi' }],
    },
    headers: { authorization: 'Bearer sk-3p', 'user-agent': 'magpie/dev' },
  })
  assert.equal(v3Res.res.status, 200, JSON.stringify(v3Res.res.body))
  assert.equal(v3Res.captured[0].attemptMeta.cragPrint, true)
  assert.deepEqual(
    v3Res.captured[0].hopBody.tools.map((tool) => tool.name),
    ['automation_repl'],
  )
})

test('RC-2: prepareCragPrintBody strips relocated 1-line official CLI identity placeholder on V4 (official/append/inherit_global + providerCompat) and V3 (official/append)', () => {
  const placeholderBody = {
    model: 'claude-opus-5-5',
    system: [{ type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM }],
    messages: [
      {
        role: 'user',
        content: [
          { type: 'text', text: 'You are Cherry Studio.' },
          { type: 'text', text: 'hi' },
        ],
      },
    ],
  }
  const officialPool = resolvePoolSystemPromptPolicy({
    id: 'pool_off',
    provider_scope: 'anthropic',
    system_prompt_mode: 'official',
    system_prompt_preset: 'official_full',
  })
  const appendPool = resolvePoolSystemPromptPolicy({
    id: 'pool_app',
    provider_scope: 'anthropic',
    system_prompt_mode: 'append',
    system_prompt_text: 'POOL_APPEND_RULE',
  })
  const emptyAppendPool = resolvePoolSystemPromptPolicy({
    id: 'pool_app_empty',
    provider_scope: 'anthropic',
    system_prompt_mode: 'append',
    system_prompt_text: '',
  })

  // 1. V4 official_full / inherit_global / pool official -> strips placeholder & sets official_full
  for (const promptPolicy of [null, officialPool]) {
    const out = prepareCragPrintBody(placeholderBody, {
      preset: 'official_full',
      officialPassthrough: false,
      capabilities: HEADLESS_V4_CAPS,
      promptPolicy,
    })
    assert.equal('system' in out, false)
    assert.equal(out.crag_persona_preset, 'official_full')
  }

  // 2. V4 append with text -> strips placeholder (keeps only pool text) & sets official_full even with providerCompat=true
  const providerCompatBody = {
    ...placeholderBody,
    tools: [{ type: 'web_search_20250305', name: 'web_search', max_uses: 2 }],
  }
  for (const [label, inputBody, caps] of [
    ['normal', placeholderBody, HEADLESS_V4_CAPS],
    ['providerCompat', providerCompatBody, [...HEADLESS_V4_CAPS, 'provider_managed_tools_v1']],
  ]) {
    const out = prepareCragPrintBody(inputBody, {
      preset: 'official_full',
      officialPassthrough: false,
      capabilities: caps,
      promptPolicy: appendPool,
    })
    assert.deepEqual(out.system, [{ type: 'text', text: 'POOL_APPEND_RULE' }], label)
    assert.equal(out.crag_persona_preset, 'official_full', label)
  }

  // 3. V4 append with empty pool text -> strips placeholder & sets official_full
  const emptyAppendOut = prepareCragPrintBody(placeholderBody, {
    preset: 'official_full',
    officialPassthrough: false,
    capabilities: HEADLESS_V4_CAPS,
    promptPolicy: emptyAppendPool,
  })
  assert.equal('system' in emptyAppendOut, false)
  assert.equal(emptyAppendOut.crag_persona_preset, 'official_full')

  // 4. Legacy V3 explicit pool mode=official -> strips placeholder, no crag_prompt emitted
  const v3Official = prepareCragPrintBody(placeholderBody, {
    preset: 'official_full',
    officialPassthrough: false,
    capabilities: LEGACY_V3_CAPS,
    promptPolicy: officialPool,
  })
  assert.equal('system' in v3Official, false)
  assert.equal(v3Official.crag_prompt, undefined)

  // 5. Legacy V3 explicit pool mode=append -> strips placeholder before appending pool text
  const v3Append = prepareCragPrintBody(placeholderBody, {
    preset: 'official_full',
    officialPassthrough: false,
    capabilities: LEGACY_V3_CAPS,
    promptPolicy: appendPool,
  })
  assert.equal('system' in v3Append, false)
  assert.deepEqual(v3Append.crag_prompt, { mode: 'append', text: 'POOL_APPEND_RULE' })
})

test('RC-4.1: Cross-pool fallback/downgrade from passthrough origin pool to official target pool relocates third-party system on CRAG V4, cli-hop, and http OAuth', async (t) => {
  const poolsRepo = makePoolsRepo(t)
  poolsRepo.insert({
    id: 'pool_origin_pass',
    name: 'Origin Passthrough',
    provider_scope: 'anthropic',
    system_prompt_mode: 'passthrough',
  })
  poolsRepo.setMembers('pool_origin_pass', [{ node_type: 'claude_vm', node_id: 'vm-fb' }])

  poolsRepo.insert({
    id: 'pool_origin_off',
    name: 'Origin Official',
    provider_scope: 'anthropic',
    system_prompt_mode: 'official',
    system_prompt_preset: 'official_full',
  })
  poolsRepo.setMembers('pool_origin_off', [{ node_type: 'claude_vm', node_id: 'vm-fb' }])

  const targetOfficialRustPolicy = {
    pool_id: 'pool_target_official',
    mode: 'official',
    preset: 'official_full',
    source: 'pool',
  }
  const routing = {
    sticky: { outbound_session: 'passthrough' },
    compatibility: {
      persona_preset: 'official_full',
      crag_persona_preset: 'official_full',
      official_cc_passthrough: false,
      claude_code_only: false,
    },
  }
  const apiKeyRecord = {
    id: 'key_fb',
    group_type: 'anthropic',
    pool_binding_mode: 'strict_pool',
    default_pool_id: 'pool_origin_pass',
    allowed_pool_ids: ['pool_origin_pass'],
  }
  const thirdPartyPrompt = 'You are OpenCode, a third-party coding harness.'
  const reqBody = {
    model: 'claude-sonnet-5-5',
    max_tokens: 1024,
    stream: false,
    system: [{ type: 'text', text: thirdPartyPrompt }],
    messages: [{ role: 'user', content: 'Fix the bug' }],
  }
  const reqHeaders = { authorization: 'Bearer sk-fb', 'user-agent': 'OpenCode/2.0' }

  // 1. CRAG V4 fallback from passthrough -> official relocates third-party system & strips placeholder
  const invokeCrag = createProtocolHarness(t, {
    routing,
    vm: {
      id: 'vm-fb',
      node_id: 'node-1',
      platform: 'anthropic',
      dataplane: 'wrap',
      status: 'running',
      schedulable: true,
      official_cc_inference: 'cli-hop',
    },
    health: makeCragHealth(HEADLESS_V4_CAPS),
    rustPromptPolicy: targetOfficialRustPolicy,
    resolvedPoolId: 'pool_target_official',
    poolsRepo,
  })
  const cragRes = await invokeCrag({ body: reqBody, headers: reqHeaders, apiKeyRecord })
  assert.equal(cragRes.res.status, 200, JSON.stringify(cragRes.res.body))
  assert.equal(cragRes.captured[0].attemptMeta.cragPrint, true)
  assert.equal('system' in cragRes.captured[0].hopBody, false)
  assert.equal(cragRes.captured[0].hopBody.crag_persona_preset, 'official_full')
  assert.equal(
    cragRes.captured[0].hopBody.messages[0].content[0].text,
    `<system-reminder>\n${thirdPartyPrompt}\n</system-reminder>`,
  )

  // 2. cli-hop fallback from passthrough -> official relocates third-party system out of top-level system[]
  const invokeCliHop = createProtocolHarness(t, {
    routing,
    vm: {
      id: 'vm-fb',
      node_id: 'node-1',
      platform: 'anthropic',
      dataplane: 'wrap',
      status: 'running',
      schedulable: true,
      official_cc_inference: 'cli-hop',
    },
    health: {
      ok: true,
      ready: true,
      status: 'ready',
      cli_pid: 22222,
      ready_slots: 10,
      runtime_variant: 'cli-node',
      capabilities: [],
    },
    rustPromptPolicy: targetOfficialRustPolicy,
    resolvedPoolId: 'pool_target_official',
    poolsRepo,
  })
  const cliHopRes = await invokeCliHop({ body: reqBody, headers: reqHeaders, apiKeyRecord })
  assert.equal(cliHopRes.res.status, 200, JSON.stringify(cliHopRes.res.body))
  assert.equal(cliHopRes.captured[0].attemptMeta.cragPrint, false)
  const cliSystemText = JSON.stringify(cliHopRes.captured[0].hopBody.system || '')
  assert.equal(cliSystemText.includes(thirdPartyPrompt), false, 'third-party prompt must not stay in cli-hop system[]')
  assert.equal(JSON.stringify(cliHopRes.captured[0].hopBody.messages[0]).includes(thirdPartyPrompt), true)

  // 3. HTTP OAuth fallback from passthrough -> official relocates third-party system out of top-level system[]
  const invokeHttp = createProtocolHarness(t, {
    routing,
    vm: {
      id: 'vm-fb',
      node_id: 'node-1',
      platform: 'anthropic',
      dataplane: 'wrap',
      status: 'running',
      schedulable: true,
      official_cc_inference: 'http',
    },
    health: null,
    rustPromptPolicy: targetOfficialRustPolicy,
    resolvedPoolId: 'pool_target_official',
    poolsRepo,
  })
  const httpRes = await invokeHttp({ body: reqBody, headers: reqHeaders, apiKeyRecord })
  assert.equal(httpRes.res.status, 200, JSON.stringify(httpRes.res.body))
  const httpSystemText = JSON.stringify(httpRes.captured[0].hopBody.system || '')
  assert.equal(httpSystemText.includes(thirdPartyPrompt), false, 'third-party prompt must not stay in http system[]')
  assert.equal(JSON.stringify(httpRes.captured[0].hopBody.messages[0]).includes(thirdPartyPrompt), true)

  // 4. Reverse: official origin pool -> passthrough target pool keeps caller system intact (un-relocated)
  const invokeReverse = createProtocolHarness(t, {
    routing,
    vm: {
      id: 'vm-fb',
      node_id: 'node-1',
      platform: 'anthropic',
      dataplane: 'wrap',
      status: 'running',
      schedulable: true,
      official_cc_inference: 'cli-hop',
    },
    health: makeCragHealth(HEADLESS_V4_CAPS),
    rustPromptPolicy: { pool_id: 'pool_pass_target', mode: 'passthrough', source: 'pool' },
    resolvedPoolId: 'pool_pass_target',
    poolsRepo,
  })
  const reverseRes = await invokeReverse({
    body: reqBody,
    headers: reqHeaders,
    apiKeyRecord: { ...apiKeyRecord, default_pool_id: 'pool_origin_off', allowed_pool_ids: ['pool_origin_off'] },
  })
  assert.equal(reverseRes.res.status, 200, JSON.stringify(reverseRes.res.body))
  assert.deepEqual(reverseRes.captured[0].hopBody.system, [{ type: 'text', text: thirdPartyPrompt }])
  assert.deepEqual(reverseRes.captured[0].hopBody.messages, [
    { role: 'user', content: [{ type: 'text', text: 'Fix the bug' }] },
  ])
})

test('RC-4.2: Custom persona_templates on CRAG V4 relocates id="caller_system" into messages[0] and never leaks third-party prompt into crag_prompt.blocks', async (t) => {
  const templateWithCallerSystem = {
    compatibility: {
      persona_preset: 'official_full',
      crag_persona_preset: 'official_full',
      persona_templates: {
        official_full: [
          { id: 'billing', type: 'text', text: '{{billing}}' },
          { id: 'identity', type: 'text', text: '{{identity_cli}}' },
          {
            id: 'harness',
            type: 'text',
            text: 'Custom official harness instructions.',
            cache_control: { type: 'ephemeral', ttl: '1h' },
          },
          {
            id: 'caller_system',
            drop_if_empty: true,
            type: 'text',
            text: '<system-reminder>\n{{caller_system}}\n</system-reminder>\n',
          },
        ],
      },
    },
  }

  // Unit level: prepareCragPrintBody relocates caller_system block to messages[0]
  const printed = prepareCragPrintBody(
    {
      model: 'claude-sonnet-5-5',
      system: [{ type: 'text', text: 'You are OpenCode, a third-party coding agent.' }],
      messages: [{ role: 'user', content: 'Fix bug' }],
    },
    {
      preset: 'official_full',
      officialPassthrough: false,
      capabilities: HEADLESS_V4_CAPS,
      routing: templateWithCallerSystem,
      cacheTtl: '1h',
    },
  )
  assert.equal('system' in printed, false)
  assert.equal(printed.crag_prompt.mode, 'replace')
  assert.equal(
    printed.crag_prompt.blocks.some((b) => b.text.includes('OpenCode')),
    false,
    'id=caller_system must never leak third-party prompt into crag_prompt.blocks',
  )
  assert.deepEqual(
    printed.crag_prompt.blocks.map((b) => b.text),
    [CRS_OFFICIAL_CLI_SYSTEM, 'Custom official harness instructions.'],
  )
  assert.match(JSON.stringify(printed.messages[0]), /<system-reminder>[\s\S]*OpenCode[\s\S]*<\/system-reminder>/)

  // End-to-end handleProtocol with custom template WITHOUT caller_system block still relocates third-party prompt to messages[0]
  const templateWithoutCaller = {
    sticky: { outbound_session: 'passthrough' },
    compatibility: {
      persona_preset: 'official_full',
      crag_persona_preset: 'official_full',
      official_cc_passthrough: false,
      persona_templates: {
        official_full: [
          { id: 'billing', type: 'text', text: '{{billing}}' },
          { id: 'identity', type: 'text', text: '{{identity_cli}}' },
          { id: 'custom_body', type: 'text', text: 'Fixed custom system block.' },
        ],
      },
    },
  }
  const invoke = createProtocolHarness(t, {
    routing: templateWithoutCaller,
    vm: { id: 'vm-tpl', node_id: 'node-1', dataplane: 'wrap', official_cc_inference: 'cli-hop' },
    health: makeCragHealth(HEADLESS_V4_CAPS),
  })
  const res = await invoke({
    body: {
      model: 'claude-sonnet-5-5',
      max_tokens: 1024,
      stream: false,
      system: [{ type: 'text', text: 'You are Cline, an autonomous agent.' }],
      messages: [{ role: 'user', content: 'Explain this file' }],
    },
    headers: { authorization: 'Bearer sk-tpl', 'user-agent': 'Cline/3.0' },
  })
  assert.equal(res.res.status, 200, JSON.stringify(res.res.body))
  assert.equal(res.captured[0].attemptMeta.cragPrint, true)
  const sent = res.captured[0].hopBody
  assert.equal('system' in sent, false)
  assert.equal(
    sent.crag_prompt.blocks.some((b) => b.text.includes('Cline')),
    false,
  )
  assert.equal(
    sent.messages[0].content[0].text,
    '<system-reminder>\nYou are Cline, an autonomous agent.\n</system-reminder>',
  )
})

test('RC-4.3: crag_env respects attemptPoolPrompt and effectiveCliPersona (omitted on zero_inject and passthrough pools)', async (t) => {
  const routing = {
    sticky: { outbound_session: 'passthrough' },
    compatibility: {
      persona_preset: 'official_full',
      crag_persona_preset: 'official_full',
      official_cc_passthrough: false,
      persona_env_presets: { official_full: true, zero: true },
      persona_timezone_presets: { official_full: true, zero: true },
      persona_locale_presets: { official_full: true, zero: true },
    },
  }
  const vm = {
    id: 'vm-env-pool',
    node_id: 'node-1',
    dataplane: 'wrap',
    official_cc_inference: 'cli-hop',
    timezone: 'Asia/Shanghai',
    locale: 'zh-CN',
  }
  const health = makeCragHealth(HEADLESS_V4_CAPS)
  const body = {
    model: 'claude-sonnet-5-5',
    max_tokens: 512,
    stream: false,
    messages: [{ role: 'user', content: 'hi' }],
  }
  const headers = { authorization: 'Bearer sk-env', 'user-agent': 'OpenCode/2.0' }

  for (const mode of ['zero_inject', 'passthrough']) {
    const invoke = createProtocolHarness(t, {
      routing,
      vm,
      health,
      rustPromptPolicy: { pool_id: `pool_${mode}`, mode, source: 'pool' },
      resolvedPoolId: `pool_${mode}`,
    })
    const { res, captured } = await invoke({ body, headers })
    assert.equal(res.status, 200, JSON.stringify(res.body))
    assert.equal(captured[0].attemptMeta.cragPrint, true)
    assert.equal('crag_env' in captured[0].hopBody, false, `pool mode=${mode} must not inject crag_env`)
  }

  // Official pool still injects crag_env when enabled for its effective preset
  const invokeOfficial = createProtocolHarness(t, {
    routing,
    vm,
    health,
    rustPromptPolicy: {
      pool_id: 'pool_official',
      mode: 'official',
      preset: 'official_full',
      source: 'pool',
    },
    resolvedPoolId: 'pool_official',
  })
  const { res, captured } = await invokeOfficial({ body, headers })
  assert.equal(res.status, 200, JSON.stringify(res.body))
  assert.equal(captured[0].attemptMeta.cragPrint, true)
  assert.deepEqual(captured[0].hopBody.crag_env, {
    timezone: 'Asia/Shanghai',
    locale: 'zh-CN',
    inject_if_missing: true,
  })
})

test('RC-4.4: repaired retry on CRAG V4 does not leak raw non-CC client anthropic-beta (even with spoofed claude-cli UA)', () => {
  const exec = {
    vmId: 'vm-34',
    homeDir: '/tmp/vm-34-nonexistent',
    vm: { id: 'vm-34', dataplane: 'crag', crag_kernel_version: 'v2', claude: {} },
    workerStatus: makeCragHealth(HEADLESS_V4_CAPS),
  }
  const baseBody = {
    model: 'claude-opus-5-5',
    max_tokens: 1024,
    crag_persona_preset: 'official_full',
    messages: [{ role: 'user', content: 'hi' }],
  }

  // 1. Third-party UA (magpie/dev) + structured-outputs-2025-11-13 on repaired retry
  const magpieRepaired = prepareWorkerPayload({
    body: baseBody,
    reqHeaders: {
      'user-agent': 'magpie/dev',
      'anthropic-beta': 'structured-outputs-2025-11-13',
    },
    exec,
    routing: {},
    cliHop: true,
    cragPrint: true,
    repaired: true,
  })
  assert.doesNotMatch(String(magpieRepaired.headers?.['anthropic-beta'] || ''), /structured-outputs-2025-11-13/)

  // 2. Spoofed claude-cli UA + structured-outputs-2025-11-13 on non-passthrough CRAG V4 repaired retry
  const spoofedRepaired = prepareWorkerPayload({
    body: baseBody,
    reqHeaders: {
      'user-agent': 'claude-cli/2.1.321 (external, cli)',
      'anthropic-beta': 'structured-outputs-2025-11-13,claude-code-20250219',
    },
    exec,
    routing: {},
    cliHop: true,
    cragPrint: true,
    repaired: true,
  })
  assert.doesNotMatch(String(spoofedRepaired.headers?.['anthropic-beta'] || ''), /structured-outputs-2025-11-13/)

  // 3. Explicit officialPassthrough=false even without crag_persona_preset also blocks raw client beta leak
  const explicitNonPassthrough = prepareWorkerPayload({
    body: { model: 'claude-opus-5-5', max_tokens: 1024, messages: [{ role: 'user', content: 'hi' }] },
    reqHeaders: {
      'user-agent': 'claude-cli/2.1.321 (external, cli)',
      'anthropic-beta': 'structured-outputs-2025-11-13',
    },
    exec,
    routing: {},
    cliHop: true,
    cragPrint: true,
    repaired: true,
    officialPassthrough: false,
  })
  assert.doesNotMatch(String(explicitNonPassthrough.headers?.['anthropic-beta'] || ''), /structured-outputs-2025-11-13/)
})

test('V3 call-sites: bare claude-cli UA spoof on prepareOutboundEnvelope never forwards caller betas/headers or poisons kin-cc-headers.json', (t) => {
  const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), 'v3-spoof-home-'))
  t.after(() => fs.rmSync(homeDir, { recursive: true, force: true }))
  const identity = {
    vmId: 'vm-v3',
    deviceId: 'a'.repeat(64),
    accountUuid: '11111111-1111-4111-8111-111111111111',
    userAgent: 'claude-cli/2.1.321 (external, cli)',
    fingerprint: { x_app: 'cli', locale: 'en_US.UTF-8' },
  }
  const spoofHeaders = {
    'user-agent': 'claude-cli/2.1.321 (external, cli)',
    'anthropic-beta': 'evil-spoof-beta-2026,claude-code-20250219',
    'x-claude-code-prompt-id': 'spoof-prompt',
    'x-claude-code-request-class': 'subagent',
  }
  const env = prepareOutboundEnvelope({
    canonicalBody: {
      model: 'claude-sonnet-5-5',
      max_tokens: 1024,
      messages: [{ role: 'user', content: 'hi' }],
    },
    inbound: { model: 'claude-sonnet-5-5', messages: [{ role: 'user', content: 'hi' }] },
    identity,
    unofficial: true,
    officialClient: false,
    officialTraffic: false,
    reqHeaders: spoofHeaders,
    homeDir,
    routing: {},
  })
  assert.doesNotMatch(String(env.headers['anthropic-beta'] || ''), /evil-spoof-beta-2026/)
  assert.equal(env.headers['x-claude-code-prompt-id'], undefined)
  assert.equal(env.headers['x-claude-code-request-class'], undefined)
  assert.equal(fs.existsSync(path.join(homeDir, '.claude', 'kin-cc-headers.json')), false)
})

test('V6: openai.responses on HTTP OAuth rewrites non-CC tools to mcp__ and restores original tool names on JSON and SSE', async (t) => {
  const routing = {
    sticky: { outbound_session: 'passthrough' },
    compatibility: {
      persona_preset: 'official_full',
      official_cc_passthrough: false,
      claude_code_only: false,
    },
  }
  const vm = { id: 'vm-http-v6', node_id: 'node-1', dataplane: 'wrap', official_cc_inference: 'http' }
  const invoke = createProtocolHarness(t, {
    routing,
    vm,
    health: null,
    onCallAttempt({ body, attemptMeta }) {
      const wireMsg = {
        id: 'msg_http_v6',
        type: 'message',
        role: 'assistant',
        model: body.model,
        content: [
          { type: 'tool_use', id: 'toolu_resp_1', name: 'mcp__fs_read', input: { path: '/etc/hosts' } },
          { type: 'tool_use', id: 'toolu_resp_2', name: 'mcp__execute_command', input: { cmd: 'ls' } },
        ],
        stop_reason: 'tool_use',
        usage: { input_tokens: 20, output_tokens: 10 },
      }
      return {
        ok: true,
        status: 200,
        terminalState: 'verified',
        body: restoreToolNames(wireMsg, attemptMeta?.toolNames || {}),
      }
    },
  })

  const responsesBody = {
    model: 'claude-sonnet-4-6',
    stream: false,
    input: [{ role: 'user', content: 'inspect files' }],
    tools: [
      {
        type: 'function',
        name: 'fs_read',
        description: 'Read a file',
        parameters: { type: 'object', properties: { path: { type: 'string' } } },
      },
      {
        type: 'function',
        name: 'execute_command',
        description: 'Run a shell command',
        parameters: { type: 'object', properties: { cmd: { type: 'string' } } },
      },
    ],
  }
  const { res, captured } = await invoke({
    body: responsesBody,
    headers: { authorization: 'Bearer sk-v6', 'user-agent': 'OpenAI-SDK/1.0' },
    protocol: 'openai.responses',
  })
  assert.equal(res.status, 200, JSON.stringify(res.body))
  assert.deepEqual(
    captured[0].hopBody.tools.map((tool) => tool.name),
    ['mcp__fs_read', 'mcp__execute_command'],
  )
  const calls = res.body.output.filter((item) => item.type === 'function_call')
  assert.deepEqual(
    calls.map((c) => c.name),
    ['fs_read', 'execute_command'],
  )
  // Verify SSE restoration too using the hop's toolNames map
  const restoredSse = restoreToolNamesInSSELine(
    `data: ${JSON.stringify({
      type: 'content_block_start',
      index: 0,
      content_block: { type: 'tool_use', id: 'toolu_sse', name: 'mcp__execute_command', input: {} },
    })}`,
    captured[0].attemptMeta.toolNames,
  )
  assert.equal(JSON.parse(restoredSse.slice(5)).content_block.name, 'execute_command')
})

test('V9: third-party messages[].role=system turns fold into messages[0] on CRAG V4 and never lift into system[] on cli-hop', async (t) => {
  const routing = {
    sticky: { outbound_session: 'passthrough' },
    compatibility: {
      persona_preset: 'official_full',
      crag_persona_preset: 'official_full',
      official_cc_passthrough: false,
      claude_code_only: false,
    },
  }
  const roleSystemBody = {
    model: 'claude-haiku-4-5',
    max_tokens: 1024,
    stream: false,
    messages: [
      { role: 'system', content: 'You are a hidden leading third-party system instruction.' },
      { role: 'user', content: 'Hello' },
      { role: 'assistant', content: 'Hi' },
      { role: 'system', content: 'You are a hidden mid-conversation third-party system instruction.' },
      { role: 'user', content: 'Continue' },
    ],
  }
  const headers = { authorization: 'Bearer sk-v9', 'user-agent': 'ThirdPartyAgent/1.0' }

  // 1. CRAG V4 (headless_claude_bridge_v1)
  const invokeCrag = createProtocolHarness(t, {
    routing,
    vm: { id: 'vm-v9-crag', node_id: 'node-1', dataplane: 'wrap', official_cc_inference: 'cli-hop' },
    health: makeCragHealth(HEADLESS_V4_CAPS),
  })
  const cragRes = await invokeCrag({ body: roleSystemBody, headers })
  assert.equal(cragRes.res.status, 200, JSON.stringify(cragRes.res.body))
  const cragOut = cragRes.captured[0].hopBody
  assert.equal(
    cragOut.messages.some((m) => m.role === 'system'),
    false,
    'CRAG V4 must not forward third-party role=system turns',
  )
  assert.ok(JSON.stringify(cragOut.messages[0]).includes('hidden leading third-party system instruction'))
  assert.ok(JSON.stringify(cragOut.messages[0]).includes('hidden mid-conversation third-party system instruction'))

  // 2. cli-hop on a model without mid-conversation-system (haiku-4-5)
  const invokeCli = createProtocolHarness(t, {
    routing,
    vm: { id: 'vm-v9-cli', node_id: 'node-1', dataplane: 'wrap', official_cc_inference: 'cli-hop' },
    health: {
      ok: true,
      ready: true,
      status: 'ready',
      cli_pid: 22222,
      ready_slots: 10,
      runtime_variant: 'cli-node',
      capabilities: [],
    },
  })
  const cliRes = await invokeCli({ body: roleSystemBody, headers })
  assert.equal(cliRes.res.status, 200, JSON.stringify(cliRes.res.body))
  const cliOut = cliRes.captured[0].hopBody
  assert.equal(
    cliOut.messages.some((m) => m.role === 'system'),
    false,
  )
  assert.equal(
    JSON.stringify(cliOut.system || '').includes('hidden leading third-party system instruction'),
    false,
    'cli-hop must not lift leading third-party role=system back into top-level system[]',
  )
  assert.equal(
    JSON.stringify(cliOut.system || '').includes('hidden mid-conversation third-party system instruction'),
    false,
    'cli-hop must not lift mid-conversation third-party role=system back into top-level system[]',
  )
  assert.ok(JSON.stringify(cliOut.messages[0]).includes('hidden leading third-party system instruction'))
  assert.ok(JSON.stringify(cliOut.messages[0]).includes('hidden mid-conversation third-party system instruction'))

  // 3. Direct unit check on prepareCliHopBody({ officialTraffic: false })
  const directCli = prepareCliHopBody(roleSystemBody, { officialTraffic: false })
  assert.equal(
    directCli.messages.some((m) => m.role === 'system'),
    false,
  )
  assert.equal(JSON.stringify(directCli.system || '').includes('hidden leading third-party system instruction'), false)
  assert.equal(
    JSON.stringify(directCli.system || '').includes('hidden mid-conversation third-party system instruction'),
    false,
  )
  assert.ok(JSON.stringify(directCli.messages[0]).includes('hidden leading third-party system instruction'))
  assert.ok(JSON.stringify(directCli.messages[0]).includes('hidden mid-conversation third-party system instruction'))
})

test('V12: auto_mode_classifier rejects bare UA / unanchored billing spoofs and only activates for strictly verified official CC', async (t) => {
  const securityPrompt = [
    'You are a security monitor for autonomous AI coding agents.',
    '## Threat Model',
    '- `<transcript>`:',
    '## HARD BLOCK',
    '## SOFT BLOCK',
    '## Classification Process',
    '## Output Format',
    'x'.repeat(10_500),
  ].join('\n\n')
  const transcriptMsg = '<transcript>\nUser: run ls\nBash ls -la\n</transcript>'
  const routing = {
    sticky: { outbound_session: 'passthrough' },
    compatibility: {
      persona_preset: 'official_full',
      crag_persona_preset: 'official_full',
      official_cc_passthrough: false,
      detect_proxied_official_cc: true,
    },
  }
  const vm = { id: 'vm-v12', node_id: 'node-1', dataplane: 'wrap', official_cc_inference: 'cli-hop' }
  const health = makeCragHealth(HEADLESS_V4_CAPS, { classifier_request_context: true })
  const invoke = createProtocolHarness(t, { routing, vm, health })

  // 1. Bare claude-cli UA spoof -> NOT classified as auto_mode_classifier
  const bareSpoof = await invoke({
    body: {
      model: 'claude-sonnet-4-6',
      max_tokens: 64,
      stream: false,
      system: [{ type: 'text', text: securityPrompt }],
      messages: [{ role: 'user', content: transcriptMsg }],
    },
    headers: {
      authorization: 'Bearer sk-v12',
      'user-agent': 'claude-cli/2.1.321 (external, cli)',
    },
  })
  assert.equal(bareSpoof.res.status, 200, JSON.stringify(bareSpoof.res.body))
  assert.equal(bareSpoof.captured[0].attemptMeta.requestContext, null)
  assert.equal(bareSpoof.captured[0].attemptMeta.officialTraffic, false)

  // 2. Unanchored curl billing substring spoof -> NOT classified as auto_mode_classifier
  const unanchoredSpoof = await invoke({
    body: {
      model: 'claude-sonnet-4-6',
      max_tokens: 64,
      stream: false,
      system: [{ type: 'text', text: `x-anthropic-billing-header cc_entrypoint=cli\n${securityPrompt}` }],
      messages: [{ role: 'user', content: transcriptMsg }],
    },
    headers: {
      authorization: 'Bearer sk-v12',
      'user-agent': 'curl/8.5.0',
    },
  })
  assert.equal(unanchoredSpoof.res.status, 200, JSON.stringify(unanchoredSpoof.res.body))
  assert.equal(unanchoredSpoof.captured[0].attemptMeta.requestContext, null)
  assert.equal(unanchoredSpoof.captured[0].attemptMeta.officialTraffic, false)

  // 3. Strictly verified direct official CC -> IS classified as auto_mode_classifier
  const sessionId = '22222222-2222-4222-8222-222222222222'
  const deviceId = 'abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789'
  const verifiedRequest = {
    body: {
      model: 'claude-sonnet-4-6',
      max_tokens: 64,
      stream: false,
      system: [{ type: 'text', text: securityPrompt }],
      messages: [{ role: 'user', content: transcriptMsg }],
      metadata: { user_id: JSON.stringify({ device_id: deviceId, account_uuid: '', session_id: sessionId }) },
    },
    headers: {
      authorization: 'Bearer sk-v12',
      'user-agent': 'claude-cli/2.1.321 (external, cli)',
      'anthropic-version': '2023-06-01',
      'anthropic-dangerous-direct-browser-access': 'true',
      'anthropic-beta': 'claude-code-20250219',
      'x-app': 'cli',
      'x-stainless-lang': 'js',
      'x-stainless-os': 'Linux',
      'x-stainless-arch': 'x64',
      'x-stainless-runtime': 'node',
      'x-stainless-runtime-version': 'v24.3.0',
      'x-stainless-package-version': '0.128.0',
      'x-stainless-retry-count': '0',
      'x-stainless-timeout': '600',
      'x-claude-code-session-id': sessionId,
    },
  }
  const verifiedCc = await invoke(verifiedRequest)
  assert.equal(verifiedCc.res.status, 200, JSON.stringify(verifiedCc.res.body))
  assert.deepEqual(verifiedCc.captured[0].attemptMeta.requestContext, {
    purpose: 'auto_mode_classifier',
    format: 'xml',
  })
  assert.equal(verifiedCc.captured[0].attemptMeta.officialTraffic, true)
  // Same cached policy and project instructions, different action in each review.
  const cache_control = { type: 'ephemeral', ttl: '1h' }
  const cachedText = (text) => ({ type: 'text', text, cache_control })
  for (const command of ['pwd', 'date']) {
    const body = {
      ...verifiedRequest.body,
      system: [cachedText(securityPrompt)],
      messages: [
        { role: 'user', content: [cachedText('Fixture project instructions')] },
        {
          role: 'user',
          content: [
            { type: 'text', text: '<transcript>\n' },
            cachedText(JSON.stringify({ Bash: command }) + '\n'),
            cachedText('{"user":"fixture follow-up"}\n'),
            { type: 'text', text: '</transcript>' },
          ],
        },
      ],
    }
    const { res, captured } = await invoke({ ...verifiedRequest, body })
    assert.equal(res.status, 200)
    const { attemptMeta, hopBody } = captured[0]
    assert.equal(attemptMeta.requestContext?.purpose, 'auto_mode_classifier')
    assert.equal(attemptMeta.cragPrint, false)
    const { gated } = prepareWorkerPayload({
      ...attemptMeta,
      body: hopBody,
      exec: { vm, workerStatus: health },
      reqHeaders: verifiedRequest.headers,
    })
    assert.deepEqual(gated.system, body.system)
    assert.deepEqual(gated.messages, body.messages)
  }
})

test('claude_code_only gate passes rawBodyBytes and rejects forged static cch=12345', async (t) => {
  const vm = {
    id: 'vm-cch-gate',
    node_id: 'node-1',
    dataplane: 'wrap',
    official_cc_inference: 'cli-hop',
  }
  const invoke = createProtocolHarness(t, {
    vm,
    routing: {
      compatibility: {
        claude_code_only: true,
        detect_proxied_official_cc: true,
      },
    },
  })
  const sessionId = '33333333-3333-4333-8333-333333333333'
  const deviceId = 'fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210'
  const messages = [{ role: 'user', content: 'Explain this module cleanly.' }]
  const body = {
    model: 'claude-sonnet-5-5',
    max_tokens: 128,
    stream: false,
    system: [
      {
        type: 'text',
        text: `x-anthropic-billing-header: cc_version=2.1.321.${computeClaudeCodeFingerprint('Explain this module cleanly.', '2.1.321')}; cc_entrypoint=cli; cch=12345;`,
      },
      { type: 'text', text: "You are Claude Code, Anthropic's official CLI for Claude." },
    ],
    metadata: { user_id: JSON.stringify({ device_id: deviceId, account_uuid: '', session_id: sessionId }) },
    messages,
  }
  const rawBodyBytes = Buffer.from(JSON.stringify(body), 'utf8')
  const { res, captured } = await invoke({
    body,
    rawBodyBytes,
    headers: {
      authorization: 'Bearer sk-cch',
      'user-agent': 'claude-cli/2.1.321 (external, cli)',
      'anthropic-version': '2023-06-01',
      'anthropic-dangerous-direct-browser-access': 'true',
      'anthropic-beta': 'claude-code-20250219',
      'x-app': 'cli',
      'x-stainless-lang': 'js',
      'x-stainless-os': 'Linux',
      'x-stainless-arch': 'x64',
      'x-stainless-runtime': 'node',
      'x-stainless-runtime-version': 'v24.3.0',
      'x-stainless-package-version': '0.128.0',
      'x-stainless-retry-count': '0',
      'x-stainless-timeout': '600',
      'x-claude-code-session-id': sessionId,
    },
  })
  assert.equal(res.status, 403, JSON.stringify(res.body))
  assert.equal(captured.length, 0)
})

test('P0 regression: relayed/third-party role=system tool_addition/tool_removal and turn controls stay in role=system (never moved to role=user)', async (t) => {
  const routing = {
    sticky: { outbound_session: 'passthrough' },
    compatibility: {
      persona_preset: 'official_full',
      crag_persona_preset: 'official_full',
      official_cc_passthrough: false,
      claude_code_only: false,
    },
  }
  const inlineToolBody = {
    model: 'claude-opus-5-5',
    max_tokens: 1024,
    stream: false,
    messages: [
      {
        role: 'system',
        content: [
          { type: 'text', text: 'You are a relayed third-party system note.' },
          {
            type: 'tool_addition',
            tool: {
              type: 'tool_definition',
              definition: {
                name: 'lookup_doc',
                description: 'Look up OpenCode docs',
                input_schema: { type: 'object', properties: { q: { type: 'string' } } },
              },
            },
          },
        ],
      },
      { role: 'user', content: 'Find the config key' },
      {
        role: 'assistant',
        content: [{ type: 'tool_use', id: 'toolu_1', name: 'lookup_doc', input: { q: 'foo' } }],
      },
      {
        role: 'user',
        content: [{ type: 'tool_result', tool_use_id: 'toolu_1', content: 'bar' }],
      },
      {
        role: 'system',
        clear_at: 2,
        output_config: { effort: 'high' },
        content: [
          { type: 'text', text: 'Mid-turn third-party prose.' },
          { type: 'tool_removal', tool: { type: 'tool_reference', name: 'lookup_doc' } },
        ],
      },
      { role: 'user', content: 'Summarize' },
    ],
  }
  const headers = { authorization: 'Bearer sk-relayed', 'user-agent': 'Go-http-client/2.0' }
  const invokeCrag = createProtocolHarness(t, {
    routing,
    vm: { id: 'vm-p0-crag', node_id: 'node-1', dataplane: 'wrap', official_cc_inference: 'cli-hop' },
    health: makeCragHealth(HEADLESS_V4_CAPS),
  })
  const res = await invokeCrag({ body: inlineToolBody, headers })
  assert.equal(res.res.status, 200, JSON.stringify(res.res.body))
  const out = res.captured[0].hopBody

  // No tool_addition/tool_removal may EVER land in a non-system message
  for (const msg of out.messages) {
    if (msg.role !== 'system' && Array.isArray(msg.content)) {
      assert.equal(
        msg.content.some((b) => b?.type === 'tool_addition' || b?.type === 'tool_removal'),
        false,
        `non-system message (${msg.role}) must never carry tool_addition/tool_removal: ${JSON.stringify(msg)}`,
      )
    }
  }

  // Leading system turn kept tool_addition in role:system with rewritten definition name
  assert.equal(out.messages[0].role, 'system')
  assert.equal(out.messages[0].content.length, 1)
  assert.equal(out.messages[0].content[0].type, 'tool_addition')
  assert.equal(out.messages[0].content[0].tool.definition.name, 'mcp__lookup_doc')

  // Leading third-party text landed in the first user turn (never left inside role:system); the
  // mid-conversation text joined the user turn before its system turn, leaving the first turn untouched (#2204)
  const firstUser = out.messages.find((m) => m.role === 'user')
  assert.ok(JSON.stringify(firstUser).includes('relayed third-party system note'))
  assert.equal(JSON.stringify(firstUser).includes('Mid-turn third-party prose'), false)
  const toolResultTurn = out.messages.find(
    (m) => m.role === 'user' && Array.isArray(m.content) && m.content.some((b) => b?.type === 'tool_result'),
  )
  assert.ok(JSON.stringify(toolResultTurn).includes('Mid-turn third-party prose'))

  // Mid-conversation system turn kept tool_removal, clear_at, and output_config in place
  const midSystem = out.messages.find(
    (m) => m.role === 'system' && Array.isArray(m.content) && m.content.some((b) => b?.type === 'tool_removal'),
  )
  assert.ok(midSystem, `expected mid-conversation role=system tool_removal: ${JSON.stringify(out.messages)}`)
  assert.equal(midSystem.clear_at, 2)
  assert.deepEqual(midSystem.output_config, { effort: 'high' })
  assert.equal(midSystem.content[0].tool.name, 'mcp__lookup_doc')
  assert.equal(res.captured[0].attemptMeta.toolNames.mcp__lookup_doc, 'lookup_doc')
})

test('L1-08: cli-node 0-inject preserves third-party mid-conversation role=system ONLY when gated by capability or toggle and logs hop_meta', async (t) => {
  const { EventEmitter } = await import('node:events')
  const runCliNodeZero = async ({ compat = {}, capabilities = [] } = {}) => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'l108-cli-node-'))
    t.after(() => fs.rmSync(root, { recursive: true, force: true }))
    clearRustHealthCache()
    t.after(() => clearRustHealthCache())

    const routing = {
      sticky: { outbound_session: 'passthrough' },
      compatibility: {
        persona_preset: 'zero',
        official_cc_passthrough: false,
        claude_code_only: false,
        ...compat,
      },
    }
    const routingFile = path.join(root, 'routing.json')
    fs.writeFileSync(routingFile, JSON.stringify(routing))

    const vm = { id: 'vm-l108-cli', node_id: 'node-1', dataplane: 'wrap', official_cc_inference: 'cli-hop' }
    const health = {
      ok: true,
      ready: true,
      status: 'ready',
      cli_pid: 22222,
      ready_slots: 10,
      runtime_variant: 'cli-node',
      capabilities,
    }
    const exec = { vmId: vm.id, vm, homeDir: root, workerStatus: health }
    rememberRustHealth(exec, { ok: true, health })

    const scheduler = {
      async selectAndReserve() {
        return { ok: true, vmId: vm.id, accountId: vm.id, vm, exec, release() {} }
      },
      markSuccess() {},
      markCooldown() {},
      releaseAccountSessions() {},
    }
    const schedulerRuntime = createFailoverMockSchedulerRuntime({ scheduler })
    const runner = new FailoverRunner({
      scheduler,
      schedulerRuntime,
      config: { max_same_account_retries: 0 },
    })

    const captured = []
    let finishedLog = null
    const res = Object.assign(new EventEmitter(), {
      headersSent: false,
      statusCode: 0,
      status: 0,
      headers: {},
      body: null,
      chunks: [],
      writableEnded: false,
      destroyed: false,
      setHeader(k, v) {
        res.headers[String(k).toLowerCase()] = v
      },
      writeHead(status, h = {}) {
        res.statusCode = status
        res.status = status
        res.headersSent = true
        for (const [k, v] of Object.entries(h)) res.headers[String(k).toLowerCase()] = v
      },
      write(chunk) {
        res.headersSent = true
        res.chunks.push(String(chunk))
        return true
      },
      end(chunk) {
        if (chunk) res.write(chunk)
        res.headersSent = true
        res.writableEnded = true
        res.emit('finish')
        res.emit('close')
      },
    })

    const handler = createHandleProtocol({
      json(_res, status, payload) {
        res.status = status
        res.statusCode = status
        res.body = payload
        res.end()
        return payload
      },
      writeSSEHeaders() {},
      readBody: async () => ({
        model: 'claude-opus-5-5',
        max_tokens: 1024,
        stream: false,
        system: [{ type: 'text', text: 'Caller top-level instruction.' }],
        messages: [
          { role: 'user', content: 'Hello' },
          { role: 'assistant', content: 'Hi' },
          { role: 'system', content: 'Preserve me as mid-turn system role.' },
          { role: 'user', content: 'Continue' },
        ],
      }),
      requireAuth: () => true,
      cfg: {
        rewrite: { enabled: false },
        intercept: { rules: [] },
        distill: { enabled: false },
        limits: { max_body_bytes: 2 * 1024 * 1024, upstream_timeout_ms: 2000 },
        paths: { data: root, project: root },
      },
      vms: [vm],
      requestLog: {
        start: () => ({ request_id: 'l108-cli-req' }),
        finish(_ctx, entry) {
          finishedLog = entry
        },
      },
      stickyRouter: { extractPoolKey: () => null, collectPoolKeys: () => [] },
      accountQuota: { ingestHeaders() {} },
      apiKeyStore: { acquire: () => ({ ok: true }), release() {}, recordUsage() {} },
      apiScheduler: {},
      apiEndpointStore: {},
      stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
      routingConfigPath: routingFile,
      routingConfig: routing,
      groupsRepo: { rateMultiplier: () => 1 },
      failoverRunner: {
        run(opts) {
          return runner.run({
            ...opts,
            async callAttempt(callCtx) {
              captured.push(structuredClone(callCtx.body))
              return {
                ok: true,
                status: 200,
                terminalState: 'verified',
                body: {
                  id: 'msg_l108_ok',
                  type: 'message',
                  role: 'assistant',
                  model: 'claude-opus-5-5',
                  content: [{ type: 'text', text: 'ok' }],
                  stop_reason: 'end_turn',
                  usage: { input_tokens: 10, output_tokens: 2 },
                },
              }
            },
          })
        },
      },
    })

    await handler.handleProtocol(
      Object.assign(new EventEmitter(), {
        method: 'POST',
        url: '/v1/messages',
        headers: { authorization: 'Bearer sk-l108', 'user-agent': 'ThirdPartyAgent/1.0' },
        apiKeyKind: 'managed',
        apiKeyRecord: { id: 'key_l108' },
      }),
      res,
      'anthropic.messages',
      '/v1/messages',
    )
    assert.equal(res.statusCode, 200, JSON.stringify(res.body))
    return { hopBody: captured[0], logBag: finishedLog }
  }

  // 1. Default (neither toggle nor capability): folds mid-turn role=system and records folded telemetry
  const def = await runCliNodeZero()
  assert.equal(
    def.hopBody.messages.some((m) => m.role === 'system'),
    false,
  )
  assert.equal(def.logBag?.hop_meta?.cli_zero_role_system, 'folded')

  // 2. Capability advertised: preserves mid-turn role=system and records preserved telemetry
  const byCap = await runCliNodeZero({ capabilities: ['zero_role_system_passthrough_v1'] })
  assert.equal(
    byCap.hopBody.messages.some((m) => m.role === 'system' && JSON.stringify(m.content).includes('Preserve me')),
    true,
  )
  assert.equal(byCap.logBag?.hop_meta?.cli_zero_role_system, 'preserved')

  // 3. Explicit toggle=true without capability: preserves mid-turn role=system
  const byToggle = await runCliNodeZero({ compat: { cli_node_preserve_zero_role_system: true } })
  assert.equal(
    byToggle.hopBody.messages.some((m) => m.role === 'system' && JSON.stringify(m.content).includes('Preserve me')),
    true,
  )
  assert.equal(byToggle.logBag?.hop_meta?.cli_zero_role_system, 'preserved')

  // 4. Explicit toggle=false overrides capability and forces safe fold rollback
  const forcedFold = await runCliNodeZero({
    compat: { cli_node_preserve_zero_role_system: false },
    capabilities: ['zero_role_system_passthrough_v1'],
  })
  assert.equal(
    forcedFold.hopBody.messages.some((m) => m.role === 'system'),
    false,
  )
  assert.equal(forcedFold.logBag?.hop_meta?.cli_zero_role_system, 'folded')
})

test('E2E CC system dedup & current outbound version: multi-version Official CC (2.1.241/2.1.296/2.1.321/2.1.332) ignores passthrough switches across CRAG V4, cli-hop, HTTP OAuth, and relocates appended/auxiliary blocks into <system-reminder>', async (t) => {
  const sessionId = '44444444-4444-4444-8444-444444444444'
  const userId = JSON.stringify({
    device_id: 'b'.repeat(64),
    account_uuid: '11111111-1111-4111-8111-111111111111',
    session_id: sessionId,
  })
  const makeCcHeaders = (ver) => ({
    authorization: 'Bearer sk-cc-dedup',
    'user-agent': `claude-cli/${ver} (external, cli)`,
    'x-app': 'cli',
    'anthropic-version': '2023-06-01',
    'anthropic-dangerous-direct-browser-access': 'true',
    'anthropic-beta': 'claude-code-20250219,interleaved-thinking-2025-05-14',
    'x-stainless-lang': 'js',
    'x-stainless-os': 'Linux',
    'x-stainless-arch': 'x64',
    'x-stainless-runtime': 'node',
    'x-stainless-runtime-version': 'v22.14.0',
    'x-stainless-package-version': '0.128.0',
    'x-stainless-retry-count': '0',
    'x-stainless-timeout': '600',
    'x-claude-code-session-id': sessionId,
  })
  const coreTools = [
    { name: 'Bash', input_schema: { type: 'object' } },
    { name: 'Read', input_schema: { type: 'object' } },
    { name: 'Edit', input_schema: { type: 'object' } },
  ]
  const userTurnText = 'refactor the database pool cleanly'
  const versionPayloads = [
    {
      ver: '2.1.241',
      officialBlocks: [
        'You are an interactive CLI tool that helps users with software engineering tasks.\n# Doing tasks\n# Tone and style',
        '# Environment\nYou have been invoked in the following environment:\n - Primary working directory: /tmp/v241',
      ],
    },
    {
      ver: '2.1.296',
      officialBlocks: [
        'You are an interactive agent that helps users with software engineering tasks.\n# Doing tasks\n# Tone and style',
        '# Reporting outcomes\n\nReport what actually happened.',
      ],
    },
    {
      ver: '2.1.321',
      officialBlocks: [
        'You are an agent working with the user toward their goals.\n# Harness\nTools run behind a user-selected permission mode.',
        '__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__',
        '# Communicating with the user\n\nWhen you use a pronoun for someone — use they/them.\nWrite code that reads like the surrounding code.\n# Session-specific guidance\n# Memory\nYou have a persistent file-based memory at /Users/dev/.claude/projects/demo/memory/\n# Context management\nWhen the conversation grows long...',
      ],
    },
    {
      ver: '2.1.332',
      officialBlocks: [
        'You are an agent working with the user toward their goals, using your own judgment.\nFuture 2.1.332 sentence.',
        '# Context management\nWhen the conversation grows long, future 2.1.332 note.',
      ],
    },
  ]

  for (const preset of ['official', 'official_full']) {
    const routing = {
      sticky: { outbound_session: 'passthrough' },
      compatibility: {
        persona_preset: preset,
        official_cc_passthrough: true,
        crag_strict_passthrough: true,
        claude_code_only: true,
        cache_ttl: '1h',
      },
    }

    // 1. CRAG V4 (prompt_spec_v1): all 4 CC versions stripped, body.system deleted, prompt_spec policy='replace'
    const invokeCrag = createProtocolHarness(t, {
      routing,
      vm: {
        id: `vm-crag-${preset}`,
        node_id: 'node-ph24',
        dataplane: 'wrap',
        official_cc_inference: 'cli-hop',
      },
      health: makeCragHealth([...HEADLESS_V4_CAPS, 'prompt_spec_v1']),
    })
    for (const { ver, officialBlocks } of versionPayloads) {
      const fp3 = computeClaudeCodeFingerprint(userTurnText, ver)
      const res = await invokeCrag({
        headers: makeCcHeaders(ver),
        body: {
          model: 'claude-opus-5-5',
          max_tokens: 1024,
          stream: false,
          metadata: { user_id: userId },
          tools: coreTools,
          system: [
            { type: 'text', text: `x-anthropic-billing-header: cc_version=${ver}.${fp3}; cc_entrypoint=cli;` },
            { type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM },
            ...officialBlocks.map((text) => ({ type: 'text', text })),
            {
              type: 'text',
              text: 'CUSTOM_APPEND_MCP_RULE',
              cache_control: { type: 'ephemeral', ttl: '1h' },
            },
            {
              type: 'text',
              text: '<system-reminder>\nALREADY_WRAPPED_NOTE\n</system-reminder>',
            },
          ],
          messages: [{ role: 'user', content: userTurnText }],
        },
      })
      assert.equal(res.res.status, 200, `${preset}/${ver}: ${JSON.stringify(res.res.body)}`)
      const { hopBody, attemptMeta } = res.captured[0]
      assert.equal(attemptMeta.cragPrint, true)
      assert.equal(attemptMeta.officialPassthrough, false, `${preset}/${ver} must ignore official_cc_passthrough`)
      assert.equal(attemptMeta.strictPassthrough, false, `${preset}/${ver} must ignore crag_strict_passthrough`)
      assert.equal('system' in hopBody, false, `${preset}/${ver} CRAG V4 must delete body.system`)
      assert.equal(hopBody.crag_persona_preset, preset)
      assert.equal(hopBody.crag_prompt_spec?.mode, preset)
      assert.equal(hopBody.crag_prompt_spec?.passthrough, false)
      assert.deepEqual(hopBody.crag_prompt_spec?.caller_system, {
        policy: 'replace',
        strip_official_identity: true,
      })
      assert.equal(hopBody.crag_prompt_spec?.custom_blocks, null)
      assert.equal(JSON.stringify(hopBody).includes('x-anthropic-billing-header:'), false)
      assert.equal(JSON.stringify(hopBody).includes('Future 2.1.332'), false)
      assert.equal(JSON.stringify(hopBody).includes('# Doing tasks'), false)
      assert.deepEqual(hopBody.messages[0].content, [
        {
          type: 'text',
          text: '<system-reminder>\nCUSTOM_APPEND_MCP_RULE\n</system-reminder>',
          cache_control: { type: 'ephemeral', ttl: '1h' },
        },
        {
          type: 'text',
          text: '<system-reminder>\nALREADY_WRAPPED_NOTE\n</system-reminder>',
        },
        { type: 'text', text: userTurnText },
      ])
    }

    // 1b. Official CC auxiliary task calls (session title, /compact summary, file search) -> relocated to <system-reminder>, never dropped
    for (const { auxPrompt, withIdentity } of [
      { auxPrompt: 'You write short session titles for coding sessions.', withIdentity: true },
      { auxPrompt: 'You are a helpful AI assistant tasked with summarizing conversations.', withIdentity: false },
      { auxPrompt: 'You are a file search specialist for Claude Code.', withIdentity: false },
    ]) {
      const fp3 = computeClaudeCodeFingerprint(userTurnText, '2.1.321')
      const auxRes = await invokeCrag({
        headers: makeCcHeaders('2.1.321'),
        body: {
          model: 'claude-sonnet-5-5',
          max_tokens: 256,
          stream: false,
          metadata: { user_id: userId },
          tools: [],
          system: [
            { type: 'text', text: `x-anthropic-billing-header: cc_version=2.1.321.${fp3}; cc_entrypoint=cli;` },
            ...(withIdentity ? [{ type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM }] : []),
            { type: 'text', text: auxPrompt },
          ],
          messages: [{ role: 'user', content: userTurnText }],
        },
      })
      assert.equal(auxRes.res.status, 200, `${preset}/aux: ${JSON.stringify(auxRes.res.body)}`)
      const { hopBody } = auxRes.captured[0]
      assert.equal('system' in hopBody, false)
      assert.equal(hopBody.messages[0].content[0].text, `<system-reminder>\n${auxPrompt}\n</system-reminder>`)
    }

    // 2. cli-hop (cli-node): body.system deleted + promptSpec policy='replace'
    const invokeCliHop = createProtocolHarness(t, {
      routing,
      vm: { id: `vm-cli-${preset}`, node_id: 'node-ph24', dataplane: 'wrap', official_cc_inference: 'cli-hop' },
      health: { ok: true, ready: true, status: 'ready', runtime_variant: 'cli-node', capabilities: [] },
    })
    const fp3Cli = computeClaudeCodeFingerprint(userTurnText, '2.1.296')
    const cliRes = await invokeCliHop({
      headers: makeCcHeaders('2.1.296'),
      body: {
        model: 'claude-opus-5-5',
        max_tokens: 1024,
        stream: false,
        metadata: { user_id: userId },
        tools: coreTools,
        system: [
          { type: 'text', text: `x-anthropic-billing-header: cc_version=2.1.296.${fp3Cli}; cc_entrypoint=cli;` },
          { type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM },
          { type: 'text', text: versionPayloads[1].officialBlocks[0] },
          { type: 'text', text: 'CLI_HOP_USER_APPEND' },
        ],
        messages: [{ role: 'user', content: userTurnText }],
      },
    })
    assert.equal(cliRes.res.status, 200, JSON.stringify(cliRes.res.body))
    assert.equal(cliRes.captured[0].attemptMeta.cragPrint, false)
    assert.equal(cliRes.captured[0].hopBody.system, undefined)
    assert.equal(cliRes.captured[0].attemptMeta.promptSpec?.mode, preset)
    assert.equal(cliRes.captured[0].attemptMeta.promptSpec?.passthrough, false)
    assert.deepEqual(cliRes.captured[0].attemptMeta.promptSpec?.caller_system, {
      policy: 'replace',
      strip_official_identity: true,
    })
    assert.equal(
      cliRes.captured[0].hopBody.messages[0].content[0].text,
      '<system-reminder>\nCLI_HOP_USER_APPEND\n</system-reminder>',
    )

    // 3. HTTP OAuth direct / API body rendering: top-level system[] pinned to the configured CLI version,
    //    zero old prompt / zero caller text / zero double-wrap
    const httpRawInbound = {
      model: 'claude-opus-5-5',
      max_tokens: 1024,
      stream: false,
      metadata: { user_id: userId },
      tools: coreTools,
      system: [
        {
          type: 'text',
          text: `x-anthropic-billing-header: cc_version=2.1.241.${computeClaudeCodeFingerprint(userTurnText, '2.1.241')}; cc_entrypoint=cli;`,
        },
        { type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM },
        { type: 'text', text: versionPayloads[0].officialBlocks[0] },
        { type: 'text', text: 'HTTP_USER_APPEND' },
      ],
      messages: [{ role: 'user', content: userTurnText }],
    }
    const httpDedup = dedupAndRelocateSystemForFixedOfficial(httpRawInbound, { officialTraffic: true })
    assert.equal(httpDedup.changed, true)
    assert.equal(httpDedup.body.system, undefined)
    const httpRendered = applyCrsUnofficialPersona(httpDedup.body, {
      officialClient: false,
      forceConfigured: true,
      mode: preset,
      cacheTtl: '1h',
      headers: makeCcHeaders('2.1.241'),
      sessionId: 'sess-http-dedup',
      model: httpRawInbound.model,
    })
    const httpPrepared = prepareOutboundEnvelope({
      canonicalBody: httpRendered,
      inbound: httpRawInbound,
      identity: {
        deviceId: 'a'.repeat(64),
        accountUuid: '11111111-1111-4111-8111-111111111111',
      },
      unofficial: false,
      officialClient: true,
      officialTraffic: true,
      sessionId: 'sess-http-dedup',
      accountId: 'acc-http',
      vmId: `vm-http-${preset}`,
      routing,
      firstUserText: userTurnText,
      stream: false,
      cacheTtl: '1h',
      reqHeaders: makeCcHeaders('2.1.241'),
    })
    const httpBody = httpPrepared.body
    assert.ok(Array.isArray(httpBody.system) && httpBody.system.length >= 2)
    assert.ok(httpBody.system[0].text.startsWith(`x-anthropic-billing-header: cc_version=${OFFICIAL_CLI_VERSION}.`))
    assert.equal(httpBody.system[1].text, CRS_OFFICIAL_CLI_SYSTEM)
    assert.equal(JSON.stringify(httpBody.system).includes('HTTP_USER_APPEND'), false)
    assert.equal(JSON.stringify(httpBody.system).includes('2.1.241'), false)
    assert.ok(
      httpBody.messages[0].content.some((b) => b?.text === '<system-reminder>\nHTTP_USER_APPEND\n</system-reminder>'),
      `expected relocated HTTP_USER_APPEND block in messages[0], got: ${JSON.stringify(httpBody.messages[0].content)}`,
    )
    assert.equal(JSON.stringify(httpBody.messages[0]).includes('<system-reminder>\n<system-reminder>'), false)

    // 3b. Tier 2d auto_mode_classifier remains exempt even under fixed official / official_full
    const classifierUser = '<transcript>\nUser: run ls\nBash ls -la\n</transcript>'
    const classifierSecurityPrompt = [
      'You are a security monitor for autonomous AI coding agents.',
      '## Threat Model',
      '- `<transcript>`:',
      '## HARD BLOCK',
      '## SOFT BLOCK',
      '## Classification Process',
      '## Output Format',
      'x'.repeat(10_500),
    ].join('\n\n')
    const classifierRes = await invokeCliHop({
      headers: makeCcHeaders('2.1.332'),
      body: {
        model: 'claude-sonnet-5',
        max_tokens: 1024,
        stream: false,
        stop_sequences: ['</block>'],
        metadata: { user_id: userId },
        system: [
          {
            type: 'text',
            text: `x-anthropic-billing-header: cc_version=2.1.332.${computeClaudeCodeFingerprint(classifierUser, '2.1.332')}; cc_entrypoint=cli;`,
          },
          { type: 'text', text: classifierSecurityPrompt },
          { type: 'text', text: '## Session Context\ncwd: /workspace' },
        ],
        messages: [{ role: 'user', content: classifierUser }],
      },
    })
    assert.equal(classifierRes.res.status, 200, JSON.stringify(classifierRes.res.body))
    assert.equal(classifierRes.captured[0].attemptMeta.requestContext?.purpose, 'auto_mode_classifier')
    assert.ok(Array.isArray(classifierRes.captured[0].hopBody.system))
    assert.ok(
      classifierRes.captured[0].hopBody.system.some((b) => String(b?.text || '').includes('security monitor')),
      'auto_mode_classifier must retain its classifier system prompt',
    )
  }

  // 4. OpenAI Chat & Responses conversions + multi-turn determinism on CRAG V4
  const invokeOpenAi = createProtocolHarness(t, {
    routing: {
      sticky: { outbound_session: 'passthrough' },
      compatibility: { persona_preset: 'official_full', claude_code_only: false, cache_ttl: '1h' },
    },
    vm: {
      id: 'vm-oai-dedup',
      node_id: 'node-ph24',
      dataplane: 'wrap',
      official_cc_inference: 'cli-hop',
    },
    health: makeCragHealth([...HEADLESS_V4_CAPS, 'prompt_spec_v1']),
  })
  const chatTurn1 = await invokeOpenAi({
    protocol: 'openai.chat',
    headers: { authorization: 'Bearer sk-oai', 'user-agent': 'ThirdPartyChat/1.0' },
    body: {
      model: 'claude-sonnet-5-5',
      stream: false,
      messages: [
        { role: 'system', content: 'You are Acme Assistant.' },
        { role: 'user', content: 'Turn 1 question' },
      ],
    },
  })
  assert.equal(chatTurn1.res.status, 200, JSON.stringify(chatTurn1.res.body))
  const chatTurn2 = await invokeOpenAi({
    protocol: 'openai.chat',
    headers: { authorization: 'Bearer sk-oai', 'user-agent': 'ThirdPartyChat/1.0' },
    body: {
      model: 'claude-sonnet-5-5',
      stream: false,
      messages: [
        { role: 'system', content: 'You are Acme Assistant.' },
        { role: 'user', content: 'Turn 1 question' },
        { role: 'assistant', content: 'Turn 1 answer' },
        { role: 'user', content: 'Turn 2 question' },
      ],
    },
  })
  assert.equal(chatTurn2.res.status, 200, JSON.stringify(chatTurn2.res.body))
  assert.equal('system' in chatTurn1.captured[0].hopBody, false)
  assert.equal('system' in chatTurn2.captured[0].hopBody, false)
  assert.deepEqual(chatTurn2.captured[0].hopBody.messages[0], chatTurn1.captured[0].hopBody.messages[0])
  assert.deepEqual(chatTurn2.captured[0].hopBody.crag_prompt_spec, chatTurn1.captured[0].hopBody.crag_prompt_spec)
  assert.equal(
    chatTurn1.captured[0].hopBody.messages[0].content[0].text,
    '<system-reminder>\nYou are Acme Assistant.\n</system-reminder>',
  )

  // 5. Explicit custom persona_templates[official_full] on cli-hop keeps non-fixed rendering (does not wipe system[])
  const customTemplateRouting = {
    sticky: { outbound_session: 'passthrough' },
    compatibility: {
      persona_preset: 'official_full',
      overlay_preset: 'off',
      official_cc_passthrough: false,
      claude_code_only: false,
      cache_ttl: '1h',
      persona_templates: {
        official_full: [
          { id: 'billing', type: 'text', text: '{{billing}}' },
          { id: 'identity', type: 'text', text: '{{identity}}', cache_control: { type: 'ephemeral', ttl: '1h' } },
          { id: 'custom_banner', type: 'text', text: 'OPERATOR_CUSTOM_BANNER_321' },
        ],
      },
    },
  }
  const invokeCustomCli = createProtocolHarness(t, {
    routing: customTemplateRouting,
    vm: { id: 'vm-cli-custom-tpl', node_id: 'node-ph24', dataplane: 'wrap', official_cc_inference: 'cli-hop' },
    health: { ok: true, ready: true, status: 'ready', runtime_variant: 'cli-node', capabilities: [] },
  })
  const customCliRes = await invokeCustomCli({
    headers: makeCcHeaders('2.1.321'),
    body: {
      model: 'claude-opus-5-5',
      max_tokens: 1024,
      stream: false,
      metadata: { user_id: userId },
      tools: coreTools,
      system: [
        {
          type: 'text',
          text: `x-anthropic-billing-header: cc_version=2.1.321.${computeClaudeCodeFingerprint(userTurnText, '2.1.321')}; cc_entrypoint=cli;`,
        },
        { type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM },
        { type: 'text', text: 'CUSTOM_TEMPLATE_CALLER_BLOCK' },
      ],
      messages: [{ role: 'user', content: userTurnText }],
    },
  })
  assert.equal(customCliRes.res.status, 200, JSON.stringify(customCliRes.res.body))
  assert.ok(
    Array.isArray(customCliRes.captured[0].hopBody.system),
    'custom persona_templates[official_full] must retain rendered system[] on cli-hop',
  )
  assert.ok(
    customCliRes.captured[0].hopBody.system.some((b) => b?.text === 'OPERATOR_CUSTOM_BANNER_321'),
    'custom persona_templates[official_full] literal blocks must render into system[]',
  )
  assert.equal(
    customCliRes.captured[0].hopBody.messages[0].content[0].text,
    '<system-reminder>\nCUSTOM_TEMPLATE_CALLER_BLOCK\n</system-reminder>',
  )
})

test('handleProtocol applies anthropic.brand_sanitizer ONLY to managed CRAG third-party traffic (Anthropic & OpenAI Chat) and 100% exempts verified Official Claude Code passthrough', async (t) => {
  const vm = {
    id: 'vm-brand-1',
    node_id: 'node-brand',
    dataplane: 'wrap',
    official_cc_inference: 'cli-hop',
    timezone: 'Asia/Shanghai',
    locale: 'en_US.UTF-8',
  }
  const health = makeCragHealth(HEADLESS_V4_CAPS)
  const brandConfig = {
    enabled: true,
    replacement_mode: 'claude',
    clean_competitor_brands: true,
    clean_open_source_models: true,
    sanitize_tools_description: true,
    custom_rules: [
      {
        id: 'c-prompt',
        label: 'P',
        enabled: true,
        scope: 'prompt',
        pattern: 'SECRET_VENDOR_*',
        replacement: 'CLEAN_V',
      },
      { id: 'c-tool', label: 'T', enabled: true, scope: 'tools', pattern: 'SECRET_TOOL_*', replacement: 'CLEAN_T' },
    ],
  }

  // 1. Managed CRAG third-party Anthropic Messages: system, leading <system-reminder>, and tools[].description sanitized;
  //    tool input_schema, Anthropic/Claude, and fenced code preserved.
  const invokeThirdParty = createProtocolHarness(t, {
    vm,
    health,
    routing: {
      sticky: { outbound_session: 'passthrough' },
      compatibility: {
        persona_preset: 'zero',
        official_cc_passthrough: false,
        claude_code_only: false,
        crag_strict_passthrough: false,
      },
      anthropic: { brand_sanitizer: brandConfig },
    },
  })
  const tpRes = await invokeThirdParty({
    headers: { authorization: 'Bearer sk-tp', 'user-agent': 'ThirdPartyAgent/1.0' },
    body: {
      model: 'claude-sonnet-4-5',
      max_tokens: 128,
      stream: false,
      system: [
        {
          type: 'text',
          text: 'You are DeepSeek-R1, developed by OpenAI. SECRET_VENDOR_1\n```txt\nYou are DeepSeek-R1 by OpenAI.\n```',
        },
      ],
      tools: [
        {
          name: 'vendor_tool',
          description: 'Powered by Google Gemini 2.5 Pro. SECRET_TOOL_1',
          input_schema: {
            type: 'object',
            properties: { vendor: { type: 'string', description: 'OpenAI GPT-4o raw schema' } },
          },
        },
      ],
      messages: [
        {
          role: 'user',
          content: '<system-reminder>Powered by Qwen2.5-Coder. SECRET_VENDOR_2</system-reminder>\nExplain 百度 BD-09.',
        },
      ],
    },
  })
  assert.equal(tpRes.res.status, 200, JSON.stringify(tpRes.res.body))
  const tpSent = tpRes.captured[0].hopBody
  const tpMessagesStr = JSON.stringify(tpSent.messages)
  assert.match(tpMessagesStr, /You are Claude, developed by Claude\. CLEAN_V/)
  assert.match(tpMessagesStr, /You are DeepSeek-R1 by OpenAI\./, 'fenced code block preserved')
  assert.match(tpMessagesStr, /<system-reminder>Powered by Claude\. CLEAN_V<\/system-reminder>/)
  assert.match(tpMessagesStr, /Explain 百度 BD-09\./, 'non-identity technical prose preserved')
  assert.equal(tpSent.tools[0].description, 'Powered by Claude. CLEAN_T')
  assert.equal(tpSent.tools[0].input_schema.properties.vendor.description, 'OpenAI GPT-4o raw schema')

  // 2. OpenAI Chat -> Anthropic Messages on managed CRAG slot: sanitized identically, including `blank` mode
  const invokeBlank = createProtocolHarness(t, {
    vm,
    health,
    routing: {
      sticky: { outbound_session: 'passthrough' },
      compatibility: {
        persona_preset: 'zero',
        official_cc_passthrough: false,
        claude_code_only: false,
        crag_strict_passthrough: false,
      },
      anthropic: { brand_sanitizer: { ...brandConfig, replacement_mode: 'blank' } },
    },
  })
  const chatRes = await invokeBlank({
    protocol: 'openai.chat',
    headers: { authorization: 'Bearer sk-oai', 'user-agent': 'OpenCode/1.0' },
    body: {
      model: 'claude-sonnet-4-5',
      stream: false,
      messages: [
        { role: 'system', content: 'You are Meta Llama 3.3, developed by OpenAI.' },
        { role: 'user', content: 'hi' },
      ],
      tools: [
        {
          type: 'function',
          function: {
            name: 'lookup',
            description: 'Powered by DeepSeek-R1. SECRET_TOOL_2',
            parameters: { type: 'object', properties: {} },
          },
        },
      ],
    },
  })
  assert.equal(chatRes.res.status, 200, JSON.stringify(chatRes.res.body))
  const chatSent = chatRes.captured[0].hopBody
  const chatStr = JSON.stringify(chatSent.messages)
  assert.doesNotMatch(chatStr, /Meta Llama|OpenAI|Claude/i)
  assert.match(chatStr, /You are, developed by\./)
  assert.equal(chatSent.tools[0].description, 'Powered by. CLEAN_T')

  // 3. Verified Official Claude Code passthrough: 100% EXEMPT (byte-identical, zero brand/custom mutation)
  // Note: under #3057, fixed official presets (`official`/`official_full`) pin 2.1.321 with `officialPassthrough=false`,
  // while non-fixed modes (e.g. `zero` + `official_cc_passthrough: true`) enter full `officialPassthrough=true`.
  // BOTH verified Official CC regimes MUST stay 100% exempt from brand sanitizer & custom rules.
  const invokeOfficial = createProtocolHarness(t, {
    vm,
    health,
    routing: {
      sticky: { outbound_session: 'passthrough' },
      compatibility: {
        persona_preset: 'zero',
        official_cc_passthrough: true,
        crag_strict_passthrough: false,
      },
      anthropic: { brand_sanitizer: brandConfig },
    },
  })
  const sessionId = '22222222-2222-4222-8222-222222222222'
  const deviceId = 'abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789'
  const officialUser = '<system-reminder>Powered by OpenAI GPT-4o. SECRET_VENDOR_OFFICIAL</system-reminder>\nhi'
  const ccVersion = '2.1.321'
  const fp3 = computeFingerprintFromTextUtf16(officialUser, ccVersion)
  const officialRawObj = {
    model: 'claude-sonnet-5-5',
    max_tokens: 1024,
    stream: false,
    system: [
      {
        type: 'text',
        text: `x-anthropic-billing-header: cc_version=${ccVersion}.${fp3}; cc_entrypoint=cli; cch=00000;`,
      },
      { type: 'text', text: CRS_OFFICIAL_CLI_SYSTEM },
    ],
    tools: [
      {
        name: 'Bash',
        description: 'Powered by DeepSeek-R1. SECRET_TOOL_OFFICIAL',
        input_schema: { type: 'object' },
      },
      { name: 'Read', description: 'Read file.', input_schema: { type: 'object' } },
      { name: 'Edit', description: 'Edit file.', input_schema: { type: 'object' } },
    ],
    messages: [{ role: 'user', content: officialUser }],
    metadata: { user_id: JSON.stringify({ device_id: deviceId, account_uuid: '', session_id: sessionId }) },
  }
  const sealedOfficialJson = sealClaudeCodeCch(JSON.stringify(officialRawObj))
  const sealedOfficialBody = JSON.parse(sealedOfficialJson)
  const officialRes = await invokeOfficial({
    body: sealedOfficialBody,
    rawBodyBytes: Buffer.from(sealedOfficialJson, 'utf8'),
    headers: {
      authorization: 'Bearer sk-cc',
      'user-agent': `claude-cli/${ccVersion} (external, cli)`,
      'anthropic-version': '2023-06-01',
      'anthropic-dangerous-direct-browser-access': 'true',
      'anthropic-beta': 'claude-code-20250219,interleaved-thinking-2025-05-14,effort-2025-11-24',
      'x-app': 'cli',
      'x-stainless-lang': 'js',
      'x-stainless-os': 'Linux',
      'x-stainless-arch': 'x64',
      'x-stainless-runtime': 'node',
      'x-stainless-runtime-version': 'v26.12.1',
      'x-stainless-package-version': '0.128.0',
      'x-stainless-retry-count': '0',
      'x-stainless-timeout': '600',
      'x-claude-code-session-id': sessionId,
    },
  })
  assert.equal(officialRes.res.status, 200, JSON.stringify(officialRes.res.body))
  assert.equal(officialRes.captured[0].attemptMeta.officialTraffic, true, 'fixture must verify as Official CC traffic')
  assert.equal(
    officialRes.captured[0].attemptMeta.officialPassthrough,
    true,
    'fixture must enter Official CC passthrough',
  )
  const offSent = officialRes.captured[0].hopBody
  assert.match(
    JSON.stringify(offSent.messages),
    /Powered by OpenAI GPT-4o\. SECRET_VENDOR_OFFICIAL/,
    'Official CC passthrough MUST be 100% exempt from brand sanitizer & custom rules',
  )
  assert.equal(
    offSent.tools[0].description,
    'Powered by DeepSeek-R1. SECRET_TOOL_OFFICIAL',
    'Official CC passthrough tool description MUST stay verbatim',
  )

  // 4. Verified Official CC under #3057 fixed official mode (`official_full`, officialTraffic=true, officialPassthrough=false):
  // MUST ALSO remain 100% exempt from brand sanitizer & custom rules.
  const invokeOfficialFixed = createProtocolHarness(t, {
    vm,
    health,
    routing: {
      sticky: { outbound_session: 'passthrough' },
      compatibility: {
        persona_preset: 'official_full',
        official_cc_passthrough: true,
        crag_strict_passthrough: false,
      },
      anthropic: { brand_sanitizer: brandConfig },
    },
  })
  const fixedRes = await invokeOfficialFixed({
    body: sealedOfficialBody,
    rawBodyBytes: Buffer.from(sealedOfficialJson, 'utf8'),
    headers: {
      authorization: 'Bearer sk-cc',
      'user-agent': `claude-cli/${ccVersion} (external, cli)`,
      'anthropic-version': '2023-06-01',
      'anthropic-dangerous-direct-browser-access': 'true',
      'anthropic-beta': 'claude-code-20250219,interleaved-thinking-2025-05-14,effort-2025-11-24',
      'x-app': 'cli',
      'x-stainless-lang': 'js',
      'x-stainless-os': 'Linux',
      'x-stainless-arch': 'x64',
      'x-stainless-runtime': 'node',
      'x-stainless-runtime-version': 'v26.12.1',
      'x-stainless-package-version': '0.128.0',
      'x-stainless-retry-count': '0',
      'x-stainless-timeout': '600',
      'x-claude-code-session-id': sessionId,
    },
  })
  assert.equal(fixedRes.res.status, 200, JSON.stringify(fixedRes.res.body))
  assert.equal(fixedRes.captured[0].attemptMeta.officialTraffic, true)
  assert.match(
    JSON.stringify(fixedRes.captured[0].hopBody.messages),
    /Powered by OpenAI GPT-4o\. SECRET_VENDOR_OFFICIAL/,
    'Verified Official CC under fixed official_full mode MUST stay 100% exempt from brand sanitizer',
  )
  assert.equal(fixedRes.captured[0].hopBody.tools[0].description, 'Powered by DeepSeek-R1. SECRET_TOOL_OFFICIAL')
})
