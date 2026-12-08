import test, { beforeEach } from 'node:test'
import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { RequestLogStore } from '../../src/lib/admin/request-log.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { ownsCodexKernelInFlight } from '../../src/lib/transport/codex-kernel-client.mjs'
import { handleCodexProtocol } from '../../src/lib/protocol/handle-codex.mjs'
import { SchedulerApiError } from '../../src/lib/transport/scheduler-client.mjs'

import { useGlobalTestDatabase } from '../lib/pg-test-db.mjs'

useGlobalTestDatabase()

const rejectedToolSchema = {
  ok: false,
  status: 400,
  committed: false,
  body: {
    error: {
      code: 'invalid_json_schema',
      message:
        "Invalid schema for 'tools[0].parameters': Unsatisfiable schema: required property 'id' is unsatisfiable.",
    },
  },
}

const toolParameters = {
  type: 'object',
  properties: { id: { $ref: '#/$defs/id' } },
  required: ['id'],
  $defs: { id: { type: 'string' } },
}

test('Codex schema recovery retries the same session once with the full tool set', async (t) => {
  const tools = [
    { type: 'function', function: { name: 'nested', parameters: toolParameters } },
    { type: 'function', name: 'flat', parameters: toolParameters },
    { type: 'function', name: 'explicit', parameters: toolParameters, strict: true },
    { type: 'web_search' },
  ]
  const seen = []
  const fx = fixture(t, {
    body: { tools },
    hop: async ({ body, exec, envelope, onEvent }) => {
      seen.push({ body, slot: exec.vmId, session: envelope.session.session_id })
      assert.equal(envelope.body, body)
      if (seen.length === 1) return rejectedToolSchema
      await onEvent(`data: ${JSON.stringify({ type: 'response.completed', response })}\n\n`)
      return { ok: true, status: 200, body: response, usage: response.usage, terminalState: 'verified' }
    },
  })
  fx.args.captureOutbound = true
  await handleCodexProtocol(fx.args)
  assert.equal(fx.res.statusCode, 200)
  assert.equal(seen.length, 2)
  assert.equal(seen[0].slot, seen[1].slot)
  assert.equal(seen[0].session, seen[1].session)
  assert.deepEqual(seen[0].body.tools, tools)
  assert.deepEqual(seen[1].body, {
    ...seen[0].body,
    tools: [
      { type: 'function', ...tools[0].function, strict: false },
      { ...tools[1], strict: false },
      tools[2],
      tools[3],
    ],
  })
  assert.equal(fx.args.logBag.attempt_count, 2)
  assert.equal(fx.args.logBag.outbound_body, seen[1].body)
  assert.equal(fx.args.logBag.codex_failed_over, undefined)
})

test('Codex schema recovery returns the upstream error after one compatibility attempt', async (t) => {
  let hops = 0
  const fx = fixture(t, {
    body: { tools: [{ type: 'function', name: 'implicit', parameters: toolParameters }] },
    hop: async () => {
      hops += 1
      return rejectedToolSchema
    },
  })
  await handleCodexProtocol(fx.args)
  assert.equal(hops, 2)
  assert.equal(fx.res.statusCode, 400)
  assert.deepEqual(fx.res.body, rejectedToolSchema.body)
})

test('Codex failover counts the schema recovery attempt', async (t) => {
  const slots = []
  const fx = fixture(t, {
    body: { tools: [{ type: 'function', name: 'implicit', parameters: toolParameters }] },
    hop: async ({ body, exec }) => {
      slots.push(exec.vmId)
      if (slots.length === 1) return rejectedToolSchema
      assert.equal(body.tools[0].strict, false)
      if (slots.length === 2) {
        return { ok: false, status: 503, body: { error: { code: 'no_capacity', message: 'credential busy' } } }
      }
      return { ok: true, status: 200, body: response }
    },
  })
  await handleCodexProtocol(fx.args)
  assert.equal(fx.res.statusCode, 200)
  assert.equal(slots.length, 3)
  assert.equal(slots[0], slots[1])
  assert.notEqual(slots[1], slots[2])
  assert.equal(fx.args.logBag.attempt_count, 3)
})

test('Codex Responses accepts a messages body while preserving explicit tool strictness', async (t) => {
  const tools = [
    { type: 'function', function: { name: 'implicit', parameters: toolParameters } },
    { type: 'function', function: { name: 'strict', parameters: toolParameters, strict: true } },
    { type: 'function', name: 'non_strict', parameters: toolParameters, strict: false },
  ]
  const sent = []
  const fx = fixture(t, {
    body: { input: undefined, messages: [{ role: 'user', content: 'hello' }], tools },
    hop: async ({ body }) => {
      sent.push(body)
      return sent.length === 1 ? rejectedToolSchema : { ok: true, status: 200, body: response }
    },
  })
  await handleCodexProtocol(fx.args)
  assert.equal(fx.res.statusCode, 200)
  assert.deepEqual(
    sent.map((body) => body.tools.map((tool) => tool.strict)),
    [
      [undefined, true, false],
      [false, true, false],
    ],
  )
  assert.deepEqual(sent[1].input, sent[0].input)
  assert.ok(sent[1].tools.every((tool) => tool.parameters === toolParameters))
})

for (const boundary of ['explicit strict', 'event', 'committed', 'attempt budget']) {
  test(`Codex schema recovery skips retry with ${boundary}`, async (t) => {
    let hops = 0
    const fx = fixture(t, {
      body: {
        stream: true,
        tools: [
          {
            type: 'function',
            name: 'tool',
            parameters: toolParameters,
            ...(boundary === 'explicit strict' && { strict: true }),
          },
        ],
      },
      hop: async ({ onEvent }) => {
        hops += 1
        if (boundary === 'event') await onEvent('data: {"type":"response.created"}\n\n')
        return { ...rejectedToolSchema, committed: boundary === 'committed' }
      },
    })
    if (boundary === 'attempt budget') fx.args.routing.failover = { max_total_attempts: 1 }
    await handleCodexProtocol(fx.args)
    assert.equal(hops, 1)
  })
}

const response = {
  id: 'resp_test',
  object: 'response',
  model: 'gpt-5.5',
  status: 'completed',
  output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'hello' }] }],
  usage: { input_tokens: 10, output_tokens: 2, total_tokens: 12 },
}

function fixture(t, { body = {}, headers = {}, protocol = 'openai.responses', hop, refresh, fetchImpl } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'codex-relay-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  for (const id of ['gpt-a', 'gpt-b']) {
    fs.mkdirSync(path.join(root, 'vms', id), { recursive: true })
    fs.writeFileSync(
      path.join(root, 'vms', `${id}.json`),
      JSON.stringify({
        id,
        platform: 'openai',
        family: 'codex',
        schedulable: true,
        status: 'running',
        has_token: true,
      }),
    )
    fs.writeFileSync(
      path.join(root, 'vms', id, 'codex-credentials.json'),
      JSON.stringify({
        accounts: [{ id, access_token: 'test-only', refresh_token: 'test-only', chatgpt_account_id: id }],
      }),
    )
  }
  const inbound = { model: 'gpt-5.5', input: 'hi', ...body }
  const chunks = []
  const res = {
    headersSent: false,
    statusCode: 0,
    body: null,
    write(chunk) {
      chunks.push(chunk)
    },
    end() {},
  }
  let leaseSeq = 0
  const acquired = []
  const slotIds = ['gpt-a', 'gpt-b']
  const mockSchedulerRuntime = {
    async acquireNode(params) {
      acquired.push(params)
      const excluded = new Set(params.excludeNodes || [])
      const picked = slotIds.find((id) => !excluded.has(`codex_vm:${id}`) && !excluded.has(id))
      if (!picked) {
        throw new SchedulerApiError({ status: 503, code: 'pool_exhausted', message: 'No codex slot available' })
      }
      return {
        lease_id: `codex-lease-${++leaseSeq}`,
        lease_ttl_ms: 30_000,
        resolved_pool_id: params.originPoolId || '__default_codex__',
        selected_node: { node_type: 'codex_vm', node_id: picked, node_key: `codex_vm:${picked}` },
      }
    },
    async switchNode(body) {
      return this.acquireNode(body.next_attempt || {})
    },
    async commitLease() {},
    async releaseLease() {},
  }
  const args = {
    req: { headers, apiKeyKind: 'user' },
    res,
    protocol,
    ctx: { body: inbound },
    inbound,
    logBag: {},
    stats: { errors: 0, requests: 0, by_route: {} },
    json(_res, status, value) {
      res.statusCode = status
      res.body = value
    },
    writeSSEHeaders() {
      res.statusCode = 200
      res.headersSent = true
    },
    projectRoot: root,
    routing: {},
    schedulerRuntime: mockSchedulerRuntime,
    ops: {
      writeCodexKernelConfig() {},
      ensureCodexKernel: async (exec, opts) => {
        assert.equal(ownsCodexKernelInFlight(exec.vmId, opts?.requestLease), true)
        return { ok: true }
      },
      ...(refresh ? { refreshCodexAccessToken: refresh } : {}),
      ...(fetchImpl ? { fetchImpl } : {}),
      streamCodexKernel:
        hop ||
        (async ({ onEvent }) => {
          await onEvent(`data: ${JSON.stringify({ type: 'response.completed', response })}\n\n`)
          return { ok: true, status: 200, body: response, usage: response.usage, terminalState: 'verified' }
        }),
    },
  }
  return { args, res, chunks, acquired }
}

for (const [name, toggle, previous, protocol = 'openai.responses'] of [
  ['default without routing', undefined, null],
  ['explicitly disabled', false, null],
  ['enabled without previous response', true, null],
  ['body previous response', true, 'body'],
  ['inboundSession previous response only', true, 'inboundSession'],
  ['non-boolean toggle', 'true', null],
  ['Chat compatibility', true, null, 'openai.chat'],
  ['Completions compatibility', true, null, 'openai.completions'],
]) {
  test(`Codex SessionGate: ${name}`, async (t) => {
    const fx = fixture(t, {
      protocol,
      headers: { 'x-session-id': 'gate-session' },
      body: {
        ...(protocol === 'openai.chat' && { messages: [{ role: 'user', content: 'hi' }] }),
        ...(protocol === 'openai.completions' && { prompt: 'hi' }),
        ...(previous === 'inboundSession' && { previous_response_id: 'resp_previous' }),
      },
    })
    if (toggle === undefined) delete fx.args.routing
    else fx.args.routing = { codex: { skip_session_gate: toggle } }
    if (previous === 'body') fx.args.body = { previous_response_id: 'resp_previous' }
    await handleCodexProtocol(fx.args)
    assert.equal(fx.res.statusCode, 200)
    assert.equal(fx.acquired.length, 1)
    const params = fx.acquired[0]
    const shouldSkip = toggle === true && !previous
    assert.equal(Object.hasOwn(params, 'skipSessionGate'), shouldSkip)
    assert.equal(params.skipSessionGate, shouldSkip ? true : undefined)
    assert.equal(params.sessionId, 'gate-session')
  })
}

for (const [name, body, headers, streamed] of [
  ['omitted stream', {}, {}, false],
  ['explicit false', { stream: false }, {}, false],
  ['explicit true', { stream: true }, {}, true],
  ['Accept SSE', {}, { accept: 'text/event-stream' }, true],
  ['Accept JSON and SSE', {}, { accept: 'application/json, text/event-stream' }, false],
  ['false overrides Accept', { stream: false }, { accept: 'text/event-stream' }, false],
]) {
  test(`Codex Responses respects ${name}`, async (t) => {
    const fx = fixture(t, { body, headers })
    await handleCodexProtocol(fx.args)
    assert.equal(fx.res.statusCode, 200)
    if (streamed) {
      assert.equal(fx.res.body, null)
      assert.match(fx.chunks.join(''), /event: response.completed/)
    } else {
      assert.deepEqual(fx.chunks, [])
      assert.equal(fx.res.body.object, 'response')
      assert.equal(fx.res.body.output[0].content[0].text, 'hello')
      assert.equal(fx.res.body.usage.total_tokens, 12)
    }
  })
}

for (const stream of [true, false]) {
  test(`Codex 6.2 preserves a large tool catalog and the incomplete terminal (stream=${stream})`, async (t) => {
    const members = Array.from({ length: 150 }, (_, index) => ({
      type: 'function',
      name: `lookup_${index}`,
      description: `Tool description ${'long '.repeat(240)}`,
      parameters: { type: 'object', properties: { max_output_tokens: { type: 'integer' } } },
    }))
    const tools = [
      { type: 'namespace', name: 'catalog', tools: members },
      { type: 'tool_search', execution: 'client' },
    ]
    const toolChoice = { type: 'function', namespace: 'catalog', name: members.at(-1).name }
    const terminal = {
      ...response,
      model: 'gpt-6.2-sol',
      status: 'incomplete',
      incomplete_details: { reason: 'max_output_tokens' },
      output: [],
      usage: { input_tokens: 20000, output_tokens: 0 },
    }
    const event = { type: 'response.incomplete', response: terminal }
    let attempts = 0
    const fx = fixture(t, {
      body: { model: terminal.model, stream, tools, tool_choice: toolChoice, max_completion_tokens: 10 },
      hop: async ({ envelope, onEvent }) => {
        attempts++
        assert.deepEqual(envelope.body.tools, tools)
        assert.deepEqual(envelope.body.tool_choice, toolChoice)
        assert.equal(Object.hasOwn(envelope.body, 'max_completion_tokens'), false)
        await onEvent(`data: ${JSON.stringify(event)}`)
        await onEvent('')
        return { ok: true, status: 200, body: terminal, terminalState: 'incomplete' }
      },
    })
    await handleCodexProtocol(fx.args)
    assert.equal(attempts, 1)
    assert.equal(fx.res.statusCode, 200)
    assert.equal(fx.args.logBag.final_state, 'incomplete')
    assert.equal(fx.args.logBag.stop_reason, 'max_output_tokens')
    assert.equal(fx.args.logBag.input_tokens, 20000)
    if (stream) assert.equal(fx.chunks.join(''), `event: response.incomplete\ndata: ${JSON.stringify(event)}\n\n`)
    else assert.deepEqual(fx.res.body, terminal)
  })
}

test('non-stream Codex Chat returns Chat content, tool calls and usage', async (t) => {
  const result = {
    ...response,
    output: [
      ...response.output,
      {
        type: 'function_call',
        call_id: 'call_test',
        name: 'lookup',
        arguments: '{"q":"hello"}',
      },
    ],
  }
  const fx = fixture(t, {
    protocol: 'openai.chat',
    body: { messages: [{ role: 'user', content: 'hi' }] },
    hop: async ({ onEvent, envelope }) => {
      assert.equal(envelope.stream, true)
      await onEvent(`data: ${JSON.stringify({ type: 'response.completed', response: result })}\n\n`)
      return { ok: true, status: 200, usage: result.usage, body: result }
    },
  })
  await handleCodexProtocol(fx.args)
  assert.deepEqual(fx.chunks, [])
  assert.equal(fx.res.body.object, 'chat.completion')
  const choice = fx.res.body.choices[0]
  assert.equal(choice.message.content, 'hello')
  assert.deepEqual(choice.message.tool_calls, [
    {
      id: 'call_test',
      type: 'function',
      function: { name: 'lookup', arguments: '{"q":"hello"}' },
    },
  ])
  assert.equal(choice.finish_reason, 'tool_calls')
  assert.equal(fx.res.body.usage.total_tokens, 12)
})

for (const [code, status, committed, expectedHops] of [
  ['no_capacity', 503, false, 2],
  ['no_capacity', 503, true, 1],
  ['body_too_large', 413, false, 1],
  ['invalid_request', 400, false, 1],
]) {
  test(`Codex failover: ${status} ${code}, committed=${committed}`, async (t) => {
    const seen = []
    const fx = fixture(t, {
      hop: async ({ exec }) => {
        seen.push(exec.vmId)
        return seen.length === 1
          ? {
              ok: false,
              status,
              committed,
              body: { error: { type: 'api_error', code, message: code === 'no_capacity' ? 'credential busy' : code } },
            }
          : { ok: true, status: 200, body: response, usage: response.usage }
      },
    })
    await handleCodexProtocol(fx.args)
    assert.equal(seen.length, expectedHops)
    assert.equal(fx.args.logBag.attempt_count, expectedHops)
    if (expectedHops === 2) {
      assert.notEqual(seen[0], seen[1])
      assert.equal(fx.res.statusCode, 200)
    } else {
      assert.equal(fx.res.statusCode, status === 503 ? 429 : status)
      if (status === 503) assert.equal(fx.res.body.error.message, '负载过高稍后重试')
    }
  })
}

// Drive a real client disconnect through the handler; only the scheduler and kernel are simulated.
function leaseHandoff(t, { beforeSwitch, onSwitch = ({ grant }) => grant() } = {}) {
  const hops = []
  const releases = []
  const live = new Set(['codex-lease-1', 'unrelated'])
  const fx = fixture(t, {
    hop: async ({ exec }) => {
      hops.push(exec.vmId)
      if (hops.length > 1) return { ok: true, status: 200, body: response }
      beforeSwitch?.(abort)
      return { ok: false, status: 503, body: { error: { code: 'no_capacity', message: 'credential busy' } } }
    },
  })
  fx.args.req = Object.assign(new EventEmitter(), fx.args.req)
  const abort = () => fx.args.req.emit('aborted')
  const rt = fx.args.schedulerRuntime
  const switchNode = t.mock.method(rt, 'switchNode', async ({ release_lease_id, next_attempt }) => {
    const consume = () => assert.ok(live.delete(release_lease_id))
    const grant = async () => {
      consume()
      const next = await rt.acquireNode(next_attempt)
      live.add(next.lease_id)
      return next
    }
    return onSwitch({ abort, consume, grant })
  })
  rt.releaseLease = async (id, { outcome }) => {
    const released = live.delete(id)
    releases.push([id, outcome, released])
    return { ok: true, released }
  }
  return { ...fx, run: () => handleCodexProtocol(fx.args), hops, releases, live, switchNode }
}

test('lease handoff: cancellation before switch skips the RPC and releases the original lease', async (t) => {
  const fx = leaseHandoff(t, { beforeSwitch: (abort) => abort() })
  await fx.run()
  assert.equal(fx.switchNode.mock.callCount(), 0)
  assert.deepEqual(fx.hops, ['gpt-a'])
  assert.deepEqual(fx.releases, [['codex-lease-1', 'aborted', true]])
  assert.equal(fx.args.logBag.final_state, 'cancelled')
})

for (const consumed of [false, true]) {
  test(`lease handoff: cancellation during switch, old lease consumed=${consumed}`, async (t) => {
    const fx = leaseHandoff(t, {
      onSwitch({ abort, consume }) {
        if (consumed) consume()
        abort()
        throw new DOMException('client disconnected', 'AbortError')
      },
    })
    await fx.run()
    assert.deepEqual(fx.hops, ['gpt-a'])
    assert.deepEqual(fx.releases, [['codex-lease-1', 'aborted', !consumed]])
    assert.deepEqual([...fx.live], ['unrelated'])
    assert.equal(fx.args.logBag.final_state, 'cancelled')
  })
}

test('lease handoff: cancellation as switch acknowledges releases the replacement without dispatch', async (t) => {
  const fx = leaseHandoff(t, {
    async onSwitch({ abort, grant }) {
      const next = await grant()
      abort()
      return next
    },
  })
  await fx.run()
  assert.deepEqual(fx.hops, ['gpt-a'])
  assert.deepEqual(fx.releases, [['codex-lease-2', 'aborted', true]])
  assert.deepEqual([...fx.live], ['unrelated'])
  assert.equal(fx.args.logBag.final_state, 'cancelled')
})

test('lease handoff: successful switch uses the replacement and releases it after the hop', async (t) => {
  const fx = leaseHandoff(t, { onSwitch: ({ grant }) => grant() })
  await fx.run()
  assert.deepEqual(fx.hops, ['gpt-a', 'gpt-b'])
  assert.deepEqual(fx.releases, [['codex-lease-2', 'ok', true]])
  assert.equal(fx.res.statusCode, 200)
})

test('lease handoff: ordinary switch rejection after consumption keeps the original failure', async (t) => {
  const fx = leaseHandoff(t, {
    onSwitch({ consume }) {
      consume()
      throw new SchedulerApiError({ status: 503, code: 'pool_exhausted', message: 'no replacement' })
    },
  })
  await fx.run()
  assert.deepEqual(fx.hops, ['gpt-a'])
  assert.deepEqual(fx.releases, [])
  assert.deepEqual([...fx.live], ['unrelated'])
  assert.equal(fx.res.body.error.code, 'no_capacity')
})

test('busy failover respects the attempt budget and preserves the last error', async (t) => {
  let hops = 0
  const fx = fixture(t, {
    hop: async () => {
      hops++
      return { ok: false, status: 503, body: { error: { code: 'no_capacity', message: 'credential busy' } } }
    },
  })
  fx.args.routing = { failover: { max_total_attempts: 1 } }
  await handleCodexProtocol(fx.args)
  assert.equal(hops, 1)
  assert.equal(fx.res.statusCode, 429)
  assert.equal(fx.res.body.error.code, 'no_capacity')
  assert.equal(fx.res.body.error.message, '负载过高稍后重试')
  assert.equal(fx.args.logBag.error_code, 'no_capacity')
})

for (const [name, cfg, routing, expected] of [
  ['defaults', null, {}, [600_000, 180_000]],
  [
    'configured limits',
    { limits: { upstream_timeout_ms: 45_000, stream_idle_timeout_ms: 70_000 } },
    {},
    [45_000, 70_000],
  ],
  [
    'panel idle override',
    { limits: { upstream_timeout_ms: 45_000, stream_idle_timeout_ms: 70_000 } },
    { failover: { stream_idle_timeout_ms: 90_000 } },
    [45_000, 90_000],
  ],
]) {
  test(`Codex passes ${name} to every kernel hop`, async (t) => {
    let calls = 0
    const fx = fixture(t, {
      hop: async ({ timeoutMs, idleTimeoutMs, routing: forwarded }) => {
        calls++
        assert.deepEqual([timeoutMs, idleTimeoutMs], expected)
        assert.equal(forwarded, routing)
        if (calls === 1)
          return { ok: false, status: 0, transportError: true, body: { error: { code: 'worker_timeout' } } }
        return { ok: true, status: 200, body: response, usage: response.usage }
      },
    })
    fx.args.cfg = cfg
    fx.args.routing = routing
    await handleCodexProtocol(fx.args)
    assert.equal(calls, 2)
    assert.equal(fx.res.statusCode, 200)
  })
}

test('upstream_sent=unknown halts both same-account retry and cross-slot failover', async (t) => {
  let hops = 0
  const fx = fixture(t, {
    body: { stream: false },
    hop: async () => {
      hops++
      return {
        ok: false,
        status: 502,
        committed: false,
        transportError: true,
        upstreamSent: 'unknown',
        hopRequestId: 'kreq-unknown-1',
        turnTiming: { transport: 'http', setup_ms: 3 },
        body: { error: { type: 'api_error', code: 'upstream_transport', message: 'broken pipe' } },
      }
    },
  })
  await handleCodexProtocol(fx.args)
  assert.equal(hops, 1)
  assert.equal(fx.args.logBag.attempt_count, 1)
  assert.equal(fx.res.statusCode, 502)
  assert.equal(fx.args.logBag.hop_meta?.codex_vm_timing?.attempts?.length, 1)
  assert.equal(fx.args.logBag.hop_meta.codex_vm_timing.attempts[0].upstream_sent, 'unknown')
})

for (const [scenario, status, errorCode, abort] of [
  ['client disconnect', 499, 'upstream_closed', true],
  ['kernel-reported client cancellation', 499, 'client_cancelled', false],
  ['upstream failure', 502, 'upstream_stream_error', false],
]) {
  test(`Codex committed stream releases its lease: ${scenario}`, async (t) => {
    const fx = fixture(t, {
      body: { stream: true },
      hop: async ({ onEvent }) => {
        await onEvent(
          'event: response.output_text.delta\ndata: {"type":"response.output_text.delta","delta":"partial"}\n\n',
        )
        if (abort) fx.args.req.emit('aborted')
        return { ok: false, committed: true, status, body: { error: { code: errorCode } } }
      },
    })
    fx.args.req = Object.assign(new EventEmitter(), fx.args.req)
    const release = t.mock.method(fx.args.schedulerRuntime, 'releaseLease')
    const switchNode = t.mock.method(fx.args.schedulerRuntime, 'switchNode')
    await handleCodexProtocol(fx.args)
    assert.equal(fx.args.logBag.attempt_count, 1)
    assert.equal(switchNode.mock.callCount(), 0)
    assert.equal(release.mock.callCount(), 1)
    const [lease, payload] = release.mock.calls[0].arguments
    assert.equal(lease, 'codex-lease-1')
    if (status === 499) {
      assert.deepEqual(payload, { outcome: 'aborted' })
    } else {
      assert.equal(payload.outcome, 'error')
      assert.equal(payload.http_status, 502)
      assert.equal(payload.error_class, 'unknown')
      assert.equal(payload.error_signature, errorCode)
    }
  })
}

test('handleCodexProtocol forwards ws_replay, workerStatus, onInterruptReady, and records codex_vm_timing attempts', async (t) => {
  let captured = null
  const readyPayloads = []
  const fx = fixture(t, {
    body: { stream: true },
    hop: async (args) => {
      captured = args
      args.onInterruptReady?.({
        requestId: 'kreq-ws-1',
        interruptMode: 'websocket',
        interrupt: async () => ({ ok: true, accepted: true, status: 204 }),
      })
      await args.onEvent(`data: ${JSON.stringify({ type: 'response.completed', response })}\n\n`)
      return {
        ok: true,
        status: 200,
        body: response,
        usage: response.usage,
        terminalState: 'verified',
        hopRequestId: 'kreq-ws-1',
        upstreamSent: '1',
        turnTiming: { transport: 'websocket', setup_ms: 2, first_byte_ms: 9, first_text_ms: 12 },
        udsPacked: { used: true, delta: true, retriedFull: false },
        nodeTiming: {
          firstGeneratedEventType: 'response.completed',
          firstReleaseType: 'response.completed',
          clientFirstWriteSourceType: 'response.completed',
        },
      }
    },
  })
  fx.args.ops.ensureCodexKernel = async () => ({ ok: true, health: { ok: true, uds_packed_v1: true } })
  fx.args.req._responsesWsReplay = { previous_response_id: 'resp_prev_9' }
  fx.args.req._onCodexInterruptReady = (info) => readyPayloads.push(info)

  await handleCodexProtocol(fx.args)
  assert.equal(fx.res.statusCode, 200)
  assert.deepEqual(captured?.exec?.workerStatus, { ok: true, uds_packed_v1: true })
  assert.deepEqual(captured?.envelope?.options?.ws_replay, { previous_response_id: 'resp_prev_9' })
  assert.equal(readyPayloads.length, 1)
  assert.equal(readyPayloads[0].interruptMode, 'websocket')
  const attempt = fx.args.logBag.hop_meta?.codex_vm_timing?.attempts?.[0]
  assert.equal(attempt?.kernel_request_id, 'kreq-ws-1')
  assert.equal(attempt?.upstream?.first_text_ms, 12)
  assert.deepEqual(attempt?.uds_packed, { used: true, delta: true, retriedFull: false })
  assert.equal(attempt?.node?.first_generated_event_type, 'response.completed')
})

const expired401 = {
  ok: false,
  status: 401,
  committed: false,
  body: {
    error: {
      code: 'invalid_api_key',
      message: 'Provided authentication token is expired. Please try signing in again.',
    },
  },
}

const revoked401 = {
  ok: false,
  status: 401,
  committed: false,
  body: { error: { code: 'invalid_api_key', message: 'invalidated oauth token' } },
}

test('Codex 401 token-expired rotates the access token and retries the same hop', async (t) => {
  let hops = 0
  const refreshCalls = []
  const fx = fixture(t, {
    hop: async ({ onEvent }) => {
      hops += 1
      if (hops === 1) return expired401
      await onEvent(`data: ${JSON.stringify({ type: 'response.completed', response })}\n\n`)
      return { ok: true, status: 200, body: response, usage: response.usage, terminalState: 'verified' }
    },
    refresh: async (args) => {
      refreshCalls.push(args)
      return {
        ok: true,
        access_token: 'at-rotated-2',
        refresh_token: 'rt-kept',
        expires_at: Date.now() + 240 * 3600_000,
      }
    },
  })
  await handleCodexProtocol(fx.args)
  assert.equal(fx.res.statusCode, 200)
  assert.equal(hops, 2)
  assert.equal(fx.args.logBag.codex_access_rotated, true)
  assert.equal(fx.args.logBag.attempt_count, 2)
  assert.equal(refreshCalls.length, 1)
  assert.equal(refreshCalls[0].refreshToken, 'test-only')
  const cred = JSON.parse(
    fs.readFileSync(path.join(fx.args.projectRoot, 'vms', 'gpt-a', 'codex-credentials.json'), 'utf8'),
  )
  assert.equal(cred.accounts[0].access_token, 'at-rotated-2')
})

test('Codex 401 revoked does not rotate or retry', async (t) => {
  let hops = 0
  let refreshCalls = 0
  const fx = fixture(t, {
    hop: async () => {
      hops += 1
      return revoked401
    },
    refresh: async () => {
      refreshCalls += 1
      return { ok: true, access_token: 'should-not-happen' }
    },
  })
  await handleCodexProtocol(fx.args)
  assert.equal(fx.res.statusCode, 401)
  // 两跳是既有跨槽 failover（revoked 号被排除后换 gpt-b 再试）——不是自愈轮换
  assert.equal(hops, 2)
  assert.equal(fx.args.logBag.codex_access_rotated, undefined)
  // 两个槽都没碰 token 端点
  assert.equal(refreshCalls, 0)
})

test('Codex 401 invalid_grant rotation race refreshes and retries without parking', async (t) => {
  let hops = 0
  let refreshes = 0
  const fx = fixture(t, {
    hop: async ({ onEvent }) => {
      hops++
      if (hops === 1) return { ok: false, status: 401, body: { error: { code: 'invalid_grant' } } }
      await onEvent(`data: ${JSON.stringify({ type: 'response.completed', response })}\n\n`)
      return { ok: true, status: 200, body: response, usage: response.usage, terminalState: 'verified' }
    },
    refresh: async () => {
      refreshes++
      return { ok: true, access_token: 'at-race', refresh_token: 'rt-race' }
    },
  })
  await handleCodexProtocol(fx.args)
  assert.equal(fx.res.statusCode, 200)
  assert.equal(hops, 2)
  assert.equal(refreshes, 1)
  assert.equal(fx.args.logBag.codex_access_rotated, true)
  assert.equal(fx.args.logBag.vm_id, 'gpt-a')
  const vm = JSON.parse(fs.readFileSync(path.join(fx.args.projectRoot, 'vms', 'gpt-a.json'), 'utf8'))
  assert.equal(vm.schedulable, true)
  assert.equal(vm.unschedulable, undefined)
})

test('Codex 401 token-expired passes through when the rotation fails', async (t) => {
  let hops = 0
  const fx = fixture(t, {
    hop: async () => {
      hops += 1
      return expired401
    },
    refresh: async () => ({ ok: false, error: 'refresh_failed' }),
  })
  await handleCodexProtocol(fx.args)
  assert.equal(fx.res.statusCode, 401)
  // 第一槽自愈失败后 401 属可 failover：换号再试一轮=既有行为，共两跳两槽
  assert.equal(hops, 2)
  assert.equal(fx.args.logBag.codex_access_rotated, undefined)
})

test('Codex token-expired rotates once per slot and stops after failover', async (t) => {
  let hops = 0
  let refreshCalls = 0
  const fx = fixture(t, {
    hop: async () => {
      hops += 1
      return expired401
    },
    refresh: async () => {
      refreshCalls += 1
      return { ok: true, access_token: `at-rotated-${refreshCalls}`, refresh_token: 'rt-kept' }
    },
  })
  await handleCodexProtocol(fx.args)
  assert.equal(fx.res.statusCode, 401)
  // gpt-a 自愈重试一次后仍 401 → 换 gpt-b 又自愈一次（两槽各一轮=上限）→ 终止透传
  assert.equal(hops, 4)
  assert.equal(refreshCalls, 2)
})

// ops = {} 是生产形态（deps.codexOps 从未被设置）：自愈必须靠内置的 refreshCodexAccessToken，
// 不能依赖测试注入的 refresh。这里只注入 fetchImpl，走真实的令牌刷新与落盘逻辑，不碰网络。
function tokenEndpointFetch(calls, answer) {
  return async (url, init) => {
    calls.push({ url: String(url), body: String(init?.body || '') })
    return {
      status: answer.status,
      headers: { get: () => 'application/json' },
      text: async () => JSON.stringify(answer.json),
      json: async () => answer.json,
    }
  }
}

test('Codex 401 token-expired self-heals with the built-in refresh when ops carries none (production shape)', async (t) => {
  let hops = 0
  const endpointCalls = []
  const fx = fixture(t, {
    hop: async ({ onEvent }) => {
      hops += 1
      if (hops === 1) return expired401
      await onEvent(`data: ${JSON.stringify({ type: 'response.completed', response })}\n\n`)
      return { ok: true, status: 200, body: response, usage: response.usage, terminalState: 'verified' }
    },
    fetchImpl: tokenEndpointFetch(endpointCalls, {
      status: 200,
      json: { access_token: 'at-built-in', refresh_token: 'rt-built-in', expires_in: 3600 },
    }),
  })
  await handleCodexProtocol(fx.args)
  assert.equal(fx.res.statusCode, 200)
  assert.equal(hops, 2)
  assert.equal(fx.args.logBag.codex_access_rotated, true)
  assert.equal(endpointCalls.length, 1)
  assert.match(endpointCalls[0].body, /grant_type=refresh_token/)
  assert.match(endpointCalls[0].body, /refresh_token=test-only/)
  const cred = JSON.parse(
    fs.readFileSync(path.join(fx.args.projectRoot, 'vms', 'gpt-a', 'codex-credentials.json'), 'utf8'),
  )
  assert.equal(cred.accounts[0].access_token, 'at-built-in')
})

test('Codex 401 token-expired with a revoked refresh token parks the slot and asks the token endpoint once per slot', async (t) => {
  const endpointCalls = []
  const fx = fixture(t, {
    hop: async () => expired401,
    fetchImpl: tokenEndpointFetch(endpointCalls, { status: 401, json: { error: 'token_revoked' } }),
  })
  await handleCodexProtocol(fx.args)
  // 请求以 401 结束（两个槽的 token 都过期且 RT 已吊销），没有死循环。
  assert.equal(fx.res.statusCode, 401)
  // 吊销只需发现一次：每个槽各问一次令牌端点，随后被标记为 oauth_revoked 不可调度。
  assert.equal(endpointCalls.length, 2)
  for (const id of ['gpt-a', 'gpt-b']) {
    const parked = JSON.parse(fs.readFileSync(path.join(fx.args.projectRoot, 'vms', `${id}.json`), 'utf8'))
    assert.equal(parked.unschedulable?.reason, 'oauth_revoked', `${id} must be parked`)
  }
})

for (const closeMode of ['terminal_hangup', 'post_end_close_before_finish']) {
  test(`Codex /v1/responses stream bills api_keys and persists one 200 verified usage_logs row (${closeMode}, #2370)`, async (t) => {
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'codex-close-log-'))
    t.after(() => fs.rmSync(root, { recursive: true, force: true }))
    fs.mkdirSync(path.join(root, 'vms', 'gpt-a'), { recursive: true })
    fs.writeFileSync(
      path.join(root, 'vms', 'gpt-a.json'),
      JSON.stringify({
        id: 'gpt-a',
        platform: 'openai',
        family: 'codex',
        schedulable: true,
        status: 'running',
        has_token: true,
      }),
    )
    fs.writeFileSync(
      path.join(root, 'vms', 'gpt-a', 'codex-credentials.json'),
      JSON.stringify({
        accounts: [{ id: 'gpt-a', access_token: 'test-only', refresh_token: 'test-only', chatgpt_account_id: 'gpt-a' }],
      }),
    )
    const routingFile = path.join(root, 'routing.json')
    fs.writeFileSync(routingFile, JSON.stringify({}))

    const store = new RequestLogStore({ dataDir: root, mode: 'normal' })
    t.after(() => store.close())
    let abortCalls = 0
    const origAbort = store.abort.bind(store)
    store.abort = (ctx) => {
      abortCalls++
      return origAbort(ctx)
    }

    const billed = []
    const codexResponse = {
      id: 'resp_codex_close',
      object: 'response',
      model: 'gpt-5.5',
      status: 'completed',
      output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'done' }] }],
      usage: { input_tokens: 120, output_tokens: 30, total_tokens: 150 },
    }
    const inbound = { model: 'gpt-5.5', input: 'hi', stream: true }
    const handler = createHandleProtocol({
      json: (res, status, payload) => {
        if (!res.headersSent) res.writeHead(status, { 'content-type': 'application/json' })
        res.end(JSON.stringify(payload))
      },
      writeSSEHeaders: (res) =>
        res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' }),
      readBody: async () => inbound,
      requireAuth: () => true,
      cfg: {
        rewrite: { enabled: false },
        intercept: { rules: [] },
        distill: { enabled: false },
        limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 5000 },
        paths: { data: root, project: root },
      },
      requestLog: store,
      stickyRouter: {},
      accountQuota: {},
      apiKeyStore: {
        acquire: () => ({ ok: true }),
        release() {},
        recordUsage: (key, cost, usage) => billed.push({ id: key.id, cost, usage }),
      },
      schedulerRuntime: {
        async acquireNode() {
          return {
            lease_id: 'codex-close-lease-1',
            lease_ttl_ms: 30_000,
            resolved_pool_id: '__default_codex__',
            selected_node: { node_type: 'codex_vm', node_id: 'gpt-a', node_key: 'codex_vm:gpt-a' },
          }
        },
        async commitLease() {},
        async releaseLease() {},
      },
      refusalGuards: { get: () => undefined, remember() {} },
      settings: { get: (_key, fallback) => fallback },
      stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
      routingConfigPath: routingFile,
      routingConfig: { failover: {} },
      groupsRepo: { rateMultiplier: () => 1 },
      codexOps: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ onEvent }) => {
          await onEvent(`data: ${JSON.stringify({ type: 'response.completed', response: codexResponse })}\n\n`)
          if (closeMode === 'terminal_hangup') {
            await new Promise((r) => setTimeout(r, 120))
          }
          return {
            ok: true,
            status: 200,
            body: codexResponse,
            usage: codexResponse.usage,
            terminalState: 'verified',
          }
        },
      },
    })

    const thrown = []
    let handlerDone = null
    const handlerFinished = new Promise((resolve) => {
      handlerDone = resolve
    })
    const server = http.createServer(async (req, res) => {
      req.apiKeyKind = 'managed'
      req.apiKeyRecord = { id: 'key-codex-1', group_id: 1, group_type: 'all' }
      let holdClose = null
      if (closeMode === 'post_end_close_before_finish') {
        res.end = () => {
          Object.defineProperty(res, 'writableEnded', { value: true, configurable: true })
          Object.defineProperty(res, 'writableFinished', { value: false, configurable: true })
          holdClose = () => {
            res.socket?.destroy()
          }
          return res
        }
      }
      try {
        await handler.handleProtocol(req, res, 'openai.responses', '/v1/responses')
      } catch (error) {
        thrown.push(String(error?.message || error))
      } finally {
        if (holdClose) holdClose()
        handlerDone()
      }
    })
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
    t.after(() => {
      server.closeAllConnections?.()
      return new Promise((resolve) => server.close(resolve))
    })

    await new Promise((resolve) => {
      let seen = ''
      const creq = http.request(
        {
          host: '127.0.0.1',
          port: server.address().port,
          agent: false,
          method: 'POST',
          path: '/v1/responses',
          headers: { 'content-type': 'application/json', connection: 'close' },
        },
        (cres) => {
          cres.on('data', (chunk) => {
            seen += chunk
            if (closeMode === 'terminal_hangup' && seen.includes('response.completed')) {
              creq.destroy()
              resolve()
            }
          })
          cres.on('end', resolve)
          cres.on('close', resolve)
          cres.on('error', () => resolve())
        },
      )
      creq.on('error', () => resolve())
      creq.end(JSON.stringify(inbound))
    })
    await handlerFinished
    await new Promise((resolve) => setTimeout(resolve, 100))

    assert.deepEqual(thrown, [])
    assert.equal(billed.length, 1, 'managed key must be billed exactly once')
    assert.equal(billed[0].id, 'key-codex-1')
    if (closeMode === 'post_end_close_before_finish') {
      assert.equal(abortCalls, 0, 'bindLifecycle abort must not wipe live state before close fallback persists')
    }
    const rows = store.db
      .prepare(
        'SELECT status, final_state, input_tokens, output_tokens, api_key_id FROM usage_logs ORDER BY created_at',
      )
      .all()
    assert.deepEqual(
      rows.map((r) => ({ ...r })),
      [{ status: 200, final_state: 'verified', input_tokens: 120, output_tokens: 30, api_key_id: 'key-codex-1' }],
    )
  })
}

test('Responses history: disabled by default; opt-in filters gateway-marked Gemini reasoning items including summary-only replays', async (t) => {
  const { codexViewOfResponsesHistory, geminiResponsesReasoningId } = await import(
    '../../src/lib/protocol/responses-replay.mjs'
  )
  const flag = 'KIN_GEMINI_MARKED_REASONING_REPLAY'
  const prior = process.env[flag]
  t.after(() => {
    if (prior === undefined) delete process.env[flag]
    else process.env[flag] = prior
  })
  delete process.env[flag]
  const suffix = 'a'.repeat(24)
  const suffix20 = 'b'.repeat(20)
  const markedOpaque = {
    type: 'reasoning',
    id: 'rs_gemini_' + suffix,
    status: 'completed',
    summary: [],
    encrypted_content: 'fixture',
  }
  const markedSummaryOnly = {
    type: 'reasoning',
    id: 'rs_gemini_' + suffix20,
    summary: [{ type: 'summary_text', text: 'Gemini ACP thought summary without encrypted_content' }],
  }
  const markedWithContent = {
    type: 'reasoning',
    id: 'rs_gemini_' + suffix,
    status: 'completed',
    content: [{ type: 'reasoning_text', text: 'thought content' }],
  }
  const pure = {
    input: [
      { role: 'user', content: 'hi' },
      { type: 'agent_message', content: 'agent report' },
      { role: 'user', content: 'continue' },
      { ...markedOpaque, id: 'rs_' + suffix },
      { ...markedOpaque, id: 'rs_unknown_format' },
      { type: 'function_call_output', call_id: 'c', output: 'fixture' },
    ],
  }
  const keptUnknownOrInProgress = [
    { ...markedOpaque, future_field: 'keep' },
    { ...markedOpaque, status: 'in_progress' },
  ]
  const mixed = {
    input: [...pure.input, markedOpaque, markedSummaryOnly, markedWithContent, ...keptUnknownOrInProgress],
  }
  const bytes = JSON.stringify(pure)
  assert.equal(geminiResponsesReasoningId(suffix), 'rs_' + suffix)
  assert.equal(codexViewOfResponsesHistory(mixed), mixed)
  process.env[flag] = '1'
  assert.equal(geminiResponsesReasoningId(suffix), markedOpaque.id)
  assert.equal(codexViewOfResponsesHistory(pure), pure)
  assert.equal(JSON.stringify(codexViewOfResponsesHistory(pure)), bytes)
  const fx = fixture(t, {
    body: { input: mixed.input },
    hop: async ({ body }) => {
      assert.deepEqual(body.input, [...pure.input, ...keptUnknownOrInProgress])
      return { ok: true, status: 200, body: response }
    },
  })
  await handleCodexProtocol(fx.args)
  assert.equal(fx.res.statusCode, 200)
  assert.equal(mixed.input[pure.input.length], markedOpaque)
})

test('ABI 2 shared inference: computer-profile identity, multi-turn session consistency, 409 gen retry, unknown no-retry/no-failover, and 401 reauth_required single-writer boundary', async (t) => {
  const zlib = await import('node:zlib')
  const { StickyRouter } = await import('../../src/lib/pool/sticky-router.mjs')
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-codex-abi2-inf-'))
  const sockDir = fs.mkdtempSync(path.join(os.tmpdir(), 'k-ci2-'))
  const socketPath = path.join(sockDir, 'shared.sock')
  const tokenPath = path.join(sockDir, 'shared.token')
  const token = 'tok-abi2-inf'
  fs.writeFileSync(tokenPath, `${token}\n`, { mode: 0o600 })
  t.after(() => {
    fs.rmSync(root, { recursive: true, force: true })
    fs.rmSync(sockDir, { recursive: true, force: true })
  })

  const writeSlot = (id, installationId) => {
    fs.mkdirSync(path.join(root, 'vms', id), { recursive: true })
    fs.writeFileSync(
      path.join(root, 'vms', `${id}.json`),
      JSON.stringify({
        id,
        name: id,
        platform: 'openai',
        family: 'codex',
        status: 'running',
        schedulable: true,
        runtime: { type: 'host' },
        codex: { has_access: true, has_refresh: true, chatgpt_account_id: `acct-${id}` },
      }),
    )
    fs.writeFileSync(
      path.join(root, 'vms', id, 'codex-credentials.json'),
      JSON.stringify({
        accounts: [{ id: `${id}-acc`, access_token: 'at-1', refresh_token: 'rt-1', chatgpt_account_id: `acct-${id}` }],
      }),
    )
    const compDir = path.join(root, 'data', 'computers', id)
    fs.mkdirSync(compDir, { recursive: true })
    fs.writeFileSync(
      path.join(compDir, 'computer-profile.json'),
      JSON.stringify({
        schema_version: 1,
        provider: 'codex',
        platform: 'linux',
        device: {
          installation_id: installationId,
          os_release: { id: 'debian', version_id: '13' },
          machine: 'x86_64',
          term: 'xterm-256color',
        },
      }),
    )
  }
  const installA = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa'
  const installB = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb'
  writeSlot('gpt-sh-a', installA)
  writeSlot('gpt-sh-b', installB)
  const credAPath = path.join(root, 'vms', 'gpt-sh-a', 'codex-credentials.json')
  const credABefore = fs.readFileSync(credAPath, 'utf8')

  const seenEnvelopes = []
  let scenario = 'ok'
  const server = http.createServer((req, res) => {
    const bufs = []
    req.on('data', (c) => bufs.push(c))
    req.on('end', () => {
      assert.equal(req.headers['x-kin-internal-token'] || req.headers['x-internal-token'], token)
      let rawBuf = Buffer.concat(bufs)
      if (req.headers['content-encoding'] === 'gzip') rawBuf = zlib.gunzipSync(rawBuf)
      const envelope = JSON.parse(rawBuf.toString('utf8'))
      seenEnvelopes.push({ url: req.url, headers: req.headers, envelope })
      if (scenario === 'gen_mismatch_once' && envelope.account?.env_generation === 1) {
        res.writeHead(409, { 'content-type': 'application/json', 'x-kin-upstream-sent': '0' })
        res.end(JSON.stringify({ error: { code: 'account_generation_mismatch', message: 'stale gen' } }))
        return
      }
      if (scenario === 'unknown_502') {
        res.writeHead(502, { 'content-type': 'application/json', 'x-kin-upstream-sent': 'unknown' })
        res.end(JSON.stringify({ error: { code: 'upstream_transport', message: 'connection dropped after write' } }))
        return
      }
      if (scenario === 'reauth_failover' && envelope.account?.ref === 'gpt-sh-a') {
        res.writeHead(401, { 'content-type': 'application/json', 'x-kin-upstream-sent': '1' })
        res.end(JSON.stringify({ error: { code: 'reauth_required', message: 'refresh revoked' } }))
        return
      }
      res.writeHead(200, { 'content-type': 'text/event-stream', 'x-kin-upstream-sent': '1' })
      res.end(
        `data: ${JSON.stringify({
          type: 'response.completed',
          response: {
            id: `resp_${seenEnvelopes.length}`,
            object: 'response',
            status: 'completed',
            model: 'gpt-5.4',
            output: [{ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'ok' }] }],
            usage: { input_tokens: 10, output_tokens: 2, total_tokens: 12 },
          },
        })}\n\n`,
      )
    })
  })
  await new Promise((resolve) => server.listen(socketPath, resolve))
  t.after(() => {
    server.closeAllConnections?.()
    return new Promise((resolve) => server.close(resolve))
  })

  const gens = new Map([
    ['gpt-sh-a', 1],
    ['gpt-sh-b', 1],
  ])
  const telemetry = []
  const makeScheduler = () => {
    let seq = 0
    return {
      enqueueTelemetry(items) {
        telemetry.push(...items)
      },
      async acquireNode(params) {
        const excluded = new Set(params.excludeNodes || [])
        const vmId = !excluded.has('codex_vm:gpt-sh-a')
          ? 'gpt-sh-a'
          : !excluded.has('codex_vm:gpt-sh-b')
            ? 'gpt-sh-b'
            : null
        if (!vmId) throw new SchedulerApiError({ status: 503, code: 'pool_exhausted', message: 'none' })
        return {
          lease_id: `l-${++seq}`,
          lease_ttl_ms: 30_000,
          resolved_pool_id: '__default_codex__',
          selected_node: { node_type: 'codex_vm', node_id: vmId, node_key: `codex_vm:${vmId}` },
        }
      },
      async switchNode(body) {
        return this.acquireNode(body.next_attempt || {})
      },
      async commitLease() {},
      async releaseLease() {},
    }
  }
  const stickyRouter = new StickyRouter({ dataDir: path.join(root, 'data') })

  const runTurn = async ({ sessionId = 'inbound-sess-shared', body = {}, extraOps = {} } = {}) => {
    const res = Object.assign(new EventEmitter(), {
      statusCode: 0,
      body: null,
      headersSent: false,
      setHeader() {},
      write() {},
      end() {},
    })
    const logBag = {}
    const stats = { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 }
    await handleCodexProtocol({
      req: Object.assign(new EventEmitter(), {
        headers: { 'x-session-id': sessionId, 'user-agent': 'codex_cli_rs/0.114.0' },
        apiKeyKind: 'managed',
      }),
      res,
      protocol: 'openai.responses',
      ctx: {
        body: {
          model: 'gpt-5.4',
          input: [{ role: 'user', content: 'hello' }],
          conversation_id: 'client-conv-leak',
          session_id: 'client-sess-leak',
          ...body,
        },
        stream: false,
      },
      inbound: {},
      logBag,
      stats,
      json: (_r, s, b) => ((res.statusCode = s), (res.body = b)),
      writeSSEHeaders: () => {
        res.headersSent = true
      },
      routing: { codex: { outbound_session_mode: 'rebuild' } },
      projectRoot: root,
      stickyRouter,
      schedulerRuntime: makeScheduler(),
      ops: {
        // Production shape: uses REAL streamCodexKernel over UDS; only points ensureCodexKernel at local UDS server.
        writeCodexKernelConfig() {},
        ensureCodexKernel: async (exec) => ({
          ok: true,
          mode: 'shared',
          socketPath,
          tokenPath,
          token,
          accountRef: exec.vmId,
          envGeneration: gens.get(exec.vmId) || 1,
          health: { ok: true, abi: 2, uds_packed_v1: false },
        }),
        upsertSharedCodexAccount: async (vm) => {
          const next = (gens.get(vm.id) || 1) + 1
          gens.set(vm.id, next)
          return { ok: true, envGeneration: next }
        },
        refreshCodexAccessToken: async () =>
          assert.fail('ABI 2 shared mode must NEVER call Node refreshCodexAccessToken'),
        ...extraOps,
      },
    })
    return { res, logBag }
  }

  // 1. 3 consecutive turns on the same session: verify physical computer profile + identical outbound session_id & prompt_cache_key
  for (let i = 0; i < 3; i++) {
    const out = await runTurn({ sessionId: 'multi-turn-sess-1' })
    assert.equal(out.res.statusCode, 200)
  }
  assert.equal(seenEnvelopes.length, 3)
  const firstEnv = seenEnvelopes[0].envelope
  assert.deepEqual(firstEnv.account, { ref: 'gpt-sh-a', env_generation: 1 })
  assert.equal(firstEnv.options.installation_id, installA)
  assert.deepEqual(firstEnv.options.client_environment, {
    os_release: { id: 'debian', version_id: '13' },
    machine: 'x86_64',
    term: 'xterm-256color',
  })
  assert.deepEqual(firstEnv.options.telemetry_runtime, {
    runtime_os: 'linux',
    runtime_os_version: '13',
    runtime_arch: 'x86_64',
  })
  const outboundSessions = seenEnvelopes.map((e) => e.envelope.session.session_id)
  const cacheKeys = seenEnvelopes.map((e) => e.envelope.body.prompt_cache_key)
  assert.equal(new Set(outboundSessions).size, 1, 'all 3 turns must share identical outbound session_id')
  assert.deepEqual(cacheKeys, outboundSessions, 'prompt_cache_key must match outbound session_id')
  assert.notEqual(outboundSessions[0], 'multi-turn-sess-1', 'rebuild mode must not leak inbound session id')
  assert.equal(firstEnv.body.conversation_id, undefined)
  assert.equal(firstEnv.body.session_id, undefined)

  // 2. 409 account_generation_mismatch with x-kin-upstream-sent=0 refreshes env_generation and retries once
  seenEnvelopes.length = 0
  scenario = 'gen_mismatch_once'
  const genRetry = await runTurn({ sessionId: 'gen-retry-sess' })
  assert.equal(genRetry.res.statusCode, 200)
  assert.equal(seenEnvelopes.length, 2)
  assert.equal(seenEnvelopes[0].envelope.account.env_generation, 1)
  assert.equal(seenEnvelopes[1].envelope.account.env_generation, 2)

  // 3. x-kin-upstream-sent=unknown on 502 must NOT retry same slot and must NOT fail over to gpt-sh-b
  seenEnvelopes.length = 0
  scenario = 'unknown_502'
  const unk = await runTurn({ sessionId: 'unknown-sent-sess' })
  assert.equal(unk.res.statusCode, 502)
  assert.equal(seenEnvelopes.length, 1, 'upstream-sent=unknown must never retry or failover')
  assert.equal(seenEnvelopes[0].envelope.account.ref, 'gpt-sh-a')

  // 4. 401 reauth_required marks gpt-sh-a grantDead + telemetry + fails over to gpt-sh-b WITHOUT calling Node refresh or writing credentials
  seenEnvelopes.length = 0
  telemetry.length = 0
  scenario = 'reauth_failover'
  const reauth = await runTurn({ sessionId: 'reauth-failover-sess' })
  assert.equal(reauth.res.statusCode, 200)
  assert.deepEqual(
    seenEnvelopes.map((e) => e.envelope.account.ref),
    ['gpt-sh-a', 'gpt-sh-b'],
  )
  assert.equal(seenEnvelopes[1].envelope.options.installation_id, installB)
  const vmA = JSON.parse(fs.readFileSync(path.join(root, 'vms', 'gpt-sh-a.json'), 'utf8'))
  assert.equal(vmA.unschedulable?.reason, 'oauth_revoked')
  assert.ok(
    telemetry.some((row) => row.node_key === 'codex_vm:gpt-sh-a' && row.unschedulable_reason === 'oauth_revoked'),
  )
  assert.equal(fs.readFileSync(credAPath, 'utf8'), credABefore, 'single-writer: credentials file untouched in ABI 2')
})
