import test from 'node:test'
import assert from 'node:assert/strict'
import http from 'node:http'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import {
  callGoWorker,
  callWorkerGet,
  extractCragCallerHeaders,
  finalizeWorkerPayload,
  prepareWorkerPayload,
  purifyCragCallerHeaders,
  streamGoWorker,
  workerEnvelope,
  workerHealth,
  usageFromSseEvent,
  isDownstreamCommitEvent,
  restoreKernelErrorStatus,
  restoreUncommittedHop,
  semanticStatusForStreamError,
} from '../../src/lib/transport/go-worker-client.mjs'
import { prepareCliHopBody } from '../../src/lib/protocol/outbound-attempt.mjs'
import { toStandardAnthropicBody } from '../../src/lib/protocol/anthropic-policy.mjs'
import { callerAutoCompactWindow, defaultSeedPolicy, sanitizeInboundBody } from '../../src/lib/protocol/seed-policy.mjs'
import { extractOpenaiUsage } from '../../src/lib/protocol/openai-usage.mjs'
import { callRustKernel, rustKernelHealth } from '../../src/lib/transport/rust-kernel-client.mjs'
import { callCodexKernel, streamCodexKernel } from '../../src/lib/transport/codex-kernel-client.mjs'
import { forwardApi, readApiJson } from '../../src/lib/transport/api-kernel-client.mjs'
import { normalizeRedaction } from '../../src/lib/redaction/policy.mjs'
import { createRedactionClient } from '../../src/lib/redaction/client.mjs'
import { publishRedactionForTests } from '../../src/lib/redaction/runtime.mjs'
import { FailoverRunner } from '../../src/lib/pool/failover-runner.mjs'
import { createFailoverMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import { classifyUpstreamResult } from '../../src/lib/pool/upstream-error-policy.mjs'
import { mapUpstreamError } from '../../src/lib/core/errors.mjs'
import { createAnthropicSseErrorRemapper } from '../../src/lib/protocol/stream-truncation.mjs'
import { deriveAccountSlotSessionId } from '../../src/lib/identity/tool-id-mapping.mjs'

test('restoreUncommittedHop keeps a structured upstream code', () => {
  const restored = restoreUncommittedHop({
    ok: false,
    status: 200,
    committed: false,
    terminalState: 'incomplete',
    body: {
      type: 'error',
      error: { type: 'api_error', code: 'upstream_stream_incomplete', message: 'job idle timeout' },
    },
  })
  assert.equal(restored.body.error.code, 'upstream_stream_incomplete')
  assert.notEqual(restored.body.error.code, 'empty_response')
})

test('a coded kernel stream error keeps its code and the status it names', () => {
  const restored = restoreUncommittedHop({
    ok: false,
    status: 200,
    committed: false,
    terminalState: 'incomplete',
    headers: {},
    body: {
      type: 'error',
      error: {
        type: 'api_error',
        code: 'kernel_unavailable',
        status: 503,
        message: 'native cli host unavailable',
      },
    },
  })
  assert.equal(restored.status, 503)
  assert.equal(restored.body.error.code, 'kernel_unavailable')

  const limited = restoreUncommittedHop({
    ok: false,
    status: 200,
    committed: false,
    headers: {},
    body: {
      type: 'error',
      error: {
        type: 'rate_limit_error',
        code: 'upstream_rate_limit',
        status: 429,
        retry_after: '42',
        message: 'slow down',
      },
    },
  })
  assert.equal(limited.status, 429)
  assert.equal(limited.headers['retry-after'], '42')
})

test('semanticStatusForStreamError reads outer Codex status 500 instead of defaulting to 502', () => {
  assert.equal(
    semanticStatusForStreamError({
      type: 'error',
      status: 500,
      error: {
        type: 'server_error',
        code: 'server_error',
        message: 'An error occurred while processing your request...',
      },
    }),
    500,
  )
  assert.equal(
    semanticStatusForStreamError({
      type: 'error',
      error: { type: 'api_error', code: 'kernel_unavailable', status: 503, message: 'named' },
    }),
    503,
  )
  assert.equal(
    semanticStatusForStreamError({
      type: 'error',
      error: { type: 'server_error', code: 'server_error', message: 'no explicit status' },
    }),
    502,
  )
})
test('server overload errors map to 503 and preserve retry identity', () => {
  const body = {
    type: 'error',
    error: {
      type: 'service_unavailable_error',
      code: 'server_is_overloaded',
      message: 'Our servers are currently overloaded. Please try again later.',
    },
  }
  assert.equal(semanticStatusForStreamError(body), 503)
  const restored = restoreUncommittedHop({
    ok: false,
    status: 200,
    committed: false,
    terminalState: 'incomplete',
    headers: {},
    body,
  })
  assert.equal(restored.status, 503)
  assert.equal(restored.body.error.code, 'server_is_overloaded')
  assert.equal(restored.streamError, true)
})
test('kernel-wrapped server overload restores 503 but explicit status wins', () => {
  const body = {
    type: 'error',
    error: {
      type: 'service_unavailable_error',
      code: 'server_is_overloaded',
      message: 'overloaded',
    },
  }
  const restored = restoreKernelErrorStatus({ ok: false, status: 502, body })
  assert.equal(restored.status, 503)
  assert.equal(restored.body.error.code, 'server_is_overloaded')
  const explicit = restoreKernelErrorStatus({
    ok: false,
    status: 502,
    body: { ...body, error: { ...body.error, status: 502 } },
  })
  assert.equal(explicit.status, 502)
})

test('restoreUncommittedHop reports Codex outer status 500 rather than 502', () => {
  const restored = restoreUncommittedHop({
    ok: false,
    status: 200,
    committed: false,
    terminalState: 'incomplete',
    headers: {},
    body: {
      type: 'error',
      status: 500,
      error: {
        type: 'server_error',
        code: 'server_error',
        message: 'An error occurred while processing your request...',
      },
    },
  })
  assert.equal(restored.status, 500)
  assert.equal(restored.streamError, true)
  assert.equal(restored.terminalState, 'rejected')
  assert.equal(restored.body.error.code, 'server_error')
})

test('Claude worker finalization rectifies only undeclared tool references on strict passthrough', () => {
  const fixture = JSON.parse(
    fs.readFileSync(new URL('../fixtures/anthropic-tool-references-golden.json', import.meta.url)),
  )
  const { body } = finalizeWorkerPayload({
    body: fixture.input,
    cragPrint: true,
    cliHop: true,
    strictPassthrough: true,
  })
  assert.deepEqual(body.messages, fixture.expected_messages)
  assert.deepEqual(body.tools, fixture.input.tools)
  assert.strictEqual(body.messages[2].content[0].content[1], fixture.input.messages[3].content[0].content[1])
})

test('Claude worker finalization checks third-party references against rewritten tool names', () => {
  const name = 'playwright_browser_navigate'
  const wireName = `mcp__${name}`
  for (const declared of [false, true]) {
    const input = {
      model: 'claude-sonnet-4-6',
      max_tokens: 256,
      tools: [{ name: 'search', input_schema: { type: 'object' } }],
      messages: [
        { role: 'user', content: 'Search' },
        { role: 'assistant', content: [{ type: 'tool_use', id: 'toolu_1', name: 'search', input: {} }] },
        {
          role: 'user',
          content: [
            {
              type: 'tool_result',
              tool_use_id: 'toolu_1',
              content: [
                { type: 'text', text: 'unchanged' },
                { type: 'tool_reference', tool_name: name },
              ],
            },
          ],
        },
      ],
    }
    if (declared) input.tools.push({ name, input_schema: { type: 'object' }, defer_loading: true })
    const standard = toStandardAnthropicBody(input, { official: false })
    const { body } = finalizeWorkerPayload({ body: standard.body, cliHop: true })
    assert.equal(
      body.tools.some((tool) => tool.name === wireName),
      declared,
    )
    assert.deepEqual(body.messages[2].content[0].content, [
      { type: 'text', text: 'unchanged' },
      declared
        ? { type: 'tool_reference', tool_name: wireName }
        : { type: 'text', text: `[tool_reference: ${wireName}]` },
    ])
  }
})

test('setup-token worker envelope is inference-only', () => {
  const out = finalizeWorkerPayload({
    body: { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }] },
    reqHeaders: { 'user-agent': 'kin-console-test/1.0' },
    exec: { homeDir: '', vm: { claude: { mode: 'setup-token', scope: 'user:inference' } } },
    identity: null,
  })
  assert.equal(out.headers['user-agent'], 'kin-inference/1.0')
  assert.doesNotMatch(String(out.headers['anthropic-beta'] || ''), /claude-code-20250219/)
  assert.match(String(out.headers['anthropic-beta'] || ''), /oauth-2025-04-20/)
})

test('native queue delegates ordinary headers to CC but keeps compatibility headers', () => {
  const body = { model: 'claude-sonnet-4-6', messages: [{ role: 'user', content: 'hi' }] }
  const workerStatus = {
    runtime_variant: 'crag-v2',
    capabilities: ['generation_controls_v3', 'linux_tui_native_queue', 'message_threads_beta'],
  }
  const args = { body, exec: { workerStatus }, cliHop: true, cragPrint: true }
  assert.equal(finalizeWorkerPayload(args).headers, undefined)
  assert.equal(finalizeWorkerPayload(args).body.betas, undefined)
  for (const overrides of [
    { requestContext: { purpose: 'auto_mode_classifier', format: 'xml' } },
    { repaired: true },
    { body: { ...body, thread: { type: 'create' } } },
    { exec: { workerStatus: { ...workerStatus, capabilities: ['generation_controls_v3'] } } },
    { cragPrint: false },
  ]) {
    assert.ok(finalizeWorkerPayload({ ...args, ...overrides }).headers['anthropic-beta'])
  }
})

test('a sampling-only repair keeps native header ownership; a thinking repair hands headers back', () => {
  // The cli-hop retry passes `repaired: thinkingRepaired` (as the CRAG print branch does): a retry that
  // only dropped sampling, or fixed cache_control / search, is not a thinking repair, so the native
  // CRAG queue keeps owning the headers while the body still loses its sampling fields.
  const body = {
    model: 'claude-sonnet-4-6',
    thinking: { type: 'adaptive' },
    temperature: 0.7,
    top_p: 0.9,
    messages: [{ role: 'user', content: 'hi' }],
  }
  const workerStatus = {
    runtime_variant: 'crag-v2',
    capabilities: ['generation_controls_v3', 'linux_tui_native_queue', 'message_threads_beta'],
  }
  const args = { body, exec: { workerStatus }, cliHop: true, cragPrint: true, dropSampling: true }
  const samplingOnly = finalizeWorkerPayload({ ...args, repaired: false })
  assert.equal(samplingOnly.headers, undefined)
  assert.equal(Object.hasOwn(samplingOnly.body, 'temperature'), false)
  assert.equal(Object.hasOwn(samplingOnly.body, 'top_p'), false)
  const thinkingRepair = finalizeWorkerPayload({ ...args, repaired: true })
  assert.ok(thinkingRepair.headers['anthropic-beta'])
  assert.equal(Object.hasOwn(thinkingRepair.body, 'temperature'), false)
})

test('worker canonicalizes passthrough bodies before either kernel', () => {
  const body = {
    model: 'claude-sonnet-5',
    settings: { theme: 'dark' },
    response_format: { type: 'json_object' },
    messages: [
      {
        role: 'user',
        content: [{ type: 'text', text: 'hello', annotations: [{ type: 'client-only' }] }],
      },
    ],
    crag_prompt: { mode: 'append', text: 'caller tail' },
  }
  for (const cragPrint of [false, true]) {
    const out = finalizeWorkerPayload({
      body,
      reqHeaders: {},
      exec: {
        homeDir: '',
        vm: { claude: { mode: 'setup-token', scope: 'user:inference' } },
        workerStatus: { runtime_variant: 'crag-v2', capabilities: ['prompt_append'] },
      },
      identity: null,
      cliHop: true,
      cragPrint,
    })
    assert.equal(out.body.settings, undefined)
    // Only the CRAG boundary rectifier closes object schemas (a schema without
    // `additionalProperties: false` is rejected upstream with a 400); the cli-node
    // path keeps the converted schema as is.
    assert.deepEqual(
      out.body.output_config?.format,
      cragPrint
        ? { type: 'json_schema', schema: { type: 'object', additionalProperties: false } }
        : { type: 'json_schema', schema: { type: 'object' } },
    )
    assert.deepEqual(out.body.messages[0].content, [{ type: 'text', text: 'hello' }])
    assert.deepEqual(out.body.crag_prompt, cragPrint ? body.crag_prompt : undefined)
  }
})

test('cli-hop envelope keeps role=system turns that the VM betas do not declare', () => {
  const body = {
    model: 'claude-opus-5-5',
    system: [{ type: 'text', text: 'main prompt' }],
    messages: [
      { role: 'user', content: 'u1' },
      { role: 'system', content: 'reminder' },
      { role: 'assistant', content: 'a1' },
      { role: 'user', content: 'u2' },
    ],
  }
  const out = finalizeWorkerPayload({
    body,
    reqHeaders: {},
    // Request fields and their beta gates share the existing CLI body channel.
    exec: { homeDir: '', vm: { claude: { mode: 'setup-token', scope: 'user:inference' } } },
    identity: null,
    cliHop: true,
  })
  // 9ecee337: mid-conversation-system is GA in 2.1.303; role=system stays without the beta.
  assert.ok(!out.body.betas.includes('mid-conversation-system-2026-04-07'))
  assert.deepEqual(
    out.body.messages.map((message) => message.role),
    ['user', 'system', 'assistant', 'user'],
  )
  assert.deepEqual(out.body.system, body.system)
})

test('cli-hop keeps the caller compact window outside settings', () => {
  const inbound = {
    model: 'claude-opus-5-5',
    messages: [{ role: 'user', content: 'hi' }],
    settings: { theme: 'light', env: { CLAUDE_CODE_AUTO_COMPACT_WINDOW: '1000000', TZ: 'UTC' } },
  }
  const autoCompactWindow = callerAutoCompactWindow(inbound)
  const sanitized = sanitizeInboundBody(inbound, defaultSeedPolicy())
  assert.equal(callerAutoCompactWindow(sanitized), null)
  const prepared = prepareCliHopBody(sanitized, { autoCompactWindow })
  const out = finalizeWorkerPayload({
    body: prepared,
    reqHeaders: {},
    exec: { homeDir: '', vm: { claude: { mode: 'setup-token', scope: 'user:inference' } } },
    identity: null,
    cliHop: true,
  })
  assert.equal(sanitized.settings, undefined)
  assert.equal(out.body.settings, undefined)
  assert.equal(out.body.env, undefined)
  assert.equal(out.body.auto_compact_window, 1000000)
})

test('setup-token cli-hop summarizes hidden thinking by default and keeps updates when passthrough', () => {
  const exec = { homeDir: '', vm: { claude: { mode: 'setup-token', scope: 'user:inference' } } }
  const updates = finalizeWorkerPayload({
    body: {
      model: 'claude-opus-5-5',
      thinking: { type: 'adaptive', display: 'updates' },
      messages: [{ role: 'user', content: 'hi' }],
    },
    reqHeaders: {},
    exec,
    identity: null,
    cliHop: true,
  })
  assert.equal(updates.body.thinking.type, 'adaptive')
  assert.equal(updates.body.thinking.display, 'summarized')
  assert.ok(!updates.body.betas.includes('thinking-display-updates-2026-08-18'))
  assert.ok(!updates.body.betas.includes('claude-code-20250219'))
  const passed = finalizeWorkerPayload({
    body: {
      model: 'claude-opus-5-5',
      thinking: { type: 'adaptive', display: 'updates' },
      messages: [{ role: 'user', content: 'hi' }],
    },
    reqHeaders: {},
    exec,
    identity: null,
    routing: { compatibility: { thinking_display: 'passthrough' } },
    cliHop: true,
  })
  assert.equal(passed.body.thinking.display, 'updates')
  assert.ok(passed.body.betas.includes('thinking-display-updates-2026-08-18'))
})

test('CRAG aligns sampling after resolving explicit or default thinking', () => {
  const exec = { workerStatus: { runtime_variant: 'crag-v2', capabilities: ['generation_controls_v3'] } }
  const sampling = { temperature: 0.5, top_p: 0.9, top_k: 10 }
  for (const [thinking, expectedType] of [
    [undefined, 'adaptive'],
    [{ type: 'adaptive' }, 'adaptive'],
    [{ type: 'enabled', budget_tokens: 1024 }, 'enabled'],
    [{ type: 'disabled' }, 'disabled'],
  ]) {
    const { body } = finalizeWorkerPayload({
      body: {
        model: thinking?.type === 'adaptive' || !thinking ? 'claude-opus-5-5' : 'claude-opus-4-8',
        max_tokens: 2048,
        messages: [{ role: 'user', content: 'hello' }],
        thinking,
        ...sampling,
      },
      exec,
      cliHop: true,
    })
    assert.equal(body.thinking.type, expectedType)
    if (expectedType === 'disabled') {
      for (const [key, value] of Object.entries(sampling)) assert.equal(body[key], value)
      continue
    }
    assert.equal(body.temperature, 1)
    assert.equal(Object.hasOwn(body, 'top_p'), false)
    assert.equal(Object.hasOwn(body, 'top_k'), false)
  }
})

test('cli-hop appends inline-tools when a message carries a tool_definition', () => {
  const block = {
    type: 'tool_addition',
    tool: {
      type: 'tool_definition',
      definition: { name: 'lookup', description: 'lookup', input_schema: { type: 'object' } },
    },
  }
  const out = finalizeWorkerPayload({
    body: {
      model: 'claude-opus-5-5',
      messages: [
        { role: 'user', content: 'hi' },
        { role: 'system', content: [{ type: 'text', text: 'note' }, block] },
      ],
    },
    reqHeaders: { 'anthropic-beta': 'inline-tools-2026-09-15' },
    exec: { homeDir: '', vm: { claude: { mode: 'setup-token', scope: 'user:inference' } } },
    identity: null,
    cliHop: true,
  })
  assert.ok(out.body.betas.includes('inline-tools-2026-09-15'))
  assert.equal(out.body.messages[1].content[1].tool.type, 'tool_definition')
  const plain = finalizeWorkerPayload({
    body: { model: 'claude-opus-5-5', messages: [{ role: 'user', content: 'hi' }] },
    reqHeaders: { 'anthropic-beta': 'inline-tools-2026-09-15' },
    exec: { homeDir: '', vm: { claude: { mode: 'setup-token', scope: 'user:inference' } } },
    identity: null,
    cliHop: true,
  })
  assert.ok(!plain.body.betas.includes('inline-tools-2026-09-15'))
})

test('CRAG v2 receives the preset model boundary only from a worker that consumes it', () => {
  const body = { model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hi' }] }
  const reqHeaders = {}
  const vm = { dataplane: 'crag', crag_kernel_version: 'v2', claude: { mode: 'setup-token', scope: 'user:inference' } }
  const crag = finalizeWorkerPayload({
    body,
    reqHeaders,
    exec: {
      homeDir: '',
      vm,
      workerStatus: { runtime_variant: 'crag-v2', capabilities: ['linux_tui_pty'] },
    },
    identity: null,
  })
  assert.equal(crag.body.crag_model.id, 'claude-haiku-4-5-20251001')
  assert.equal(crag.body.crag_model.capabilities.supports_context_management, false)
  assert.equal(crag.body.crag_model.capabilities.supports_effort, false)
  assert.equal(crag.body.crag_model.params.max_tokens_default, 8192)
  assert.equal(crag.body.crag_model.params.max_tokens_cap, 64000)
  assert.ok(crag.body.crag_model.betas.drop.includes('context-management-2025-06-27'))
  const forwarded = finalizeWorkerPayload({
    body: { ...body, crag_prompt: { mode: 'append', text: 'caller' }, crag_model: { id: 'leaked' } },
    reqHeaders,
    exec: { homeDir: '', vm, workerStatus: { runtime_variant: 'crag-v2', execution_mode: 'crag_slots' } },
    identity: null,
  })
  assert.equal(forwarded.body.crag_model, undefined)
  assert.equal(forwarded.body.crag_prompt, undefined)
  const wrap = finalizeWorkerPayload({
    body,
    reqHeaders,
    exec: { homeDir: '', vm: { dataplane: 'wrap', claude: { mode: 'setup-token', scope: 'user:inference' } } },
    identity: null,
  })
  assert.equal(wrap.body.crag_model, undefined)
})

test('a wrap VM does not inherit a global CRAG v2 route', () => {
  const body = {
    model: 'claude-haiku-4-5',
    crag_prompt: { mode: 'append', text: 'caller' },
    messages: [{ role: 'user', content: 'hi' }],
  }
  const wrap = finalizeWorkerPayload({
    body,
    reqHeaders: {},
    exec: { homeDir: '', vm: { dataplane: 'wrap' } },
    routing: { inference: { dataplane: 'crag', crag_kernel_version: 'v2' } },
    identity: null,
  })
  assert.equal(wrap.body.crag_model, undefined)
  assert.equal(wrap.body.crag_prompt, undefined)
  const forced = finalizeWorkerPayload({
    body,
    reqHeaders: {},
    exec: {
      homeDir: '',
      vm: { dataplane: 'wrap' },
      workerStatus: { runtime_variant: 'crag-v2', capabilities: ['linux_tui_pty'] },
    },
    identity: null,
    cragPrint: false,
  })
  assert.equal(forced.body.crag_model, undefined)
  // A live native worker can override stale VM metadata, but model support is not prompt support.
  const modelOnly = finalizeWorkerPayload({
    body,
    reqHeaders: {},
    exec: {
      homeDir: '',
      vm: { dataplane: 'wrap' },
      workerStatus: { runtime_variant: 'crag-v2', capabilities: ['model_directive'] },
    },
    identity: null,
  })
  assert.equal(modelOnly.body.crag_model.id, 'claude-haiku-4-5-20251001')
  assert.equal(Object.hasOwn(modelOnly.body, 'crag_prompt'), false)
})

const unix = process.platform !== 'win32'
const unixTest = unix ? test : test.skip

async function fixture(handler) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-go-client-'))
  const slot = path.join(root, 'vm-01')
  const runDir = path.join(slot, 'run')
  const homeDir = path.join(slot, 'cli-home')
  fs.mkdirSync(runDir, { recursive: true })
  fs.mkdirSync(homeDir, { recursive: true })
  fs.writeFileSync(path.join(runDir, 'internal.token'), 'internal-test\n', { mode: 0o600 })
  const socket = path.join(runDir, 'worker.sock')
  const server = http.createServer(handler)
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(socket, resolve)
  })
  return {
    exec: {
      vmId: 'vm-01',
      homeDir,
      vm: {
        runtime: {
          worker_socket: socket,
          worker_run_dir: runDir,
          worker_token_file: path.join(runDir, 'internal.token'),
        },
      },
    },
    async close() {
      await new Promise((resolve) => server.close(resolve))
      fs.rmSync(root, { recursive: true, force: true })
    },
  }
}

function writeData(res, event) {
  res.write(`data: ${JSON.stringify(event)}\n\n`)
}

const noClaudeAccount = { error: 'No signed-in Claude account found', code: 'NO_ACCOUNT' }

for (const [status, stream] of [
  [200, false],
  [502, false],
  [200, true],
]) {
  unixTest(`Claude slot login failure in HTTP ${status} JSON (stream=${stream}) is not a caller error`, async (t) => {
    const fx = await fixture((_req, res) => {
      res.writeHead(status, { 'content-type': 'application/json' })
      res.end(JSON.stringify(noClaudeAccount))
    })
    t.after(() => fx.close())
    const lines = []
    const result = await (stream ? streamGoWorker : callGoWorker)({
      exec: fx.exec,
      body: { model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hi' }] },
      onEvent: (line) => lines.push(line),
    })
    assert.equal(result.ok, false)
    assert.equal(result.status, 503)
    assert.equal(result.body.error.code, 'slot_oauth_unavailable')
    const policy = classifyUpstreamResult(result)
    assert.equal(policy.action, 'continue')
    assert.equal(policy.retrySameAccount, false)
    assert.equal(policy.cooldownUntil, null)
    const mapped = mapUpstreamError(result.status, result.body, result.headers)
    assert.equal(mapped.body.error.code, 'pool_unavailable')
    assert.doesNotMatch(JSON.stringify(mapped), /NO_ACCOUNT|No signed-in Claude account found|slot_oauth_unavailable/)
    assert.deepEqual(lines, [])
  })
}

for (const committed of [false, true]) {
  unixTest(`Claude SSE login error stays private (committed=${committed})`, async (t) => {
    const fx = await fixture((_req, res) => {
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      writeData(res, { type: 'message_start', message: { content: [] } })
      if (committed)
        writeData(res, { type: 'content_block_start', index: 0, content_block: { type: 'text', text: 'partial' } })
      res.write('event: error\n')
      writeData(
        res,
        committed
          ? {
              type: 'error',
              error: { type: 'api_error', message: `provider error: ${JSON.stringify(noClaudeAccount)}` },
            }
          : noClaudeAccount,
      )
      res.end()
    })
    t.after(() => fx.close())
    const lines = []
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hi' }] },
      onEvent: (line) => lines.push(line),
    })
    assert.equal(result.committed, committed)
    assert.equal(result.status, 503)
    assert.equal(result.body.error.code, 'slot_oauth_unavailable')
    assert.equal(classifyUpstreamResult(result).action, committed ? 'stop' : 'continue')
    if (committed) {
      assert.match(lines.join('\n'), /partial/)
      const remapper = createAnthropicSseErrorRemapper()
      assert.match(lines.map((line) => remapper.remapLine(line)).join('\n'), /pool_unavailable/)
    } else assert.deepEqual(lines, [])
    assert.doesNotMatch(lines.join('\n'), /NO_ACCOUNT|No signed-in Claude account found|slot_oauth_unavailable/)
  })
}

unixTest('native handoff keeps flat slot login errors off the public stream', async (t) => {
  const fx = await fixture((_req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    res.write('event: error\n')
    writeData(res, noClaudeAccount)
    res.end()
  })
  t.after(() => fx.close())
  fx.exec.workerStatus = { runtime_variant: 'crag-v2', capabilities: ['native_handoff_v1'] }
  const lines = []
  const body = { model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hi' }] }
  const result = await streamGoWorker({
    exec: fx.exec,
    managedCrag: true,
    cragPrint: false,
    envelope: { body, headers: {}, stream: true },
    onEvent: (line) => lines.push(line),
  })
  assert.equal(result.nativeHandoff, true)
  assert.equal(result.committed, false)
  assert.equal(result.status, 503)
  assert.equal(result.body.error.code, 'slot_oauth_unavailable')
  assert.deepEqual(lines, [])
})

for (const eventType of ['response.completed', 'response.incomplete']) {
  unixTest(`Codex delivers ${eventType} without any assistant deltas`, async (t) => {
    const incomplete = eventType === 'response.incomplete'
    const response = {
      id: 'resp_test',
      status: incomplete ? 'incomplete' : 'completed',
      output: [],
      ...(incomplete ? { incomplete_details: { reason: 'max_output_tokens' } } : {}),
      usage: { input_tokens: 20000, output_tokens: 0 },
    }
    const events = [
      { type: 'response.created', response: { id: response.id } },
      { type: eventType, response },
    ]
    const fx = await fixture((req, res) => {
      req.resume()
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      for (const event of events) writeData(res, event)
      res.end()
    })
    t.after(() => fx.close())
    fx.exec.vm.runtime.codex_kernel_socket = fx.exec.vm.runtime.worker_socket
    const received = []
    const result = await streamCodexKernel({
      exec: fx.exec,
      envelope: { body: { model: 'gpt-6.2-sol', input: [] } },
      onEvent(line) {
        if (line.startsWith('data:')) received.push(JSON.parse(line.slice(5)))
      },
    })
    assert.deepEqual(received, events)
    assert.equal(result.ok, true)
    assert.equal(result.status, 200)
    assert.equal(result.terminalState, incomplete ? 'incomplete' : 'verified')
    assert.deepEqual(result.body, response)
    assert.deepEqual(result.usage, response.usage)
  })
}

unixTest('Codex EOF without a terminal event is a failure even with reported usage', async (t) => {
  const fx = await fixture((req, res) => {
    req.resume()
    res.writeHead(200, { 'content-type': 'text/event-stream' })
    writeData(res, { type: 'response.in_progress', response: { usage: { input_tokens: 20000, output_tokens: 0 } } })
    res.end()
  })
  t.after(() => fx.close())
  fx.exec.vm.runtime.codex_kernel_socket = fx.exec.vm.runtime.worker_socket
  const result = await streamCodexKernel({ exec: fx.exec, envelope: { body: { input: [] } } })
  assert.equal(result.ok, false)
  assert.equal(result.status, 502)
  assert.equal(result.upstreamStatus, 200)
  assert.equal(result.body.error.code, 'upstream_stream_incomplete')
  assert.equal(result.usage.input_tokens, 20000)
})

unixTest('Codex EOF after visible output sends a failed event, not an implicit success', async (t) => {
  const fx = await fixture((req, res) => {
    req.resume()
    res.writeHead(200, { 'content-type': 'text/event-stream' })
    writeData(res, { type: 'response.created', response: { id: 'resp_truncated' } })
    writeData(res, { type: 'response.output_text.delta', delta: 'Partial' })
    res.end()
  })
  t.after(() => fx.close())
  fx.exec.vm.runtime.codex_kernel_socket = fx.exec.vm.runtime.worker_socket
  const frames = []
  const result = await streamCodexKernel({
    exec: fx.exec,
    envelope: { body: { input: [] } },
    onEvent(line) {
      if (line.startsWith('data:')) frames.push(JSON.parse(line.slice(5)))
    },
  })
  assert.equal(result.ok, false)
  assert.equal(result.committed, true)
  assert.deepEqual(
    frames.map((frame) => frame.type),
    ['response.created', 'response.output_text.delta', 'response.failed'],
  )
  assert.equal(frames.at(-1).response.id, 'resp_truncated')
  assert.equal(frames.at(-1).response.error.code, 'upstream_stream_incomplete')
})

unixTest('Codex response.failed before commitment keeps its provider error', async (t) => {
  const error = { type: 'invalid_request_error', code: 'invalid_tool', message: 'Invalid tool', param: 'tools' }
  const fx = await fixture((req, res) => {
    req.resume()
    res.writeHead(200, { 'content-type': 'text/event-stream' })
    writeData(res, { type: 'response.failed', response: { status: 'failed', error } })
    res.end()
  })
  t.after(() => fx.close())
  fx.exec.vm.runtime.codex_kernel_socket = fx.exec.vm.runtime.worker_socket
  const result = await streamCodexKernel({ exec: fx.exec, envelope: { body: { input: [] } } })
  assert.equal(result.ok, false)
  assert.equal(result.committed, false)
  assert.equal(result.status, 400)
  assert.deepEqual(result.body.error, error)
})

function gate() {
  let release
  const ready = new Promise((resolve) => {
    release = resolve
  })
  return { ready, release }
}

unixTest('callGoWorker sends envelope over authenticated Unix socket', async () => {
  const fx = await fixture(async (req, res) => {
    assert.equal(req.headers['x-internal-token'], 'internal-test')
    assert.equal(req.headers['x-kin-internal-token'], 'internal-test')
    assert.equal(req.url, '/internal/v1/messages')
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    const envelope = JSON.parse(Buffer.concat(chunks).toString('utf8'))
    assert.equal(envelope.body.model, 'claude-test')
    assert.equal(envelope.cache_ttl, '1h')
    assert.equal(envelope.preserve_cache_breakpoints, false)
    assert.equal(envelope.stream, false)
    assert.match(envelope.headers['user-agent'], /^claude-cli\//)
    res.setHeader('content-type', 'application/json')
    res.setHeader('x-terminal-state', 'verified')
    res.end(
      JSON.stringify({
        type: 'message',
        id: 'msg_test',
        role: 'assistant',
        content: [{ type: 'text', text: 'ok' }],
        usage: { input_tokens: 1, output_tokens: 1 },
      }),
    )
  })
  try {
    const result = await callGoWorker({
      exec: fx.exec,
      body: { model: 'claude-test', messages: [{ role: 'user', content: 'hi' }] },
      cacheTtl: '1h',
      reqHeaders: { 'user-agent': 'test-client' },
    })
    assert.equal(result.ok, true)
    assert.equal(result.terminalState, 'verified')
    assert.equal(result.body.content[0].text, 'ok')
  } finally {
    await fx.close()
  }
})

unixTest('callGoWorker puts caller cwd only in an authorized native Unix socket envelope', async () => {
  const posted = []
  const fx = await fixture(async (req, res) => {
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    posted.push({
      method: req.method,
      url: req.url,
      token: req.headers['x-kin-internal-token'],
      envelope: JSON.parse(Buffer.concat(chunks).toString('utf8')),
    })
    res.writeHead(200, { 'content-type': 'application/json', 'x-terminal-state': 'verified' })
    res.end(JSON.stringify({ type: 'message', role: 'assistant', content: [{ type: 'text', text: 'ok' }] }))
  })
  const callerCwd = '/synthetic/work space/项目'
  const body = {
    model: 'claude-haiku-4-5',
    messages: [{ role: 'user', content: 'hi' }],
    crag_prompt: { mode: 'append', text: 'caller guidance' },
    caller_cwd: '/synthetic/forged-body-value',
  }
  try {
    for (const [name, variant, capabilities, cwd, cragPrint, expectCwd, expectPrompt] of [
      ['authorized', 'crag-v2', ['caller_cwd', 'prompt_append'], callerCwd, null, true, true],
      ['cwd only', 'crag-v2', ['caller_cwd'], callerCwd, null, true, false],
      ['append only', 'crag-v2', ['prompt_append'], callerCwd, null, false, true],
      ['not native', 'cli-node', ['caller_cwd', 'prompt_append'], callerCwd, null, false, false],
      ['print disabled', 'crag-v2', ['caller_cwd', 'prompt_append'], callerCwd, false, false, false],
      ['no trusted cwd', 'crag-v2', ['caller_cwd', 'prompt_append'], null, null, false, true],
    ]) {
      const result = await callGoWorker({
        exec: { ...fx.exec, workerStatus: { runtime_variant: variant, capabilities } },
        body,
        callerCwd: cwd,
        cragPrint,
        timeoutMs: 3000,
      })
      assert.equal(result.ok, true, name)
      assert.equal(posted.length, 1, name)
      const { method, url, token, envelope } = posted.pop()
      assert.deepEqual({ method, url, token }, { method: 'POST', url: '/internal/v1/messages', token: 'internal-test' })
      assert.equal(Object.hasOwn(envelope, 'caller_cwd'), expectCwd, name)
      if (expectCwd) assert.equal(envelope.caller_cwd, callerCwd, name)
      assert.equal(Object.hasOwn(envelope.body, 'caller_cwd'), false, name)
      assert.equal(JSON.stringify(envelope.body).includes(callerCwd), false, name)
      assert.equal(JSON.stringify(envelope).includes(body.caller_cwd), false, name)
      assert.deepEqual(envelope.body.crag_prompt, expectPrompt ? body.crag_prompt : undefined, name)
      assert.equal(Object.hasOwn(envelope.body, 'crag_model'), false, name)
    }
  } finally {
    await fx.close()
  }
})

unixTest('redaction masks caller cwd and omits it when the masked value is no longer absolute', async (t) => {
  const rawCwd = '/synthetic/private-workspace'
  const posted = []
  const fx = await fixture(async (req, res) => {
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    posted.push(JSON.parse(Buffer.concat(chunks).toString('utf8')))
    res.writeHead(200, { 'content-type': 'application/json', 'x-terminal-state': 'verified' })
    res.end(JSON.stringify({ type: 'message', role: 'assistant', content: [] }))
  })
  t.after(async () => {
    publishRedactionForTests(null)
    await fx.close()
  })
  const policy = normalizeRedaction({ enabled: true, secrets: true, personal: false })
  const exec = { ...fx.exec, workerStatus: { runtime_variant: 'crag-v2', capabilities: ['caller_cwd'] } }
  const body = { model: 'claude-haiku-4-5', messages: [{ role: 'user', content: rawCwd }] }
  for (const replacement of ['/synthetic/{{R_PATH_fixture}}', '{{R_PATH_fixture}}']) {
    publishRedactionForTests({
      enabled: true,
      ready: true,
      policy,
      client: {
        async mask({ body }) {
          return { body: body.replaceAll(rawCwd, replacement) }
        },
        async restore({ body }) {
          return { body }
        },
      },
    })
    const result = await callGoWorker({
      exec,
      body,
      callerCwd: rawCwd,
      routing: { redaction: policy },
      redactionPrincipal: 'fixture-principal',
      timeoutMs: 3000,
    })
    assert.equal(result.ok, true)
    assert.equal(posted.length, 1)
    const envelope = posted.pop()
    assert.equal(JSON.stringify(envelope).includes(rawCwd), false)
    assert.ok(JSON.stringify(envelope.body.messages).includes(replacement))
    assert.equal(envelope.caller_cwd, replacement.startsWith('/') ? replacement : undefined)
  }
})

unixTest('prebuilt Claude call and stream envelopes rectify tool references and drop cwd', async (t) => {
  const posted = []
  const fx = await fixture(async (req, res) => {
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    const envelope = JSON.parse(Buffer.concat(chunks).toString('utf8'))
    posted.push(envelope)
    if (envelope.stream) {
      res.writeHead(200, { 'content-type': 'text/event-stream', 'x-terminal-state': 'verified' })
      writeData(res, { type: 'message_start', message: { id: 'msg_prebuilt' } })
      writeData(res, { type: 'message_stop' })
      res.end()
      return
    }
    res.writeHead(200, { 'content-type': 'application/json', 'x-terminal-state': 'verified' })
    res.end(JSON.stringify({ type: 'message', role: 'assistant', content: [] }))
  })
  t.after(() => fx.close())
  const callerCwd = '/synthetic/untrusted-prebuilt'
  const body = {
    model: 'claude-haiku-4-5',
    messages: [
      { role: 'user', content: 'hi' },
      { role: 'assistant', content: [{ type: 'tool_use', id: 'toolu_1', name: 'search', input: {} }] },
      {
        role: 'user',
        content: [
          {
            type: 'tool_result',
            tool_use_id: 'toolu_1',
            content: [{ type: 'tool_reference', tool_name: 'previous_tool' }],
          },
        ],
      },
    ],
  }
  for (const [send, stream] of [
    [callGoWorker, false],
    [streamGoWorker, true],
  ]) {
    const result = await send({
      exec: { ...fx.exec, workerStatus: { runtime_variant: 'crag-v2', capabilities: ['caller_cwd'] } },
      envelope: { body: { ...body, caller_cwd: callerCwd }, caller_cwd: callerCwd, stream },
      timeoutMs: 3000,
    })
    assert.equal(result.ok, true)
    assert.equal(posted.length, 1)
    const sent = posted.pop()
    assert.equal(Object.hasOwn(sent, 'caller_cwd'), false)
    assert.equal(sent.body.caller_cwd, undefined)
    assert.deepEqual(sent.body.messages[0], { role: 'user', content: [{ type: 'text', text: 'hi' }] })
    assert.deepEqual(sent.body.messages[2].content[0].content, [
      { type: 'text', text: '[tool_reference: previous_tool]' },
    ])
  }
})

unixTest('callGoWorker and streamGoWorker report exactly the envelope they post', async () => {
  const posted = []
  const fx = await fixture(async (req, res) => {
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    posted.push(JSON.parse(Buffer.concat(chunks).toString('utf8')))
    if (posted.length === 1) {
      res.setHeader('content-type', 'application/json')
      res.setHeader('x-terminal-state', 'verified')
      res.end(JSON.stringify({ type: 'message', role: 'assistant', content: [{ type: 'text', text: 'ok' }] }))
      return
    }
    res.setHeader('content-type', 'text/event-stream')
    res.write('event: message_start\ndata: {"type":"message_start","message":{"id":"msg_env"}}\n\n')
    res.write('event: message_stop\ndata: {"type":"message_stop"}\n\n')
    res.end()
  })
  try {
    const reported = []
    const body = {
      model: 'claude-opus-5-5',
      system: [{ type: 'text', text: 'x-anthropic-billing-header: cc_version=2.1.296.abc; cc_entrypoint=sdk-cli;' }],
      messages: [{ role: 'user', content: 'hi' }],
    }
    await callGoWorker({ exec: fx.exec, body, cliHop: true, onEnvelope: (envelope) => reported.push(envelope) })
    await streamGoWorker({
      exec: fx.exec,
      body: { ...body, stream: true },
      cliHop: true,
      onEnvelope: (envelope) => reported.push(envelope),
    })
    assert.equal(reported.length, 2)
    for (const [i, envelope] of reported.entries()) {
      const { request_id: _id, ...sent } = posted[i]
      // 日志拿到的就是 POST 出去的那份：cli-hop 补上的 betas、补齐的 cch 都在里面。
      assert.deepEqual(JSON.parse(JSON.stringify(envelope)), sent)
      assert.ok(Array.isArray(envelope.body.betas))
      assert.match(envelope.body.system[0].text, /\bcch=[0-9a-f]{5};/)
    }
  } finally {
    await fx.close()
  }
})

unixTest('a throwing envelope observer does not fail the hop', async () => {
  const fx = await fixture(async (req, res) => {
    req.resume()
    await new Promise((resolve) => req.on('end', resolve))
    res.setHeader('content-type', 'application/json')
    res.setHeader('x-terminal-state', 'verified')
    res.end(JSON.stringify({ type: 'message', role: 'assistant', content: [{ type: 'text', text: 'ok' }] }))
  })
  try {
    const result = await callGoWorker({
      exec: fx.exec,
      body: { model: 'claude-test', messages: [{ role: 'user', content: 'hi' }] },
      onEnvelope: () => {
        throw new Error('observer broke')
      },
    })
    assert.equal(result.ok, true)
    assert.equal(result.body.content[0].text, 'ok')
  } finally {
    await fx.close()
  }
})

unixTest('Rust health and inference authenticate with the namespaced kernel header', async () => {
  const fx = await fixture(async (req, res) => {
    res.setHeader('content-type', 'application/json')
    if (req.headers['x-kin-internal-token'] !== 'internal-test') {
      res.writeHead(401).end(JSON.stringify({ ok: false, error: { code: 'internal_auth_failed' } }))
      return
    }
    if (req.url === '/internal/health') {
      res.end(JSON.stringify({ ok: true, engine: 'rust', healthy: true, ready_slots: 20 }))
      return
    }
    for await (const _chunk of req) {
    }
    res.end(JSON.stringify({ type: 'message', role: 'assistant', content: [{ type: 'text', text: 'ok' }] }))
  })
  try {
    fx.exec.vm.runtime.kernel_socket = fx.exec.vm.runtime.worker_socket
    const health = await rustKernelHealth(fx.exec)
    assert.equal(health.status, 200)
    assert.equal(health.ok, true)
    const result = await callRustKernel({
      exec: fx.exec,
      body: { model: 'claude-test', messages: [{ role: 'user', content: 'hello' }] },
    })
    assert.equal(result.ok, true)
    assert.equal(result.body.content[0].text, 'ok')
  } finally {
    await fx.close()
  }
})

unixTest('API kernel forwarding uses the header required by its Go authorize handler', async () => {
  const fx = await fixture(async (req, res) => {
    res.setHeader('content-type', 'application/json')
    if (req.headers['x-kin-internal-token'] !== 'internal-test') {
      res.writeHead(401).end(JSON.stringify({ ok: false, error: { code: 'internal_auth_failed' } }))
      return
    }
    assert.equal(req.url, '/internal/forward')
    for await (const _chunk of req) {
    }
    res.end(JSON.stringify({ ok: true }))
  })
  const previousSocket = process.env.KIN_API_KERNEL_SOCK
  const previousToken = process.env.KIN_API_KERNEL_TOKEN
  try {
    process.env.KIN_API_KERNEL_SOCK = fx.exec.vm.runtime.worker_socket
    process.env.KIN_API_KERNEL_TOKEN = fx.exec.vm.runtime.worker_token_file
    const response = await forwardApi({ cfg: {}, url: 'https://api.example.test/v1/messages', body: {} })
    assert.equal(response.statusCode, 200)
    assert.deepEqual(await readApiJson(response), { ok: true })
  } finally {
    if (previousSocket == null) delete process.env.KIN_API_KERNEL_SOCK
    else process.env.KIN_API_KERNEL_SOCK = previousSocket
    if (previousToken == null) delete process.env.KIN_API_KERNEL_TOKEN
    else process.env.KIN_API_KERNEL_TOKEN = previousToken
    await fx.close()
  }
})

unixTest('callGoWorker marks null TTL as client-owned cache breakpoints', async () => {
  const fx = await fixture(async (req, res) => {
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    const envelope = JSON.parse(Buffer.concat(chunks).toString('utf8'))
    assert.equal(envelope.cache_ttl, null)
    assert.equal(envelope.preserve_cache_breakpoints, true)
    res.setHeader('content-type', 'application/json')
    res.end(JSON.stringify({ type: 'message', role: 'assistant', content: [{ type: 'text', text: 'ok' }] }))
  })
  try {
    const result = await callGoWorker({
      exec: fx.exec,
      body: { model: 'claude-test', messages: [{ role: 'user', content: 'hi' }] },
      cacheTtl: null,
    })
    assert.equal(result.ok, true)
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker accepts message_stop before delayed EOF', async () => {
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    res.setHeader('trailer', 'x-terminal-state')
    res.write('event: message_start\ndata: {"type":"message_start","message":{}}\n\n')
    res.write('event: message_stop\ndata: {"type":"message_stop"}\n\n')
    res.addTrailers({ 'x-terminal-state': 'verified' })
    setTimeout(() => res.end(), 50)
  })
  try {
    const lines = []
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-test', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      onEvent: (line) => lines.push(line),
    })
    assert.equal(result.ok, true)
    assert.equal(result.terminalState, 'verified')
    assert.equal(result.committed, true)
    assert.ok(lines.some((line) => line.includes('message_stop')))
  } finally {
    await fx.close()
  }
})

unixTest('fragmented final-header diagnostics do not start idle timing, commit, or reach downstream', async () => {
  const fx = await fixture((req, res) => {
    req.resume()
    res.setHeader('content-type', 'text/event-stream')
    res.write('event: kin_outbound_head')
    setImmediate(() => res.write('ers\ndata: {"type":"kin_outbound_headers","headers":{"content-length":"123"}}\n\n'))
    setTimeout(() => res.end('event: message_stop\ndata: {"type":"message_stop"}\n\n'), 1200)
  })
  try {
    const lines = []
    const snapshots = []
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-test', messages: [{ role: 'user', content: 'hi' }] },
      timeoutMs: 5000,
      idleTimeoutMs: 10,
      onOutboundHeaders: (headers) => snapshots.push(headers),
      onEvent: (line) => lines.push(line),
    })
    assert.equal(result.ok, true)
    assert.equal(result.ttftMs, null)
    assert.deepEqual(snapshots, [{ 'content-length': '123' }])
    assert.doesNotMatch(lines.join('\n'), /kin_outbound_headers|content-length/)
  } finally {
    await fx.close()
  }
})

unixTest('final headers survive an upstream error without becoming a downstream commit', async () => {
  const fx = await fixture((req, res) => {
    req.resume()
    res.setHeader('content-type', 'text/event-stream')
    res.write(
      'event: kin_outbound_headers\ndata: {"type":"kin_outbound_headers","headers":{"x-stainless-retry-count":"1"}}\n\n',
    )
    res.end('event: error\ndata: {"type":"error","error":{"type":"overloaded_error","message":"busy"}}\n\n')
  })
  try {
    const snapshots = []
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-test', messages: [{ role: 'user', content: 'hi' }] },
      onOutboundHeaders: (headers) => snapshots.push(headers),
    })
    assert.equal(result.ok, false)
    assert.equal(result.committed, false)
    assert.deepEqual(snapshots, [{ 'x-stainless-retry-count': '1' }])
  } finally {
    await fx.close()
  }
})

unixTest('a reported final body is capped at 10000 tokens and stays off the caller stream', async () => {
  const fx = await fixture((req, res) => {
    req.resume()
    res.setHeader('content-type', 'text/event-stream')
    const body = '汉'.repeat(10_050)
    res.write(
      `event: kin_outbound_headers\ndata: ${JSON.stringify({
        type: 'kin_outbound_headers',
        headers: { 'user-agent': 'claude-cli/2.1.317 (external, cli)', authorization: 'Bearer secret' },
        body,
        body_truncated: false,
      })}\n\n`,
    )
    res.end('event: message_stop\ndata: {"type":"message_stop"}\n\n')
  })
  try {
    const lines = []
    const snapshots = []
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-test', messages: [{ role: 'user', content: 'hi' }] },
      onOutboundHeaders: (headers, extra) => snapshots.push({ headers, extra }),
      onEvent: (line) => lines.push(line),
    })
    assert.equal(result.ok, true)
    assert.equal(snapshots[0].headers['user-agent'], 'claude-cli/2.1.317 (external, cli)')
    assert.equal(snapshots[0].extra.body.length, 10_000)
    assert.equal(snapshots[0].extra.body_truncated, true)
    assert.doesNotMatch(lines.join('\n'), /kin_outbound_headers|2\.1\.317/)
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker names the aborted hop to the kernel cancel route', async () => {
  let hopId = null
  let cancelled = null
  const sawCancel = new Promise((resolve) => {
    cancelled = resolve
  })
  const fx = await fixture(async (req, res) => {
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    const payload = JSON.parse(Buffer.concat(chunks).toString('utf8'))
    if (req.url === '/internal/v1/cancel') {
      res.setHeader('content-type', 'application/json')
      res.end('{"ok":true,"cancelled":true}')
      cancelled(payload.request_id)
      return
    }
    hopId = payload.request_id
    res.setHeader('content-type', 'text/event-stream')
    res.write('event: message_start\ndata: {"type":"message_start","message":{}}\n\n')
  })
  try {
    const controller = new AbortController()
    const pending = streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-test', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      signal: controller.signal,
    })
    while (!hopId) await new Promise((resolve) => setTimeout(resolve, 5))
    controller.abort()
    const result = await pending
    assert.equal(result.body.error.code, 'client_cancelled')
    assert.equal(await sawCancel, hopId)
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker accepts message_stop with usage trailers', async () => {
  const fx = await fixture((req, res) => {
    assert.equal(req.headers.te, 'trailers')
    res.setHeader('content-type', 'text/event-stream')
    res.setHeader('trailer', 'x-terminal-state, x-usage, x-model, x-stop-reason')
    res.write('data: {"type":"message_start","message":{"model":"claude-haiku-4-5-20251001"}}\n\n')
    res.write('data: {"type":"message_stop"}\n\n')
    res.addTrailers({
      'x-terminal-state': 'verified',
      'x-usage': JSON.stringify({ input_tokens: 12, output_tokens: 0 }),
      'x-model': 'claude-haiku-4-5-20251001',
      'x-stop-reason': 'end_turn',
    })
    res.end()
  })
  try {
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-haiku-4-5-20251001', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      onEvent: () => {},
    })
    assert.equal(result.ok, true)
    assert.equal(result.terminalState, 'verified')
    assert.equal(result.usage.input_tokens, 12)
    assert.equal(result.model, 'claude-haiku-4-5-20251001')
    assert.equal(result.stopReason, 'end_turn')
    assert.equal(result.ttftMs, null)
    assert.equal(result.firstTokenAt, null)
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker does not stamp TTFT on metadata-only Responses complete', async () => {
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    res.setHeader('trailer', 'x-terminal-state, x-usage, x-model, x-stop-reason')
    writeData(res, { type: 'response.created', response: { id: 'resp_1', model: 'gpt-5.4' } })
    writeData(res, { type: 'response.in_progress', response: { id: 'resp_1' } })
    writeData(res, {
      type: 'response.completed',
      response: { id: 'resp_1', model: 'gpt-5.4', usage: { input_tokens: 12, output_tokens: 0 } },
    })
    res.addTrailers({
      'x-terminal-state': 'verified',
      'x-usage': JSON.stringify({ input_tokens: 12, output_tokens: 0 }),
      'x-model': 'gpt-5.4',
      'x-stop-reason': 'completed',
    })
    res.end()
  })
  try {
    const result = await streamGoWorker({
      exec: fx.exec,
      envelope: { body: { model: 'gpt-5.4', input: [] }, stream: true },
      requestPath: '/internal/v1/codex/responses',
      onEvent: () => {},
    })
    assert.equal(result.usage.input_tokens, 12)
    assert.equal(result.model, 'gpt-5.4')
    assert.equal(result.stopReason, 'completed')
    assert.equal(result.ttftMs, null)
    assert.equal(result.firstTokenAt, null)
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker stamps TTFT on a name-only tool_use with no parameter delta', async () => {
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    writeData(res, { type: 'message_start', message: { model: 'claude-haiku-4-5-20251001' } })
    writeData(res, {
      type: 'content_block_start',
      index: 0,
      content_block: { type: 'tool_use', id: 'toolu_1', name: 'Read', input: {} },
    })
    writeData(res, { type: 'content_block_stop', index: 0 })
    writeData(res, { type: 'message_delta', delta: { stop_reason: 'tool_use' }, usage: { output_tokens: 12 } })
    writeData(res, { type: 'message_stop' })
    res.end()
  })
  try {
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-haiku-4-5-20251001', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      onEvent: () => {},
    })
    assert.equal(result.ok, true)
    assert.equal(result.stopReason, 'tool_use')
    assert.ok(result.ttftMs != null && result.ttftMs >= 0)
    assert.ok(Number.isFinite(result.firstTokenAt) && result.firstTokenAt > 1_000_000_000_000)
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker stamps TTFT on a Responses function name, not response.created', async () => {
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    res.setHeader('trailer', 'x-terminal-state, x-model')
    writeData(res, { type: 'response.created', response: { id: 'resp_1', model: 'gpt-5.4' } })
    writeData(res, {
      type: 'response.output_item.added',
      item: { type: 'function_call', name: 'Read', arguments: '', call_id: 'c1' },
    })
    writeData(res, { type: 'response.completed', response: { id: 'resp_1', model: 'gpt-5.4' } })
    res.addTrailers({ 'x-terminal-state': 'verified', 'x-model': 'gpt-5.4' })
    res.end()
  })
  try {
    const result = await streamGoWorker({
      exec: fx.exec,
      envelope: { body: { model: 'gpt-5.4', input: [] }, stream: true },
      requestPath: '/internal/v1/codex/responses',
      onEvent: () => {},
    })
    assert.ok(result.ttftMs != null && result.ttftMs >= 0)
    assert.ok(Number.isFinite(result.firstTokenAt) && result.firstTokenAt > 1_000_000_000_000)
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker stamps firstTokenAt on the emitted tool name, not later args', async () => {
  const sawName = gate()
  let argsWrittenAt = null
  const fx = await fixture(async (req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    writeData(res, { type: 'message_start', message: { model: 'claude-haiku-4-5-20251001' } })
    writeData(res, {
      type: 'content_block_start',
      index: 0,
      content_block: { type: 'tool_use', id: 'toolu_1', name: 'Read', input: {} },
    })
    await sawName.ready
    argsWrittenAt = Date.now()
    writeData(res, {
      type: 'content_block_delta',
      index: 0,
      delta: { type: 'input_json_delta', partial_json: '{"path":"a"}' },
    })
    writeData(res, { type: 'message_delta', delta: { stop_reason: 'tool_use' } })
    writeData(res, { type: 'message_stop' })
    res.end()
  })
  try {
    let nameSeenAt = null
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-haiku-4-5-20251001', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      onEvent: (line) => {
        if (nameSeenAt == null && line.includes('"name":"Read"')) {
          nameSeenAt = Date.now()
          sawName.release()
        }
      },
    })
    assert.ok(result.ttftMs != null && result.ttftMs >= 0)
    assert.ok(Number.isFinite(result.firstTokenAt))
    assert.ok(result.firstTokenAt <= nameSeenAt)
    assert.ok(result.firstTokenAt <= argsWrittenAt)
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker stamps TTFT on text and thinking deltas', async () => {
  for (const delta of [
    { type: 'text_delta', text: 'hello' },
    { type: 'thinking_delta', thinking: 'hmm' },
  ]) {
    const fx = await fixture((req, res) => {
      res.setHeader('content-type', 'text/event-stream')
      writeData(res, { type: 'message_start', message: { model: 'claude-haiku-4-5-20251001' } })
      writeData(res, {
        type: 'content_block_start',
        index: 0,
        content_block: { type: delta.text != null ? 'text' : 'thinking', text: '', thinking: '' },
      })
      writeData(res, { type: 'content_block_delta', index: 0, delta })
      writeData(res, { type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 1 } })
      writeData(res, { type: 'message_stop' })
      res.end()
    })
    try {
      const result = await streamGoWorker({
        exec: fx.exec,
        body: { model: 'claude-haiku-4-5-20251001', stream: true, messages: [{ role: 'user', content: 'hi' }] },
        onEvent: () => {},
      })
      assert.equal(result.ok, true, delta.type)
      assert.ok(result.ttftMs != null && result.ttftMs >= 0, delta.type)
      assert.ok(Number.isFinite(result.firstTokenAt), delta.type)
    } finally {
      await fx.close()
    }
  }
})

unixTest('streamGoWorker stamps TTFT on omitted thinking progress before visible output', async (t) => {
  let now = 1_000
  t.mock.method(Date, 'now', () => now)
  const sawProgress = gate()
  const fx = await fixture(async (req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    writeData(res, { type: 'message_start', message: { model: 'claude-test' } })
    writeData(res, { type: 'content_block_start', index: 0, content_block: { type: 'thinking', thinking: '' } })
    writeData(res, {
      type: 'content_block_delta',
      index: 0,
      delta: { type: 'thinking_delta', thinking: '', estimated_tokens: 0 },
    })
    // Empty progress is intentionally held before commit. Advance the server
    // clock rather than waiting for that uncommitted frame downstream.
    now = 2_000
    writeData(res, {
      type: 'content_block_delta',
      index: 0,
      delta: { type: 'thinking_delta', thinking: '', estimated_tokens: 50 },
    })
    await sawProgress.ready
    writeData(res, { type: 'content_block_stop', index: 0 })
    writeData(res, { type: 'content_block_start', index: 1, content_block: { type: 'text', text: '' } })
    writeData(res, { type: 'content_block_delta', index: 1, delta: { type: 'text_delta', text: 'ok' } })
    writeData(res, { type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 52 } })
    writeData(res, { type: 'message_stop' })
    res.end()
  })
  try {
    const result = await streamGoWorker({
      exec: fx.exec,
      body: {
        model: 'claude-test',
        stream: true,
        thinking: { type: 'adaptive', display: 'omitted' },
        messages: [{ role: 'user', content: 'hi' }],
      },
      onEvent: (line) => {
        if (line.includes('"estimated_tokens":50')) {
          now = 5_000
          sawProgress.release()
        }
      },
    })
    assert.equal(result.ok, true)
    assert.equal(result.ttftMs, 1_000)
    assert.equal(result.firstTokenAt, 2_000)
    assert.equal(result.usage.output_tokens, 52)
  } finally {
    await fx.close()
    t.mock.restoreAll()
  }
})

unixTest('streamGoWorker does not stamp TTFT on no-op or invalid thinking progress', async () => {
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    writeData(res, { type: 'message_start', message: { model: 'claude-test' } })
    writeData(res, { type: 'content_block_start', index: 0, content_block: { type: 'thinking', thinking: '' } })
    for (const estimated_tokens of [undefined, null, 0, -1, '50', true, NaN, Infinity]) {
      writeData(res, {
        type: 'content_block_delta',
        index: 0,
        delta: { type: 'thinking_delta', thinking: '', estimated_tokens },
      })
    }
    writeData(res, { type: 'content_block_delta', index: 0, delta: { type: 'signature_delta', signature: 'fixture' } })
    writeData(res, { type: 'content_block_stop', index: 0 })
    writeData(res, { type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 0 } })
    writeData(res, { type: 'message_stop' })
    res.end()
  })
  try {
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-test', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      onEvent: () => {},
    })
    assert.equal(result.ok, true)
    assert.equal(result.ttftMs, null)
    assert.equal(result.firstTokenAt, null)
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker keeps observed firstTokenAt when the client cancels', async () => {
  const sawText = gate()
  const fx = await fixture(async (req, res) => {
    if (req.url === '/internal/v1/cancel') {
      res.setHeader('content-type', 'application/json')
      res.end('{"ok":true,"cancelled":true}')
      return
    }
    res.setHeader('content-type', 'text/event-stream')
    writeData(res, { type: 'message_start', message: {} })
    writeData(res, { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'hi' } })
    await sawText.ready
  })
  try {
    const controller = new AbortController()
    const pending = streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-test', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      signal: controller.signal,
      onEvent: (line) => {
        if (String(line).includes('text_delta')) sawText.release()
      },
    })
    await sawText.ready
    controller.abort()
    const result = await pending
    assert.equal(result.body.error.code, 'client_cancelled')
    assert.ok(result.ttftMs != null && result.ttftMs >= 0)
    assert.ok(Number.isFinite(result.firstTokenAt))
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker keeps observed firstTokenAt when a later error ends the hop', async () => {
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    writeData(res, { type: 'message_start', message: { model: 'claude-haiku-4-5-20251001' } })
    writeData(res, { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'hi' } })
    writeData(res, { type: 'error', error: { type: 'api_error', message: 'upstream failed' } })
    res.end()
  })
  try {
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-haiku-4-5-20251001', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      onEvent: () => {},
    })
    assert.equal(result.ok, false)
    assert.ok(result.ttftMs != null && result.ttftMs >= 0)
    assert.ok(Number.isFinite(result.firstTokenAt))
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker keeps rate-limit trailers after message_stop', async () => {
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    res.setHeader('trailer', 'x-terminal-state, x-rate-limit-headers')
    res.write('data: {"type":"message_start","message":{}}\n\n')
    res.write('data: {"type":"message_stop"}\n\n')
    res.addTrailers({
      'x-terminal-state': 'verified',
      'x-rate-limit-headers': JSON.stringify({
        'anthropic-ratelimit-unified-5h-utilization': '0.81',
        'set-cookie': 'nope',
      }),
    })
    res.end()
  })
  try {
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-sonnet-5', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      onEvent: () => {},
    })
    assert.equal(result.ok, true)
    assert.equal(result.terminalState, 'verified')
    assert.equal(result.headers['anthropic-ratelimit-unified-5h-utilization'], '0.81')
    assert.equal(result.headers['set-cookie'], undefined)
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker restores a streamed plan-limit error to 429 with a parsed reset', async () => {
  // The CLI hop reports the failure as an SSE error after sending HTTP 200.
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    res.write('event: message_start\ndata: {"type":"message_start","message":{"content":[]}}\n\n')
    res.write(
      'event: error\ndata: {"type":"error","error":{"type":"api_error","message":"provider error: You\'ve hit your limit · resets 11am (America/New_York)"}}\n\n',
    )
    res.end()
  })
  try {
    const lines = []
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-haiku-4-5', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      onEvent: (line) => lines.push(line),
    })
    assert.equal(result.ok, false)
    assert.equal(result.committed, false)
    assert.equal(result.status, 429)
    assert.equal(result.terminalState, 'rejected')
    assert.equal(result.streamError, true)
    assert.equal(result.headers['anthropic-ratelimit-unified-5h-status'], 'rejected')
    assert.ok(Number(result.headers['anthropic-ratelimit-unified-5h-reset']) * 1000 > Date.now())
    assert.equal(lines.length, 0)
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker restores a streamed overloaded_error to 529', async () => {
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    res.write('event: error\ndata: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}\n\n')
    res.end()
  })
  try {
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-haiku-4-5', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      onEvent: () => {},
    })
    assert.equal(result.status, 529)
    assert.equal(result.terminalState, 'rejected')
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker accepts an empty message_stop terminal', async () => {
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    res.write('data: {"type":"message_start","message":{"content":[]}}\n\n')
    res.write('data: {"type":"message_stop"}\n\n')
    res.end()
  })
  try {
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-haiku-4-5', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      onEvent: () => {},
    })
    assert.equal(result.ok, true)
    assert.equal(result.terminalState, 'verified')
    assert.equal(result.sawMessageStop, true)
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker does not turn a generic stream error into HTTP 502', async () => {
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    res.write('event: error\ndata: {"type":"error","error":{"type":"api_error","message":"provider error"}}\n\n')
    res.end()
  })
  try {
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-haiku-4-5', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      onEvent: () => {},
    })
    assert.equal(result.status, 200)
    assert.equal(result.body.error.code, 'empty_response')
    assert.equal(result.terminalState, 'incomplete')
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker preserves organization permission denial before downstream commit', async () => {
  const message =
    'provider error: provider error: Your organization does not have access to Claude. Please login again or contact your administrator.'
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    res.setHeader('trailer', 'x-terminal-state')
    res.write(`event: error\ndata: ${JSON.stringify({ type: 'error', error: { type: 'api_error', message } })}\n\n`)
    res.addTrailers({ 'x-terminal-state': 'incomplete' })
    res.end()
  })
  try {
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-haiku-4-5', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      onCommit: () => assert.fail('permission denial must not commit the downstream'),
      onEvent: () => {},
    })
    assert.equal(result.status, 403)
    assert.equal(result.body.error.message, message)
    assert.equal(result.terminalState, 'rejected')
    assert.equal(result.committed, false)
  } finally {
    await fx.close()
  }
})

unixTest('callGoWorker restores organization permission denial from a kernel provider error', async () => {
  const message =
    'provider error: Your organization does not have access to Claude. Please login again or contact your administrator.'
  const fx = await fixture((req, res) => {
    res.statusCode = 502
    res.setHeader('content-type', 'application/json')
    res.end(JSON.stringify({ type: 'error', error: { type: 'worker_error', code: 'provider_error', message } }))
  })
  try {
    const result = await callGoWorker({
      exec: fx.exec,
      body: { model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hi' }] },
    })
    assert.equal(result.status, 403)
    assert.equal(result.body.error.message, message)
    assert.equal(result.terminalState, 'rejected')
  } finally {
    await fx.close()
  }
})

unixTest('callGoWorker restores a kernel 502 provider_error plan limit to 429', async () => {
  const fx = await fixture((req, res) => {
    res.statusCode = 502
    res.setHeader('content-type', 'application/json')
    res.end(
      JSON.stringify({
        type: 'error',
        error: { type: 'worker_error', code: 'provider_error', message: "provider error: You've hit your limit" },
      }),
    )
  })
  try {
    const result = await callGoWorker({
      exec: fx.exec,
      body: { model: 'claude-haiku-4-5', messages: [{ role: 'user', content: 'hi' }] },
    })
    assert.equal(result.status, 429)
    assert.equal(result.headers['anthropic-ratelimit-unified-5h-status'], 'rejected')
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker scrapes usage from SSE when trailers are missing', async () => {
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    res.write(
      'data: {"type":"message_start","message":{"model":"claude-sonnet-5","usage":{"input_tokens":80,"cache_read_input_tokens":20}}}\n\n',
    )
    res.write('data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":"ok"}}\n\n')

    res.write('data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":6}}\n\n')
    res.write('data: {"type":"message_stop"}\n\n')
    res.end()
  })
  try {
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-sonnet-5', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      onEvent: () => {},
    })
    assert.equal(result.usage.input_tokens, 80)
    assert.equal(result.usage.output_tokens, 6)
    assert.equal(result.usage.cache_read_input_tokens, 20)
    assert.equal(result.model, 'claude-sonnet-5')
    assert.equal(result.stopReason, 'end_turn')
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker merges SSE cache details into a totals-only usage trailer', async () => {
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    res.setHeader('trailer', 'x-terminal-state, x-usage')
    res.write('data: {"type":"response.created","response":{"id":"resp_1","model":"gpt-5.4"}}\n\n')
    res.write('data: {"type":"response.output_text.delta","delta":"hi"}\n\n')
    res.write(
      'data: {"type":"response.completed","response":{"id":"resp_1","model":"gpt-5.4","usage":{"input_tokens":120,"output_tokens":9,"total_tokens":129,"input_tokens_details":{"cached_tokens":8}}}}\n\n',
    )
    res.addTrailers({
      'x-terminal-state': 'verified',
      'x-usage': JSON.stringify({ input_tokens: 120, output_tokens: 9 }),
    })
    res.end()
  })
  try {
    const result = await streamGoWorker({
      exec: fx.exec,
      envelope: { body: { model: 'gpt-5.4', input: [] }, stream: true },
      requestPath: '/internal/v1/codex/responses',
      onEvent: () => {},
    })
    assert.equal(result.usage.input_tokens, 120)
    assert.equal(result.usage.output_tokens, 9)
    assert.equal(result.usage.input_tokens_details.cached_tokens, 8)
    assert.equal(extractOpenaiUsage(result.usage).cached_tokens, 8)
  } finally {
    await fx.close()
  }
})

test('terminal metadata and empty blocks are not downstream commits', () => {
  assert.equal(isDownstreamCommitEvent({ type: 'message_start', message: {} }), false)
  assert.equal(isDownstreamCommitEvent({ type: 'error', error: { message: 'Connection error' } }), false)
  assert.equal(isDownstreamCommitEvent({ type: 'message_stop' }), false)
  assert.equal(isDownstreamCommitEvent({ type: 'message_delta', delta: { stop_reason: 'end_turn' } }), false)
  assert.equal(isDownstreamCommitEvent({ type: 'message_delta', delta: {} }), false)
  assert.equal(
    isDownstreamCommitEvent({ type: 'content_block_start', content_block: { type: 'text', text: '' } }),
    false,
  )
  assert.equal(
    isDownstreamCommitEvent({ type: 'content_block_start', content_block: { type: 'thinking', thinking: '' } }),
    false,
  )
  assert.equal(
    isDownstreamCommitEvent({ type: 'content_block_delta', delta: { type: 'thinking_delta', estimated_tokens: 1 } }),
    true,
  )
  assert.equal(
    isDownstreamCommitEvent({ type: 'content_block_start', content_block: { type: 'redacted_thinking', data: '' } }),
    false,
  )
  assert.equal(
    isDownstreamCommitEvent({ type: 'content_block_start', content_block: { type: 'redacted_thinking', data: 'x' } }),
    true,
  )
  assert.equal(
    isDownstreamCommitEvent({ type: 'content_block_delta', delta: { type: 'text_delta', text: 'hi' } }),
    true,
  )
  assert.equal(
    isDownstreamCommitEvent({
      type: 'content_block_start',
      content_block: { type: 'server_tool_use', id: 'srvtoolu_1', name: 'web_search' },
    }),
    true,
  )
})

unixTest('streamGoWorker assembles text+stop_reason even without message_stop', async () => {
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    res.write('data: {"type":"message_start","message":{"type":"message","role":"assistant","content":[]}}\n\n')
    res.write('data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n')
    res.write('data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}\n\n')
    res.write('data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}\n\n')
    res.end()
  })
  try {
    const lines = []
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-sonnet-5', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      onEvent: (line) => lines.push(line),
    })
    assert.equal(result.ok, true)
    assert.equal(result.committed, true)
    assert.equal(result.terminalState, 'verified')
    assert.equal(result.stopReason, 'end_turn')
    assert.equal(result.body.content[0].text, 'hello')
    assert.ok(lines.some((line) => line.includes('text_delta')))
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker does not commit or forward a Connection error after message_start', async () => {
  const fx = await fixture((req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    res.write('data: {"type":"message_start","message":{}}\n\n')
    res.write(
      'data: {"type":"error","error":{"type":"api_error","message":"provider error: provider error: Connection error."}}\n\n',
    )
    res.end()
  })
  try {
    const lines = []
    const result = await streamGoWorker({
      exec: fx.exec,
      body: { model: 'claude-haiku-4-5', stream: true, messages: [{ role: 'user', content: 'hi' }] },
      onEvent: (line) => lines.push(line),
    })
    assert.equal(result.committed, false)
    assert.equal(result.ok, false)
    assert.match(String(result.body?.error?.message || ''), /Connection error/)
    assert.equal(lines.length, 0)
  } finally {
    await fx.close()
  }
})

test('usageFromSseEvent reads Anthropic message_start and message_delta', () => {
  assert.deepEqual(
    usageFromSseEvent({ type: 'message_start', message: { usage: { input_tokens: 80, cache_read_input_tokens: 20 } } }),
    { input_tokens: 80, cache_read_input_tokens: 20 },
  )
  assert.deepEqual(usageFromSseEvent({ type: 'message_delta', usage: { output_tokens: 6 } }), { output_tokens: 6 })
  assert.equal(usageFromSseEvent({ type: 'content_block_delta' }), null)
})

test('usageFromSseEvent reads OpenAI Responses nested usage', () => {
  assert.deepEqual(
    usageFromSseEvent({
      type: 'response.completed',
      response: { usage: { input_tokens: 41, output_tokens: 12, input_tokens_details: { cached_tokens: 8 } } },
    }),
    { input_tokens: 41, output_tokens: 12, input_tokens_details: { cached_tokens: 8 } },
  )
})

test('workerHealth fails closed when socket is absent', async () => {
  const result = await workerHealth(
    {
      homeDir: '/tmp/not-present/cli-home',
      vm: { runtime: { worker_socket: '/tmp/not-present/worker.sock' } },
    },
    { timeoutMs: 20 },
  )
  assert.equal(result.ok, false)
})

for (const call of [callGoWorker, streamGoWorker]) {
  unixTest(`${call.name} maps plain-text kernel 413 without losing structured errors`, async () => {
    for (const structured of [false, true]) {
      const upstream = {
        error: { type: 'invalid_request_error', code: 'context_length_exceeded', message: 'specific limit' },
      }
      const fx = await fixture((req, res) => {
        req.resume()
        res.writeHead(413, { 'content-type': structured ? 'application/json' : 'text/plain' })
        res.end(structured ? JSON.stringify(upstream) : 'Failed to buffer the request body: length limit exceeded')
      })
      try {
        const result = await call({
          exec: fx.exec,
          envelope: { body: { input: 'hi' } },
          requestPath: '/internal/v1/codex/responses',
        })
        assert.equal(result.status, 413)
        assert.equal(result.ok, false)
        assert.equal(result.transportError, false)
        if (structured) assert.deepEqual(result.body, upstream)
        else {
          assert.equal(result.body.error.code, 'body_too_large')
          assert.equal(result.body.error.type, 'invalid_request_error')
          assert.equal(result.body.error.details.retryable, false)
        }
      } finally {
        await fx.close()
      }
    }
  })

  unixTest(`${call.name} limits the exact UTF-8 envelope including request_id`, async () => {
    let requests = 0
    const envelope = { body: { input: '你好' }, headers: { 'session-id': 'example' } }
    const bytes = Buffer.byteLength(JSON.stringify({ ...envelope, request_id: 'x'.repeat(36) }))
    const fx = await fixture(async (req, res) => {
      requests++
      const chunks = []
      for await (const chunk of req) chunks.push(chunk)
      assert.equal(Buffer.concat(chunks).length, bytes)
      res.writeHead(400, { 'content-type': 'application/json' })
      res.end(JSON.stringify({ error: { code: 'fixture_reached' } }))
    })
    try {
      const oversized = await call({
        exec: fx.exec,
        envelope,
        maxRequestBytes: bytes - 1,
        requestPath: '/internal/v1/codex/responses',
      })
      assert.equal(oversized.status, 413)
      assert.equal(oversized.body.error.code, 'body_too_large')
      assert.equal(oversized.body.error.details.retryable, false)
      assert.equal(oversized.transportError, false)
      assert.equal(requests, 0)
      const exact = await call({
        exec: fx.exec,
        envelope,
        maxRequestBytes: bytes,
        requestPath: '/internal/v1/codex/responses',
      })
      assert.equal(exact.status, 400)
      assert.equal(exact.body.error.code, 'fixture_reached')
      assert.equal(requests, 1)
    } finally {
      await fx.close()
    }
  })
}

for (const mode of ['first-byte', 'idle']) {
  unixTest(`streamGoWorker enforces ${mode} timeout after kernel headers`, async () => {
    const fx = await fixture((req, res) => {
      req.resume()
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.flushHeaders()
      if (mode === 'idle') writeData(res, { type: 'response.output_text.delta', delta: 'hello' })
    })
    const controller = new AbortController()
    const safety = setTimeout(() => controller.abort(), 5000)
    try {
      const result = await streamGoWorker({
        exec: fx.exec,
        envelope: { body: { input: 'hi' } },
        requestPath: '/internal/v1/codex/responses',
        timeoutMs: mode === 'first-byte' ? 20 : 4000,
        idleTimeoutMs: 20,
        signal: controller.signal,
      })
      assert.equal(result.body.error.code, 'worker_timeout')
      assert.match(result.body.error.message, new RegExp(mode))
      assert.equal(result.committed, mode === 'idle')
    } finally {
      clearTimeout(safety)
      controller.abort()
      await fx.close()
    }
  })
}

unixTest('Codex clients enforce the panel limit on their serialized envelope', async () => {
  let requests = 0
  const fx = await fixture((req, res) => {
    requests++
    req.resume()
    res.writeHead(400).end('{}')
  })
  try {
    fx.exec.vm.runtime.codex_kernel_socket = fx.exec.vm.runtime.worker_socket
    const envelope = { body: { input: 'x'.repeat(8 * 1024 * 1024) } }
    for (const call of [callCodexKernel, streamCodexKernel]) {
      const result = await call({ exec: fx.exec, envelope, routing: { failover: { max_request_mib: 8 } } })
      assert.equal(result.status, 413)
      assert.equal(result.body.error.code, 'body_too_large')
      assert.equal(result.transportError, false)
    }
    assert.equal(requests, 0)
  } finally {
    await fx.close()
  }
})

unixTest('redaction 413 stops failover before any worker dispatch for call and stream clients', async (t) => {
  let requests = 0
  const fx = await fixture((req, res) => {
    requests++
    req.resume()
    res.writeHead(500).end('{}')
  })
  t.after(async () => {
    publishRedactionForTests(null)
    await fx.close()
  })
  fx.exec.vm.runtime.codex_kernel_socket = fx.exec.vm.runtime.worker_socket
  const policy = normalizeRedaction({ enabled: true, secrets: true, personal: false })
  let masks = 0
  publishRedactionForTests({
    enabled: true,
    ready: true,
    policy,
    client: {
      async mask({ maxBodyBytes }) {
        masks++
        assert.equal(maxBodyBytes, 64 * 1024 * 1024)
        throw Object.assign(new Error('redaction body exceeds the configured request body limit'), {
          code: 'redaction_body_too_large',
          status: 413,
          details: { retryable: false },
        })
      },
    },
  })
  for (const call of [callGoWorker, streamGoWorker, callCodexKernel, streamCodexKernel]) {
    const body =
      call === callCodexKernel || call === streamCodexKernel
        ? { input: 'fixture' }
        : { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'fixture' }] }
    let selections = 0
    const scheduler = {
      async selectAndReserve() {
        selections++
        assert.equal(selections, 1, 'a local size error must not select another account')
        return { ok: true, accountId: 'fixture', vmId: 'vm-fixture', release() {} }
      },
      markCooldown() {
        assert.fail('a local size error must not cool down an account')
      },
    }
    const runner = new FailoverRunner({
      scheduler,
      schedulerRuntime: createFailoverMockSchedulerRuntime({ scheduler }),
    })
    const result = await runner.run({
      requestId: `redaction-size-${call.name}`,
      model: 'fixture-model',
      canonicalBody: body,
      callAttempt: () =>
        call({
          exec: fx.exec,
          envelope: { body },
          routing: { redaction: policy, failover: { max_request_mib: 64 } },
          redactionPrincipal: 'fixture-principal',
        }),
    })
    assert.equal(result.status, 413, call.name)
    assert.equal(result.body.error.code, 'redaction_body_too_large')
    assert.equal(result.body.error.type, 'invalid_request_error')
    assert.equal(result.body.error.details.retryable, false)
    assert.equal(result.transportError, false)
    assert.equal(result.attemptCount, 0)
    assert.equal(selections, 1)
  }
  assert.equal(masks, 4)
  assert.equal(requests, 0)
})

unixTest('redaction 409 from the real helper client is terminal and actionable on every client (#2673)', async (t) => {
  let requests = 0
  const fx = await fixture((req, res) => {
    requests++
    req.resume()
    res.writeHead(500).end('{}')
  })
  // 生产形状：helper 对 409 回的是 http.Error 的纯文本，不是 JSON 信封，由真实的 createRedactionClient 解析。
  let helperText = 'redaction_signed_history_requires_reset'
  const helperDir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-redact-409-'))
  const sock = path.join(helperDir, 'helper.sock')
  const helper = http.createServer((req, res) => {
    req.resume()
    res.writeHead(409, { 'content-type': 'text/plain; charset=utf-8' }).end(`${helperText}\n`)
  })
  await new Promise((resolve) => helper.listen(sock, resolve))
  t.after(async () => {
    publishRedactionForTests(null)
    helper.closeAllConnections?.()
    await new Promise((resolve) => helper.close(resolve))
    fs.rmSync(helperDir, { recursive: true, force: true })
    await fx.close()
  })
  fx.exec.vm.runtime.codex_kernel_socket = fx.exec.vm.runtime.worker_socket
  const policy = normalizeRedaction({ enabled: true, secrets: true, personal: false })
  publishRedactionForTests({
    enabled: true,
    ready: true,
    policy,
    client: createRedactionClient({ socketPath: sock, capability: 'cap' }),
  })
  const run = async (call) => {
    const body =
      call === callCodexKernel || call === streamCodexKernel
        ? { input: 'fixture' }
        : { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'fixture' }] }
    let selections = 0
    const scheduler = {
      async selectAndReserve() {
        selections++
        assert.equal(selections, 1, 'a local redaction conflict must not select another account')
        return { ok: true, accountId: 'fixture', vmId: 'vm-fixture', release() {} }
      },
      markCooldown() {
        assert.fail('a local redaction conflict must not cool down an account')
      },
    }
    const runner = new FailoverRunner({
      scheduler,
      schedulerRuntime: createFailoverMockSchedulerRuntime({ scheduler }),
    })
    const result = await runner.run({
      requestId: `redaction-409-${call.name}`,
      model: 'fixture-model',
      canonicalBody: body,
      callAttempt: () =>
        call({
          exec: fx.exec,
          envelope: { body },
          routing: { redaction: policy, failover: { max_request_mib: 64 } },
          redactionPrincipal: 'fixture-principal',
        }),
    })
    return { result, selections }
  }

  for (const call of [callGoWorker, streamGoWorker, callCodexKernel, streamCodexKernel]) {
    const { result, selections } = await run(call)
    assert.equal(result.status, 409, call.name)
    assert.equal(result.body.error.code, 'redaction_signed_history_requires_reset', call.name)
    assert.equal(result.body.error.details.retryable, false, call.name)
    assert.match(result.body.error.message, /signed thinking/i, call.name)
    assert.match(result.body.error.message, /new conversation/i, call.name)
    assert.notEqual(result.body.error.message, result.body.error.code, call.name)
    assert.equal(result.transportError, false, call.name)
    assert.equal(result.attemptCount, 0, call.name)
    assert.equal(selections, 1, call.name)
    // 非 strict 透传时对外信封仍带着终态标记（errors.mjs 据此给 x-should-retry: false）。
    assert.equal(mapUpstreamError(result.status, result.body).body.error.details.retryable, false, call.name)
  }

  // 同样是 409 的 continuation 不符：终态标记照给，文案保持 helper 原样（只有签名历史有专门提示）。
  helperText = 'redaction_context_mismatch'
  const { result: mismatch } = await run(callGoWorker)
  assert.equal(mismatch.status, 409)
  assert.equal(mismatch.body.error.code, 'redaction_context_mismatch')
  assert.equal(mismatch.body.error.details.retryable, false)
  assert.equal(mismatch.body.error.message, 'redaction_context_mismatch')
  assert.equal(requests, 0)
})

unixTest('invalid Messages are rejected before either kernel accepts a turn', async (t) => {
  let requests = 0
  const fx = await fixture((req, res) => {
    requests++
    req.resume()
    res.writeHead(500).end('{}')
  })
  t.after(() => fx.close())
  for (const runtime_variant of ['cli-node', 'crag-v2']) {
    const isCrag = runtime_variant === 'crag-v2'
    const exec = {
      ...fx.exec,
      workerStatus: { runtime_variant, capabilities: isCrag ? ['generation_controls_v3'] : [] },
    }
    for (const send of [callGoWorker, streamGoWorker]) {
      for (const prebuilt of [false, true]) {
        for (const fields of [
          { messages: [] },
          { messages: [{ role: 'user', content: ' \n\t' }] },
          { messages: [{ role: 'user', content: 42 }] },
          { messages: [{ role: 'user', content: [{ type: 'tool_result', content: 'result' }] }] },
          {
            messages: [
              { role: 'assistant', content: [{ type: 'tool_use', id: 'call_bad', name: 'sample', input: [] }] },
            ],
          },
          { tools: [{ type: 'function', name: 'sample', parameters: { type: 'object' } }] },
          { tools: [{ name: 'sample', input_schema: { type: 'string' } }] },
          {
            tools: [
              { name: 'sample', input_schema: { type: 'object', oneOf: [{ required: ['a'] }, { required: ['b'] }] } },
            ],
          },
          { max_tokens: 3.5 },
          ...(isCrag ? [{ tools: [{ type: 'web_search_20250305', name: 'web_search' }] }] : []),
        ]) {
          const body = { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }], ...fields }
          const result = await send({ exec, ...(prebuilt ? { envelope: { body } } : { body }) })
          assert.equal(result.status, 400)
          assert.equal(result.body.error.code, 'invalid_kernel_request')
          assert.equal(result.transportError, false)
          assert.equal(result.upstreamExecutions, 0)
          assert.equal(result.committed, false)
          const policy = classifyUpstreamResult(result)
          assert.equal(policy.scope, 'request')
          assert.equal(policy.action, 'stop')
        }
      }
    }
  }
  assert.equal(requests, 0)
})

unixTest('kernel preparation isolates controls without rewriting tool continuation history', async (t) => {
  const history = [
    { role: 'user', content: [{ type: 'text', text: 'read the file' }] },
    {
      role: 'assistant',
      content: [
        { type: 'thinking', thinking: 'plan', signature: 'signed-history-12345678901234567890' },
        { type: 'tool_use', id: 'tool_history_1', name: 'Read', input: { path: '/synthetic/file' } },
      ],
    },
    {
      role: 'user',
      content: [
        { type: 'tool_result', tool_use_id: 'tool_history_1', content: 'file content' },
        { type: 'text', text: 'continue' },
      ],
    },
  ]
  const fx = await fixture(async (req, res) => {
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    const sent = JSON.parse(Buffer.concat(chunks))
    assert.deepEqual(sent.body.messages, history)
    for (const key of ['request_context', 'gateway_policy', 'kin_outbound_shape', 'request_id', 'delivery_mode']) {
      assert.equal(Object.hasOwn(sent.body, key), false)
    }
    assert.deepEqual(sent.body.safeguards, { synthetic_extension: true })
    if (sent.body.crag_prompt) {
      assert.deepEqual(sent.body.crag_options, { effort: 'high' })
      assert.equal(sent.body.auto_compact_window, undefined)
      assert.equal(Object.hasOwn(sent.body, 'diagnostics'), false)
    } else {
      assert.equal(sent.body.crag_model, undefined)
      assert.equal(sent.body.crag_options, undefined)
      assert.equal(sent.body.auto_compact_window, 200000)
      assert.deepEqual(sent.body.diagnostics, { previous_message_id: null })
    }
    res.writeHead(409, { 'content-type': 'application/json' })
    res.end(
      JSON.stringify({ type: 'error', error: { type: 'invalid_request_error', message: 'tool_result replayed' } }),
    )
  })
  t.after(() => fx.close())
  for (const runtime_variant of ['cli-node', 'crag-v2']) {
    const exec = { ...fx.exec, workerStatus: { runtime_variant, capabilities: ['prompt_append', 'model_directive'] } }
    for (const prebuilt of [false, true]) {
      const body = {
        model: 'claude-sonnet-5',
        max_tokens: 128,
        messages: structuredClone(history),
        request_context: { purpose: 'untrusted' },
        gateway_policy: {},
        kin_outbound_shape: 'lean',
        request_id: 'untrusted',
        delivery_mode: 'untrusted',
        crag_prompt: { mode: 'append', text: 'caller instruction' },
        crag_options: { transport: 'print', effort: 'high' },
        auto_compact_window: 200000,
        diagnostics: { previous_message_id: null },
        safeguards: { synthetic_extension: true },
      }
      const result = await callGoWorker({ exec, cliHop: true, ...(prebuilt ? { envelope: { body } } : { body }) })
      assert.equal(result.status, 409)
      assert.equal(result.transportError, false)
    }
  }
})

test('workerEnvelope falls back to body.crag_options.cache_ttl before routing default', async () => {
  const exec = {
    vmId: 'vm-crag',
    vm: { id: 'vm-crag', dataplane: 'crag', crag_kernel_version: 'v2' },
    workerStatus: {
      runtime_variant: 'crag-v2',
      capabilities: ['generation_controls_v3', 'linux_tui_native_queue'],
    },
  }
  const routing = { compatibility: { cache_ttl: '1h' } }
  const baseBody = {
    model: 'claude-opus-4-6',
    max_tokens: 128,
    messages: [{ role: 'user', content: 'hi' }],
  }

  const fromOptions = await workerEnvelope({
    exec,
    cliHop: true,
    cragPrint: true,
    routing,
    cacheTtl: null,
    body: { ...baseBody, crag_options: { cache_ttl: '5m' } },
  })
  assert.equal(fromOptions.envelope.cache_ttl, '5m')
  assert.equal(fromOptions.envelope.body.cache_ttl, undefined)
  assert.equal(fromOptions.envelope.body.crag_options?.cache_ttl, '5m')

  const fromBody = await workerEnvelope({
    exec,
    cliHop: true,
    cragPrint: true,
    routing,
    cacheTtl: null,
    body: { ...baseBody, cache_ttl: '5m', crag_options: { cache_ttl: '1h' } },
  })
  assert.equal(fromBody.envelope.cache_ttl, '5m')

  const fromRouting = await workerEnvelope({
    exec,
    cliHop: true,
    cragPrint: true,
    routing,
    cacheTtl: null,
    body: baseBody,
  })
  assert.equal(fromRouting.envelope.cache_ttl, '1h')
})

unixTest('streamGoWorker preserves refusal details when an empty response becomes an error', async () => {
  const details = {
    type: 'refusal',
    category: 'reasoning_extraction',
    explanation: 'Synthetic provider refusal explanation.',
  }
  const fx = await fixture((_req, res) => {
    res.setHeader('content-type', 'text/event-stream')
    writeData(res, { type: 'message_start', message: { type: 'message', role: 'assistant', content: [] } })
    writeData(res, { type: 'message_delta', delta: { stop_reason: 'refusal', stop_details: details } })
    writeData(res, { type: 'message_stop' })
    writeData(res, {
      type: 'error',
      error: { type: 'api_error', message: 'native request completed without response content' },
    })
    res.end()
  })
  try {
    const lines = []
    const result = await streamGoWorker({
      exec: fx.exec,
      body: {
        model: 'claude-sonnet-5',
        stream: true,
        messages: [{ role: 'user', content: 'synthetic classifier input' }],
      },
      onEvent: (line) => lines.push(line),
    })
    assert.equal(result.ok, false)
    assert.equal(result.committed, false)
    assert.equal(result.stopReason, 'refusal')
    assert.deepEqual(result.stopDetails, details)
    assert.equal(result.body.error.code, 'empty_response')
    assert.deepEqual(lines, [])
  } finally {
    await fx.close()
  }
})

unixTest('streamGoWorker and callGoWorker do not post cancel after terminal message delivery', async () => {
  const cancels = []
  const fx = await fixture(async (req, res) => {
    const chunks = []
    for await (const chunk of req) chunks.push(chunk)
    const payload = JSON.parse(Buffer.concat(chunks).toString('utf8'))
    if (req.url === '/internal/v1/cancel') {
      cancels.push(payload.request_id)
      res.setHeader('content-type', 'application/json')
      res.end('{"ok":true,"cancelled":true}')
      return
    }
    if (payload.stream === false) {
      res.setHeader('content-type', 'application/json')
      res.end(
        JSON.stringify({
          id: 'msg_json_tool',
          type: 'message',
          role: 'assistant',
          model: 'claude-sonnet-5',
          content: [{ type: 'tool_use', id: 'toolu_json', name: 'lookup', input: { k: 'v' } }],
          stop_reason: 'tool_use',
          stop_sequence: null,
          usage: { input_tokens: 5, output_tokens: 3 },
        }),
      )
      return
    }
    res.setHeader('content-type', 'text/event-stream')
    if (payload.gateway_policy?.native_handoff_v1) {
      res.write(
        `event: kin_provider_result\ndata: ${JSON.stringify({
          type: 'kin_provider_result',
          schema_version: 2,
          run_id: 'run-1',
          turn_id: 1,
          attempt_id: 1,
          message_id: 'msg_native_tool',
          model: 'claude-sonnet-5',
          http_status: 200,
          provider_complete: true,
          usage_complete: true,
          handoff_complete: true,
          response_valid: true,
          stop_reason: 'tool_use',
          stop_sequence: null,
          usage: { input_tokens: 5, output_tokens: 3 },
        })}\n\n`,
      )
      writeData(res, {
        type: 'message_start',
        message: { id: 'msg_native_tool', type: 'message', role: 'assistant', model: 'claude-sonnet-5', content: [] },
      })
      writeData(res, {
        type: 'content_block_start',
        index: 0,
        content_block: { type: 'tool_use', id: 'toolu_native', name: 'lookup', input: {} },
      })
      writeData(res, {
        type: 'content_block_delta',
        index: 0,
        delta: { type: 'input_json_delta', partial_json: '{"k":"v"}' },
      })
      writeData(res, { type: 'content_block_stop', index: 0 })
      writeData(res, {
        type: 'message_delta',
        delta: { stop_reason: 'tool_use', stop_sequence: null },
        usage: { output_tokens: 3 },
      })
      writeData(res, { type: 'message_stop' })
      res.end()
      return
    }
    writeData(res, {
      type: 'message_start',
      message: { id: 'msg_sse_tool', type: 'message', role: 'assistant', model: 'claude-sonnet-5', content: [] },
    })
    writeData(res, {
      type: 'content_block_start',
      index: 0,
      content_block: { type: 'tool_use', id: 'toolu_sse', name: 'lookup', input: {} },
    })
    writeData(res, {
      type: 'content_block_delta',
      index: 0,
      delta: { type: 'input_json_delta', partial_json: '{"k":"v"}' },
    })
    writeData(res, { type: 'content_block_stop', index: 0 })
    writeData(res, {
      type: 'message_delta',
      delta: { stop_reason: 'tool_use', stop_sequence: null },
      usage: { output_tokens: 3 },
    })
    writeData(res, { type: 'message_stop' })
    res.end()
  })
  try {
    for (const nativeHandoff of [false, true]) {
      const controller = new AbortController()
      const exec = nativeHandoff
        ? {
            ...fx.exec,
            vm: {
              ...fx.exec.vm,
              runtime: {
                ...fx.exec.vm?.runtime,
                capabilities: ['native_handoff_v1', 'provider_result_v2'],
              },
            },
          }
        : fx.exec
      const result = await streamGoWorker({
        exec,
        managedCrag: nativeHandoff,
        body: { model: 'claude-sonnet-5', stream: true, messages: [{ role: 'user', content: 'use lookup' }] },
        signal: controller.signal,
        onEvent: (line) => {
          if (String(line).includes('"message_stop"')) controller.abort()
        },
      })
      assert.equal(result.ok, true)
      assert.equal(result.body.stop_reason, 'tool_use')
    }
    const jsonController = new AbortController()
    const jsonResult = await callGoWorker({
      exec: fx.exec,
      body: { model: 'claude-sonnet-5', stream: false, messages: [{ role: 'user', content: 'use lookup' }] },
      signal: jsonController.signal,
    })
    jsonController.abort()
    assert.equal(jsonResult.ok, true)
    assert.equal(jsonResult.body.stop_reason, 'tool_use')
    await new Promise((resolve) => setTimeout(resolve, 30))
    assert.deepEqual(cancels, [])
  } finally {
    await fx.close()
  }
})

unixTest(
  'callGoWorker and streamGoWorker return per-hop hopRequestId and pass gatewayRequestId only as internal header (#1845)',
  async (t) => {
    const seen = []
    const fx = await fixture(async (req, res) => {
      const chunks = []
      for await (const chunk of req) chunks.push(chunk)
      const envelope = JSON.parse(Buffer.concat(chunks).toString('utf8'))
      seen.push({
        gatewayHeader: req.headers['x-gateway-request-id'] || null,
        requestId: envelope.request_id,
        envelopeHeaders: envelope.headers || null,
        bodyKeys: Object.keys(envelope.body || {}),
      })
      if (seen.length === 3) {
        res.writeHead(409, { 'content-type': 'application/json' })
        res.end(
          JSON.stringify({
            type: 'error',
            error: {
              type: 'partial_provider_output_nonretryable',
              message: 'interrupted',
              details: { prior_reason: 'client_cancelled', retry_after_sec: 20 },
            },
          }),
        )
        return
      }
      if (envelope.stream) {
        res.writeHead(200, { 'content-type': 'text/event-stream' })
        writeData(res, {
          type: 'message_start',
          message: { id: 'msg_hop', type: 'message', role: 'assistant', model: 'claude-sonnet-5', content: [] },
        })
        writeData(res, { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } })
        writeData(res, { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'ok' } })
        writeData(res, { type: 'content_block_stop', index: 0 })
        writeData(res, { type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 1 } })
        writeData(res, { type: 'message_stop' })
        res.end()
        return
      }
      res.writeHead(200, { 'content-type': 'application/json', 'x-terminal-state': 'verified' })
      res.end(
        JSON.stringify({
          type: 'message',
          id: 'msg_hop_json',
          role: 'assistant',
          content: [{ type: 'text', text: 'ok' }],
          stop_reason: 'end_turn',
          usage: { input_tokens: 1, output_tokens: 1 },
        }),
      )
    })
    t.after(() => fx.close())

    const gatewayRequestId = 'gw-req-1845-test'
    const r1 = await callGoWorker({
      exec: fx.exec,
      body: { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }] },
      gatewayRequestId,
    })
    const r2 = await streamGoWorker({
      exec: fx.exec,
      envelope: {
        body: { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }] },
        headers: { 'x-gateway-request-id': 'forged-in-envelope', 'x-app': 'cli' },
        stream: true,
      },
      gatewayRequestId,
    })
    const r3 = await callGoWorker({
      exec: fx.exec,
      body: { model: 'claude-sonnet-5', messages: [{ role: 'user', content: 'hi' }] },
      gatewayRequestId,
    })

    assert.equal(r1.ok, true)
    assert.equal(r2.ok, true)
    assert.equal(r3.ok, false)
    assert.equal(r3.status, 409)
    assert.equal(seen.length, 3)

    const uuidRe = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i
    for (const [idx, res] of [r1, r2, r3].entries()) {
      assert.match(res.hopRequestId, uuidRe)
      assert.equal(res.hopRequestId, seen[idx].requestId)
      assert.equal(seen[idx].gatewayHeader, gatewayRequestId)
      assert.equal(seen[idx].bodyKeys.includes('gateway_request_id'), false)
      assert.equal(seen[idx].envelopeHeaders?.['x-gateway-request-id'], undefined)
    }
    assert.equal(new Set([r1.hopRequestId, r2.hopRequestId, r3.hopRequestId]).size, 3)
  },
)

test('V4: CRAG V4 happy-path and repaired retries never forward spoofed caller headers unless verified officialTraffic', async () => {
  const exec = {
    vmId: 'vm-v4',
    homeDir: '/tmp/vm-v4-nonexistent',
    vm: { id: 'vm-v4', dataplane: 'crag', crag_kernel_version: 'v2', claude: {} },
    workerStatus: {
      runtime_variant: 'crag-v2',
      capabilities: ['generation_controls_v3', 'headless_claude_bridge_v1', 'native_handoff_v1'],
    },
  }
  const spoofedHeaders = {
    'user-agent': 'claude-cli/9.9.9 (external, local-agent)',
    'x-app': 'cli-bg',
    'x-client-request-id': 'spoof-req-1',
    'x-claude-code-session-id': '11111111-1111-4111-8111-111111111111',
    'x-claude-code-request-class': 'subagent',
    'anthropic-beta': 'structured-outputs-2025-11-13,evil-beta-2026',
  }
  const baseBody = {
    model: 'claude-sonnet-5-5',
    max_tokens: 1024,
    messages: [{ role: 'user', content: 'hi' }],
  }

  // 1. Happy path (nativeOwnsHeaders === true) with officialTraffic=false -> envelope.headers is omitted completely
  const happySpoof = await workerEnvelope({
    body: baseBody,
    reqHeaders: spoofedHeaders,
    exec,
    routing: {},
    stream: true,
    cliHop: true,
    cragPrint: true,
    officialTraffic: false,
    officialPassthrough: false,
  })
  assert.equal(happySpoof.envelope.headers, undefined)

  // 2. Happy path when officialTraffic omitted -> fails closed (envelope.headers is undefined)
  const happyDefault = await workerEnvelope({
    body: baseBody,
    reqHeaders: spoofedHeaders,
    exec,
    routing: {},
    stream: true,
    cliHop: true,
    cragPrint: true,
  })
  assert.equal(happyDefault.envelope.headers, undefined)

  // 3. Repaired retry (nativeOwnsHeaders === false) with officialTraffic=false -> never leaks spoofed UA/x-app/x-claude-code-*/beta
  const repairedSpoof = prepareWorkerPayload({
    body: baseBody,
    reqHeaders: spoofedHeaders,
    exec,
    routing: {},
    cliHop: true,
    cragPrint: true,
    repaired: true,
    officialTraffic: false,
    officialPassthrough: false,
  })
  assert.notEqual(repairedSpoof.headers['user-agent'], spoofedHeaders['user-agent'])
  assert.notEqual(repairedSpoof.headers['x-app'], 'cli-bg')
  assert.equal(repairedSpoof.headers['x-client-request-id'], undefined)
  assert.equal(repairedSpoof.headers['x-claude-code-session-id'], undefined)
  assert.equal(repairedSpoof.headers['x-claude-code-request-class'], undefined)
  assert.doesNotMatch(String(repairedSpoof.headers['anthropic-beta'] || ''), /structured-outputs-2025-11-13|evil-beta/)

  // 4. Verified officialTraffic=true -> forwards allowlisted caller trace headers cleanly through workerEnvelope
  const verifiedOfficial = await workerEnvelope({
    body: baseBody,
    reqHeaders: {
      'user-agent': 'claude-cli/2.1.321 (external, cli-bg)',
      'x-app': 'cli-bg',
      'x-client-request-id': 'creq-ok',
      'x-claude-code-session-id': '11111111-1111-4111-8111-111111111111',
      authorization: 'Bearer secret',
    },
    exec,
    routing: {},
    stream: true,
    cliHop: true,
    cragPrint: true,
    officialTraffic: true,
    officialPassthrough: true,
  })
  assert.deepEqual(verifiedOfficial.envelope.headers, {
    'user-agent': 'claude-cli/2.1.321 (external, cli-bg)',
    'x-app': 'cli-bg',
    'x-client-request-id': 'creq-ok',
    'x-claude-code-session-id': '11111111-1111-4111-8111-111111111111',
  })

  // Slot-switched hop purifies x-claude-code-session-id, parent-session-id, prompt-id, and client-request-id
  const purifiedOfficial = await workerEnvelope({
    body: {
      model: 'claude-sonnet-5-5',
      max_tokens: 256,
      messages: [{ role: 'user', content: 'continue after failover' }],
    },
    reqHeaders: {
      'user-agent': 'claude-cli/2.1.321 (external, cli-bg)',
      'x-app': 'cli-bg',
      'x-client-request-id': 'creq-old-slot1',
      'x-claude-code-prompt-id': 'prompt-old-slot1',
      'x-claude-code-session-id': '11111111-1111-4111-8111-111111111111',
      'x-claude-code-parent-session-id': '22222222-2222-4222-8222-222222222222',
    },
    exec,
    routing: {},
    stream: true,
    cliHop: true,
    cragPrint: true,
    officialTraffic: true,
    officialPassthrough: true,
    outboundSessionId: '99999999-9999-4999-8999-999999999999',
    slotSwitched: true,
    sessionPurified: true,
  })
  assert.equal(purifiedOfficial.envelope.headers['x-claude-code-session-id'], '99999999-9999-4999-8999-999999999999')
  assert.notEqual(
    purifiedOfficial.envelope.headers['x-claude-code-parent-session-id'],
    '22222222-2222-4222-8222-222222222222',
  )
  assert.notEqual(purifiedOfficial.envelope.headers['x-claude-code-prompt-id'], 'prompt-old-slot1')
  assert.notEqual(purifiedOfficial.envelope.headers['x-client-request-id'], 'creq-old-slot1')
})

test('slot machine_profile isolates x-claude-code-session-id, respects strictPassthrough boundary, avoids M3 double-derive, and gates /internal/v1/slot/reset', async () => {
  const { deriveSlotMachineProfile, ensureVmSlotMachineProfile } = await import(
    '../../src/lib/identity/slot-machine-profile.mjs'
  )
  const { deriveAccountSlotSessionId } = await import('../../src/lib/identity/tool-id-mapping.mjs')
  const { resetSlotSessionState } = await import('../../src/lib/protocol/issued-tool-replay.mjs')
  const { notifyRustKernelSlotReset } = await import('../../src/lib/transport/rust-kernel-client.mjs')

  const vmA = {
    id: 'vm-slot-a',
    dataplane: 'crag',
    crag_kernel_version: 'v2',
    claude: { account_uuid: 'acct-a', email: 'a@example.com' },
  }
  const vmB = {
    id: 'vm-slot-b',
    dataplane: 'crag',
    crag_kernel_version: 'v2',
    claude: { account_uuid: 'acct-b', email: 'b@example.com' },
  }
  ensureVmSlotMachineProfile(vmA, { accountUuid: 'acct-a', email: 'a@example.com' })
  ensureVmSlotMachineProfile(vmB, { accountUuid: 'acct-b', email: 'b@example.com' })

  const callerSession = '11111111-1111-4111-8111-111111111111'
  const parentSession = '22222222-2222-4222-8222-222222222222'
  const reqHeaders = {
    'user-agent': 'claude-cli/2.1.321 (external, cli)',
    'x-app': 'cli',
    'x-client-request-id': 'creq-keep-under-strict',
    'x-claude-code-prompt-id': 'prompt-keep-under-strict',
    'x-claude-code-session-id': callerSession,
    'x-claude-code-parent-session-id': parentSession,
  }
  const baseBody = {
    model: 'claude-sonnet-5-5',
    max_tokens: 256,
    messages: [{ role: 'user', content: 'hello' }],
  }
  const makeExec = (vm) => ({
    vmId: vm.id,
    homeDir: `/tmp/${vm.id}-nonexistent`,
    vm,
    workerStatus: {
      runtime_variant: 'crag-v2',
      capabilities: ['generation_controls_v3', 'headless_claude_bridge_v1', 'slot_machine_profile_v1'],
    },
  })

  const envA1 = await workerEnvelope({
    body: baseBody,
    reqHeaders,
    exec: makeExec(vmA),
    routing: {},
    stream: true,
    cliHop: true,
    cragPrint: true,
    officialTraffic: true,
    officialPassthrough: false,
  })
  const envB1 = await workerEnvelope({
    body: baseBody,
    reqHeaders,
    exec: makeExec(vmB),
    routing: {},
    stream: true,
    cliHop: true,
    cragPrint: true,
    officialTraffic: true,
    officialPassthrough: false,
  })
  const sidA1 = envA1.envelope.headers['x-claude-code-session-id']
  const pidA1 = envA1.envelope.headers['x-claude-code-parent-session-id']
  const sidB1 = envB1.envelope.headers['x-claude-code-session-id']
  assert.notEqual(sidA1, callerSession)
  assert.notEqual(pidA1, parentSession)
  assert.notEqual(sidA1, sidB1)

  // strictPassthrough: true MUST bypass session derivation and purifyCragCallerHeaders completely
  const strictEnv = await workerEnvelope({
    body: baseBody,
    reqHeaders,
    exec: makeExec(vmA),
    routing: {},
    stream: true,
    cliHop: true,
    cragPrint: true,
    strictPassthrough: true,
    officialTraffic: true,
    officialPassthrough: true,
    slotSwitched: true,
    sessionPurified: true,
    outboundSessionId: '99999999-9999-4999-8999-999999999999',
  })
  assert.equal(strictEnv.envelope.headers['x-claude-code-session-id'], callerSession)
  assert.equal(strictEnv.envelope.headers['x-claude-code-parent-session-id'], parentSession)
  assert.equal(strictEnv.envelope.headers['x-claude-code-prompt-id'], 'prompt-keep-under-strict')
  assert.equal(strictEnv.envelope.headers['x-client-request-id'], 'creq-keep-under-strict')

  // resetSlotSessionState rotates derived session ID
  resetSlotSessionState({ sessionId: callerSession })
  const envA2 = await workerEnvelope({
    body: baseBody,
    reqHeaders,
    exec: makeExec(vmA),
    routing: {},
    stream: true,
    cliHop: true,
    cragPrint: true,
    officialTraffic: true,
    officialPassthrough: false,
  })
  assert.notEqual(envA2.envelope.headers['x-claude-code-session-id'], sidA1)

  // purifyCragCallerHeaders preserves sibling parent correlation across distinct outboundSessionId
  const p1 = purifyCragCallerHeaders(
    { 'x-claude-code-session-id': callerSession, 'x-claude-code-parent-session-id': parentSession },
    {
      outboundSessionId: 'aaaa1111-1111-4111-8111-111111111111',
      slotSwitched: true,
      accountId: 'acct-b',
      vmId: 'vm-b',
    },
  )
  const p2 = purifyCragCallerHeaders(
    { 'x-claude-code-session-id': callerSession, 'x-claude-code-parent-session-id': parentSession },
    {
      outboundSessionId: 'bbbb2222-2222-4222-8222-222222222222',
      slotSwitched: true,
      accountId: 'acct-b',
      vmId: 'vm-b',
    },
  )
  assert.equal(p1['x-claude-code-parent-session-id'], p2['x-claude-code-parent-session-id'])

  // M3: CLI hop derives x-claude-code-session-id ONCE so header === body metadata.user_id.session_id
  const profile = deriveSlotMachineProfile({
    accountUuid: 'acct-m3-single-derive-1',
    email: 'm3@example.com',
    osFamily: 'darwin',
    pepper: 'test-pepper-m3',
  })
  const vmM3 = {
    id: 'vm-m3-cli-hop',
    dataplane: 'wrap',
    claude: { account_uuid: 'acct-m3-single-derive-1' },
    machine_profile: profile,
  }
  const expectedD1 = deriveAccountSlotSessionId({
    sessionIdSeed: profile.session_id_seed,
    clientSessionId: callerSession,
    vmId: vmM3.id,
    slotEpoch: 0,
  })
  const preparedM3 = prepareWorkerPayload({
    body: {
      model: 'claude-sonnet-4-6',
      max_tokens: 128,
      metadata: {
        user_id: JSON.stringify({
          device_id: profile.device_id,
          account_uuid: 'acct-m3-single-derive-1',
          session_id: expectedD1,
        }),
      },
      messages: [{ role: 'user', content: 'hi' }],
    },
    reqHeaders: {
      'user-agent': 'claude-cli/2.1.321 (external, cli)',
      'x-app': 'cli',
      'x-claude-code-session-id': callerSession,
    },
    exec: { vmId: vmM3.id, homeDir: '/tmp/vm-m3-nonexistent', vm: vmM3 },
    identity: {
      deviceId: profile.device_id,
      machineId: profile.machine_id,
      callerSessionId: expectedD1,
      fingerprint: { locale: 'en_US.UTF-8' },
    },
    routing: {},
    cliHop: true,
    cragPrint: false,
    officialTraffic: true,
    slotEpoch: 0,
  })
  assert.equal(preparedM3.headers['x-claude-code-session-id'], expectedD1)
  assert.equal(JSON.parse(preparedM3.gated.metadata.user_id).session_id, expectedD1)

  // Capability gate on notifyRustKernelSlotReset (Unix socket only)
  if (process.platform !== 'win32') {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-slot-reset-cap-'))
    try {
      const sock = path.join(tmp, 'kernel.sock')
      const tok = path.join(tmp, 'internal.token')
      fs.writeFileSync(tok, 'reset-tok\n')
      let advertiseCap = false
      const resetBodies = []
      const srv = http.createServer(async (req, res) => {
        if (req.url === '/internal/health') {
          res.setHeader('content-type', 'application/json')
          res.end(
            JSON.stringify({
              ok: true,
              engine: 'rust',
              ready_slots: 1,
              capabilities: advertiseCap ? ['slot_machine_profile_v1'] : ['headless_claude_bridge_v1'],
            }),
          )
          return
        }
        if (req.url === '/internal/v1/slot/reset') {
          const chunks = []
          for await (const c of req) chunks.push(c)
          resetBodies.push(JSON.parse(Buffer.concat(chunks).toString('utf8')))
          res.setHeader('content-type', 'application/json')
          res.end(JSON.stringify({ ok: true }))
          return
        }
        res.statusCode = 404
        res.end()
      })
      await new Promise((resolve) => srv.listen(sock, resolve))
      try {
        const resetExec = {
          vmId: 'vm-reset-1',
          vm: { id: 'vm-reset-1', runtime: { kernel_socket: sock, worker_token_file: tok, worker_run_dir: tmp } },
        }
        const skipped = await notifyRustKernelSlotReset(resetExec, { sessionId: 'sess-1', wipeDisk: false })
        assert.equal(skipped.skipped, true)
        assert.equal(skipped.reason, 'capability_missing')
        advertiseCap = true
        const sent = await notifyRustKernelSlotReset(resetExec, { sessionId: 'sess-1', wipeDisk: false })
        assert.equal(sent.ok, true)
        assert.deepEqual(resetBodies, [{ session_id: 'sess-1', wipe_disk: false }])
      } finally {
        await new Promise((resolve) => srv.close(resolve))
      }
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true })
    }
  }
})

test('2.1.337 x-claude-1p-* headers forward on verified official CRAG hops, strip on third-party hops, and reject control-char keys', async () => {
  const callerReqHeaders = {
    authorization: 'Bearer secret',
    'user-agent': 'claude-cli/2.1.337 (external, cli)',
    'x-app': 'cli',
    'x-client-request-id': 'creq-1p-test',
    'x-claude-code-session-id': 'sess-1p-test',
    'x-claude-code-request-class': 'subagent',
    'x-claude-1p-request-class': 'main',
    'x-claude-1p-evil-key\r\n': 'injected',
    'x-claude-1p-evil-val': 'ok\r\ninjected',
  }
  const exec = {
    vmId: 'vm-1p-headers',
    homeDir: '/tmp/vm-1p-headers-nonexistent',
    vm: { id: 'vm-1p-headers', dataplane: 'crag', crag_kernel_version: 'v2', claude: {} },
    workerStatus: {
      runtime_variant: 'crag-v2',
      capabilities: ['generation_controls_v3', 'headless_claude_bridge_v1'],
    },
  }
  const baseBody = {
    model: 'claude-sonnet-5-5',
    max_tokens: 256,
    messages: [{ role: 'user', content: 'hello' }],
  }

  for (const strictPassthrough of [false, true]) {
    const { envelope } = await workerEnvelope({
      body: baseBody,
      reqHeaders: callerReqHeaders,
      exec,
      routing: {},
      stream: true,
      cliHop: true,
      cragPrint: true,
      strictPassthrough,
      officialTraffic: true,
    })
    assert.equal(envelope.headers['x-claude-1p-request-class'], 'main')
    assert.equal(envelope.headers['x-claude-code-request-class'], 'subagent')
    assert.equal('x-claude-1p-evil-key\r\n' in envelope.headers, false)
    assert.equal('x-claude-1p-evil-val' in envelope.headers, false)
    assert.equal('authorization' in envelope.headers, false)
  }

  // Non-official hops strip spoofed x-claude-1p-* on both nativeOwnsHeaders (cragPrint=true) and stripClientNonCcHeaders (cragPrint=false) paths
  for (const cragPrint of [true, false]) {
    const { envelope } = await workerEnvelope({
      body: baseBody,
      reqHeaders: callerReqHeaders,
      exec,
      routing: {},
      stream: true,
      cliHop: true,
      cragPrint,
      strictPassthrough: false,
      officialTraffic: false,
    })
    assert.equal(envelope.headers?.['x-claude-1p-request-class'], undefined)
    assert.equal(envelope.headers?.['x-claude-code-request-class'], undefined)
  }

  const extracted = extractCragCallerHeaders({
    authorization: 'Bearer secret',
    'user-agent': 'OpenCode/1.2.3',
    'x-claude-code-session-id': 'sess_3p',
    'x-claude-1p-request-class': 'main',
    'x-claude-1p-bad\nkey': 'nope',
  })
  assert.deepEqual(extracted, { 'x-claude-code-session-id': 'sess_3p', 'x-claude-1p-request-class': 'main' })

  // Non-verified hops WITH x-claude-code-parent-session-id propagate parent correlation & subagent class
  // across BOTH nativeOwnsHeaders (cragPrint=true) and fallback (cragPrint=false), applying slot derivation & purification
  const parentSid = '33333333-3333-4333-8333-333333333333'
  const subagentReqHeaders = {
    'user-agent': 'Go-http-client/2.0',
    'x-claude-code-parent-session-id': parentSid,
    'x-claude-code-request-class': 'subagent',
    'x-claude-1p-request-class': 'subagent',
    'x-claude-code-agent-id': 'spoof-agent-dropped',
  }
  for (const cragPrint of [true, false]) {
    const plain = await workerEnvelope({
      body: baseBody,
      reqHeaders: subagentReqHeaders,
      exec,
      routing: {},
      stream: true,
      cliHop: true,
      cragPrint,
      strictPassthrough: false,
      officialTraffic: false,
    })
    assert.equal(plain.envelope.headers?.['x-claude-code-parent-session-id'], parentSid)
    assert.equal(plain.envelope.headers?.['x-claude-code-request-class'], 'subagent')
    assert.equal(plain.envelope.headers?.['x-claude-1p-request-class'], 'subagent')
    assert.equal(plain.envelope.headers?.['x-claude-code-agent-id'], undefined)

    // With slot machine_profile.session_id_seed: parent session ID is derived into slot space (never leaks raw UUID)
    const seededExec = {
      ...exec,
      vm: { ...exec.vm, machine_profile: { session_id_seed: 'seed-subagent-nonverified-a' } },
    }
    const seeded = await workerEnvelope({
      body: baseBody,
      reqHeaders: subagentReqHeaders,
      exec: seededExec,
      routing: {},
      stream: true,
      cliHop: true,
      cragPrint,
      strictPassthrough: false,
      officialTraffic: false,
      slotEpoch: 2,
    })
    const expectedDerived = deriveAccountSlotSessionId({
      sessionIdSeed: 'seed-subagent-nonverified-a',
      clientSessionId: parentSid,
      vmId: 'vm-1p-headers',
      slotEpoch: 2,
    })
    assert.notEqual(expectedDerived, parentSid)
    assert.equal(seeded.envelope.headers?.['x-claude-code-parent-session-id'], expectedDerived)
    assert.equal(seeded.envelope.headers?.['x-claude-1p-request-class'], 'subagent')

    // With slotSwitched=true (no session_id_seed): parent session ID is purified via derivePurifiedParentSessionId
    const switched = await workerEnvelope({
      body: baseBody,
      reqHeaders: subagentReqHeaders,
      exec,
      routing: {},
      stream: true,
      cliHop: true,
      cragPrint,
      strictPassthrough: false,
      officialTraffic: false,
      slotSwitched: true,
    })
    assert.ok(switched.envelope.headers?.['x-claude-code-parent-session-id'])
    assert.notEqual(switched.envelope.headers?.['x-claude-code-parent-session-id'], parentSid)
    assert.equal(switched.envelope.headers?.['x-claude-1p-request-class'], 'subagent')
  }
})

test('callWorkerGet /internal/oauth/usage prefers active CRAG UDS /internal/v1/oauth/usage over kin-worker', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-crag-usage-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const slotDir = path.join(root, 'vm-crag-usage')
  const runDir = path.join(slotDir, 'run')
  const homeDir = path.join(slotDir, 'cli-home')
  fs.mkdirSync(runDir, { recursive: true })
  fs.mkdirSync(homeDir, { recursive: true })
  fs.writeFileSync(path.join(runDir, 'internal.token'), 'crag-usage-tok\n', { mode: 0o600 })

  const seenPaths = []
  let statusToReturn = 200
  const kernelSock = path.join(runDir, 'kernel.sock')
  const kernelServer = http.createServer((req, res) => {
    seenPaths.push({ url: req.url, token: req.headers['x-kin-internal-token'] })
    res.statusCode = statusToReturn
    res.setHeader('content-type', 'application/json')
    if (statusToReturn === 200) {
      res.end(JSON.stringify({ five_hour: { utilization: 17 }, seven_day: { utilization: 42 } }))
    } else {
      res.end(JSON.stringify({ error: { code: 'unavailable' } }))
    }
  })
  await new Promise((resolve, reject) => {
    kernelServer.once('error', reject)
    kernelServer.listen(kernelSock, resolve)
  })
  t.after(async () => {
    await new Promise((resolve) => kernelServer.close(resolve))
  })

  const exec = {
    vmId: 'vm-crag-usage',
    homeDir,
    vm: {
      id: 'vm-crag-usage',
      runtime: {
        kernel_socket: kernelSock,
        worker_run_dir: runDir,
        worker_token_file: path.join(runDir, 'internal.token'),
      },
    },
  }
  const hit = await callWorkerGet(exec, '/internal/oauth/usage', { timeoutMs: 3000 })
  assert.equal(hit.ok, true)
  assert.equal(hit.status, 200)
  assert.equal(hit.via, 'crag-kernel')
  assert.equal(hit.body?.five_hour?.utilization, 17)
  assert.deepEqual(seenPaths, [{ url: '/internal/v1/oauth/usage', token: 'crag-usage-tok' }])

  // If CRAG kernel returns 503/404 (not ready), fall back cleanly to panel kin-worker without returning crag 503.
  statusToReturn = 503
  const fallback = await callWorkerGet(exec, '/internal/oauth/usage', { timeoutMs: 3000 })
  assert.equal(seenPaths.length, 2)
  assert.equal(fallback.via, 'panel-worker')
  assert.equal(fallback.body?.error?.code, 'proxy_required')
})
