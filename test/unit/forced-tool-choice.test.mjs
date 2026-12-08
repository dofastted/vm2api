import test, { after } from 'node:test'
import assert from 'node:assert/strict'
import os from 'node:os'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { toClaudeMessages } from '../../src/lib/protocol/convert.mjs'
import { officialMessagesBody } from '../../src/lib/protocol/anthropic-messages.mjs'
import { prepareAnthropicRequest } from '../../src/lib/protocol/anthropic-policy.mjs'
import { prepareCliHopBody } from '../../src/lib/protocol/outbound-attempt.mjs'
import { getCapabilities, normalizePolicy, validateToolChoice } from '../../src/lib/protocol/model-policy.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { finalizeWorkerPayload } from '../../src/lib/transport/go-worker-client.mjs'

const databaseFixture = await openTestDatabase({ global: true })
after(() => databaseFixture.close())
const schema = { type: 'object', properties: { value: { type: 'integer' } }, required: ['value'] }
const tools = [
  { name: 'chosen', input_schema: schema },
  { name: 'other', input_schema: schema },
]
const messages = [{ role: 'user', content: 'Use the supplied tool.' }]
const fixture = () => ({
  model: 'claude-haiku-5-5',
  max_tokens: 256,
  thinking: { type: 'disabled' },
  messages,
  tools: structuredClone(tools),
  tool_choice: { type: 'tool', name: 'chosen' },
})

function protocolRequest(protocol, model) {
  if (protocol === 'anthropic.messages') return { ...fixture(), model }
  const definitions = tools.map((tool) => ({ type: 'function', name: tool.name, parameters: tool.input_schema }))
  if (protocol === 'openai.responses')
    return {
      model,
      max_output_tokens: 256,
      input: 'Use the supplied tool.',
      tools: definitions,
      tool_choice: { type: 'function', name: 'chosen' },
    }
  return {
    model,
    max_tokens: 256,
    messages,
    tools: definitions.map(({ type, ...fn }) => ({ type, function: fn })),
    tool_choice: { type: 'function', function: { name: 'chosen' } },
  }
}

test('supported forced choices survive API and CLI assembly without adding strict', () => {
  for (const choice of [{ type: 'tool', name: 'chosen' }, { type: 'any' }]) {
    for (const strict of [undefined, false, true]) {
      const body = fixture()
      body.tool_choice = choice
      if (strict !== undefined) body.tools[0].strict = strict
      const before = structuredClone(body)
      assert.doesNotThrow(() => validateToolChoice(body))
      for (const out of [prepareAnthropicRequest(body), prepareCliHopBody(body)]) {
        assert.deepEqual(out.tool_choice, choice)
        assert.equal(out.tools[0].strict, strict)
        assert.deepEqual(out.tools[0].input_schema, schema)
      }
      assert.deepEqual(body, before)
    }
  }
})

test('worker defaults do not enable thinking when Haiku forces a tool', () => {
  for (const model of ['claude-haiku-4-5', 'claude-haiku-5-5']) {
    for (const choice of [{ type: 'tool', name: 'chosen' }, { type: 'any' }]) {
      const body = { ...fixture(), model, tool_choice: choice }
      delete body.thinking
      assert.doesNotThrow(() => validateToolChoice(body))
      for (const cragPrint of [false, true]) {
        const out = finalizeWorkerPayload({
          body: cragPrint ? body : prepareCliHopBody(body),
          cliHop: true,
          cragPrint,
          exec: { workerStatus: { runtime_variant: 'crag-v2', capabilities: ['model_directive'] } },
        }).body
        assert.deepEqual(out.thinking, { type: 'disabled' })
        assert.deepEqual(out.tool_choice, choice)
        assert.equal(out.tools[0].strict, undefined)
        assert.equal(out.crag_model?.capabilities.requires_adaptive, cragPrint ? false : undefined)
        assert.equal(
          out.crag_model?.capabilities.supports_adaptive,
          cragPrint ? model === 'claude-haiku-5-5' : undefined,
        )
      }
      assert.equal(body.thinking, undefined)
    }
  }
})

test('Haiku rejects explicit effort that would turn thinking back on with a forced tool', () => {
  assert.throws(
    () => validateToolChoice({ ...fixture(), output_config: { effort: 'xhigh' } }),
    (error) => error.status === 400 && error.body.error.code === 'tool_choice_incompatible',
  )
  assert.doesNotThrow(() => validateToolChoice({ ...fixture(), output_config: { effort: 'high' } }))
})

test('Fable uses its adaptive default without changing compatible caller tool choices', () => {
  for (const model of ['fable', 'claude-fable-5.1', 'claude-fable-5-2', 'claude-mythos-5-2']) {
    for (const thinking of [undefined, { type: 'disabled' }]) {
      const body = { ...fixture(), model, tool_choice: { type: 'auto' }, thinking }
      const before = structuredClone(body)
      assert.doesNotThrow(() => validateToolChoice(body))
      for (const out of [
        prepareAnthropicRequest(body),
        finalizeWorkerPayload({ body: prepareCliHopBody(body), cliHop: true }).body,
        finalizeWorkerPayload({
          body,
          cliHop: true,
          exec: { workerStatus: { runtime_variant: 'crag-v2', capabilities: ['model_directive'] } },
        }).body,
      ]) {
        assert.equal(out.thinking?.type, 'adaptive')
        assert.deepEqual(out.tool_choice, body.tool_choice)
        assert.equal(out.max_tokens, body.max_tokens)
        if (out.crag_model) assert.equal(out.crag_model.capabilities.requires_adaptive, true)
      }
      assert.deepEqual(body, before)
    }
  }
})

test('unsupported thinking and malformed choices fail explicitly', () => {
  for (const model of [
    'claude-opus-5-5',
    'claude-opus-5.5',
    'claude-sonnet-5-5',
    'fable',
    'claude-fable-5-2',
    'claude-mythos-5-2',
  ]) {
    const input = { ...fixture(), model }
    const before = structuredClone(input)
    assert.throws(
      () => validateToolChoice(input),
      (e) => e.status === 400 && e.body.error.code === 'tool_choice_incompatible',
    )
    assert.deepEqual(input, before)
  }
  for (const thinking of [{ type: 'enabled', budget_tokens: 1024 }, { type: 'adaptive' }]) {
    assert.throws(() => validateToolChoice({ ...fixture(), thinking }), /cannot be combined/)
  }
  assert.throws(
    () => validateToolChoice({ ...fixture(), tool_choice: { type: 'tool', name: 'missing' } }),
    /supplied tool/,
  )
  assert.throws(() => validateToolChoice({ ...fixture(), tool_choice: 'required' }), /tool_choice.type/)
  assert.doesNotThrow(() =>
    validateToolChoice({ ...fixture(), model: 'claude-opus-5-5', tool_choice: { type: 'auto' } }),
  )
  assert.doesNotThrow(() => validateToolChoice({ ...fixture(), tools: [], tool_choice: { type: 'none' } }))
})

test('opus 5 and sonnet 5 keep forced tool choice when thinking is omitted', () => {
  for (const model of ['claude-opus-5', 'claude-kin/claude-opus-5', 'claude-sonnet-5', 'claude-opus-4-8']) {
    assert.equal(getCapabilities(model).requires_adaptive, false)
    const input = { ...fixture(), model }
    delete input.thinking
    assert.doesNotThrow(() => validateToolChoice(input))
    const cleaned = prepareAnthropicRequest(input, { unofficial: true })
    assert.equal(cleaned.thinking, undefined)
    assert.deepEqual(cleaned.tool_choice, input.tool_choice)
  }
  assert.equal(getCapabilities('claude-opus-5-5').requires_adaptive, true)
})

test('stored adaptive-only flag on optional-thinking models is corrected', () => {
  const normalized = normalizePolicy({
    models: {
      'claude-opus-5': { capabilities: { requires_adaptive: true, thinking_mode: 'adaptive_only' } },
    },
  })
  assert.equal(normalized.models['claude-opus-5'].capabilities.requires_adaptive, false)
  assert.equal(normalized.models['claude-opus-5'].capabilities.thinking_mode, 'adaptive_or_enabled')
  assert.equal(normalized.models['claude-opus-5-5'].capabilities.requires_adaptive, true)
  assert.equal(normalized.models['claude-sonnet-5-5'].capabilities.requires_adaptive, true)
})

for (const protocol of ['anthropic.messages', 'openai.chat', 'openai.responses']) {
  test(`${protocol} keeps forced choice when tools are missing so validation can reject it`, () => {
    const input = protocolRequest(protocol, 'claude-haiku-5-5')
    input.tools = []
    const converted = toClaudeMessages(protocol, input).claude
    const shaped = officialMessagesBody(converted)
    assert.deepEqual(shaped.tool_choice, { type: 'tool', name: 'chosen' })
    assert.throws(
      () => validateToolChoice(shaped),
      (e) => e.status === 400 && e.body.error.code === 'invalid_tool_choice',
    )
  })

  test(`${protocol} OAuth rejects unsupported requests before admission or upstream selection`, async () => {
    const input = protocolRequest(protocol, 'claude-sonnet-5-5')
    let admissions = 0
    let selections = 0
    const response = { headersSent: false, on() {}, once() {}, off() {}, write() {}, end() {} }
    const handler = createHandleProtocol({
      json: (_res, status, body) => {
        response.status = status
        response.body = body
      },
      writeSSEHeaders() {},
      readBody: async () => input,
      requireAuth: () => true,
      cfg: {
        rewrite: { enabled: false },
        intercept: { rules: [] },
        distill: { enabled: false },
        limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000 },
        paths: { data: os.tmpdir(), project: os.tmpdir() },
      },
      requestLog: { start: () => ({ request_id: 'forced-choice-test' }), finish() {} },
      stickyRouter: {},
      accountQuota: {},
      apiKeyStore: {
        acquire: () => {
          admissions++
          return { ok: true }
        },
        release() {},
        users: { getById: () => ({ role: 'admin' }) },
      },
      apiScheduler: {
        matchEndpoints: () => {
          selections++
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
      headers: { 'user-agent': 'test-client' },
      apiKeyKind: 'managed',
      apiKeyRecord: { category: 'oauth', user_id: 'admin' },
      once() {},
      off() {},
    }
    await handler.handleProtocol(req, response, protocol, '/v1/messages')
    assert.equal(response.status, 400)
    assert.equal(response.body.error.code, 'tool_choice_incompatible')
    assert.equal(admissions, 0)
    assert.equal(selections, 0)
  })
}
