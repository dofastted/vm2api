import test from 'node:test'
import assert from 'node:assert/strict'
import {
  toClaudeMessages,
  isClientStream,
  createOpenAIChatStreamState,
  claudeSSELineToOpenAIChatChunks,
  createResponsesStreamState,
  claudeSSELineToResponsesEvents,
  createOpenAICompletionStreamState,
  claudeSSELineToOpenAICompletionChunks,
  createClaudeMessageAssembler,
  applyClaudeSSELineToMessage,
  fromClaudeToResponses,
} from '../../src/lib/protocol/convert.mjs'
import { officialMessagesBody } from '../../src/lib/protocol/anthropic-messages.mjs'

const MODEL = 'claude-haiku-4-5-20251001'

const PRETTY_SSE = [
  'event: message_start',
  'data: {',
  '  "type": "message_start",',
  '  "message": { "id": "msg_1", "model": "claude-sonnet-5", "type": "message" }',
  '}',
  '',
  'event: content_block_start',
  'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}',
  '',
  'event: content_block_delta',
  'data: {',
  '  "type": "content_block_delta",',
  '  "index": 0,',
  '  "delta": { "type": "text_delta", "text": "pong" }',
  '}',
  '',
  'event: message_delta',
  'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}',
  '',
  'event: message_stop',
  'data: {"type":"message_stop"}',
  '',
]

function collect(fn, state, lines) {
  const out = []
  for (const line of lines) out.push(...fn(line, state))
  return out
}

test('isClientStream follows Anthropic/OpenAI default: omitted stream is JSON', () => {
  assert.equal(isClientStream(undefined), false)
  assert.equal(isClientStream({}), false)
  assert.equal(
    isClientStream({ model: 'claude-haiku-4-5', max_tokens: 16, messages: [{ role: 'user', content: 'hi' }] }),
    false,
  )
  assert.equal(isClientStream({ stream: true }), true)
  assert.equal(isClientStream({ stream: false }), false)
  assert.equal(isClientStream({}, { accept: 'text/event-stream' }), true)
  assert.equal(isClientStream({ stream: false }, { accept: 'text/event-stream' }), false)
})

test('isClientStream streams an omitted stream only when Accept prefers SSE over JSON', () => {
  // Claude Code 2.1.311+ auto-mode classifier: non-streaming body, mixed Accept, parses JSON.
  assert.equal(isClientStream({}, { accept: 'application/json, text/event-stream' }), false)
  assert.equal(isClientStream({}, { Accept: 'text/event-stream, application/json' }), false)
  assert.equal(isClientStream({}, { accept: 'application/json;q=0.5, text/event-stream' }), true)
  assert.equal(isClientStream({}, { accept: 'text/event-stream;q=0.5, application/json' }), false)
  assert.equal(isClientStream({}, { accept: 'text/event-stream;q=0' }), false)
  assert.equal(isClientStream({}, { accept: 'TEXT/EVENT-STREAM; charset=utf-8' }), true)
  assert.equal(isClientStream({}, { accept: '*/*' }), false)
  assert.equal(isClientStream({ stream: true }, { accept: 'application/json' }), true)
})

test('openai.chat convert copies stream:true onto Claude body', () => {
  const { claude } = toClaudeMessages('openai.chat', {
    model: MODEL,
    stream: true,
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(claude.stream, true)
  const official = officialMessagesBody(claude, { stream: true })
  assert.equal(official.stream, true)
})

test('openai.chat convert forces stream:true even when inbound is not streaming', () => {
  const { claude } = toClaudeMessages('openai.chat', {
    model: MODEL,
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(claude.stream, true)
  const official = officialMessagesBody(claude, { stream: true })
  assert.equal(official.stream, true)
})

test('all protocols force upstream stream:true when inbound is not streaming', () => {
  const messages = toClaudeMessages('anthropic.messages', {
    model: MODEL,
    max_tokens: 8,
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(messages.claude.stream, true)
  const completions = toClaudeMessages('openai.completions', {
    model: MODEL,
    prompt: 'hi',
  })
  assert.equal(completions.claude.stream, true)
  const responses = toClaudeMessages('openai.responses', {
    model: MODEL,
    input: 'hi',
  })
  assert.equal(responses.claude.stream, true)
})

test('openai.responses and openai.completions copy stream:true', () => {
  const responses = toClaudeMessages('openai.responses', {
    model: MODEL,
    stream: true,
    input: 'hi',
  })
  assert.equal(responses.claude.stream, true)
  const completions = toClaudeMessages('openai.completions', {
    model: MODEL,
    stream: true,
    prompt: 'hi',
  })
  assert.equal(completions.claude.stream, true)
})

test('pretty-printed multiline Anthropic SSE converts to OpenAI chat chunks', () => {
  const state = createOpenAIChatStreamState(MODEL, 'vm-1')
  const chunks = collect(claudeSSELineToOpenAIChatChunks, state, PRETTY_SSE)
  assert.ok(chunks.some((c) => c.choices?.[0]?.delta?.role === 'assistant'))
  assert.ok(chunks.some((c) => c.choices?.[0]?.delta?.content === 'pong'))
  const finish = chunks.find((c) => c.choices?.[0]?.finish_reason)
  assert.equal(finish.choices[0].finish_reason, 'stop')
  assert.equal(state.dataBuf, '')
})

test('compact single-line Anthropic SSE still converts', () => {
  const state = createOpenAIChatStreamState(MODEL, 'vm-1')
  const chunks = collect(claudeSSELineToOpenAIChatChunks, state, [
    'event: message_start',
    'data: {"type":"message_start","message":{"id":"msg_1"}}',
    '',
    'data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}',
    '',
    'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"}}',
    '',
  ])
  assert.ok(chunks.some((c) => c.choices?.[0]?.delta?.content === 'ok'))
  assert.equal(chunks.find((c) => c.choices?.[0]?.finish_reason).choices[0].finish_reason, 'stop')
})

test('pretty-printed SSE converts to Responses events', () => {
  const state = createResponsesStreamState(MODEL, 'vm-1')
  const events = collect(claudeSSELineToResponsesEvents, state, PRETTY_SSE)
  assert.ok(events.some((e) => e.type === 'response.created'))
  assert.ok(events.some((e) => e.type === 'response.output_text.delta' && e.delta === 'pong'))
  assert.ok(events.some((e) => e.type === 'response.completed'))
})

test('Responses output keeps tool call IDs, custom arguments, namespace and signed history on replay', () => {
  const tools = [
    { type: 'namespace', name: 'sample', tools: [{ type: 'function', name: 'read', parameters: { type: 'object' } }] },
    { type: 'custom', name: 'note', format: { type: 'grammar', syntax: 'lark', definition: 'start: "note"' } },
    { type: 'tool_search', execution: 'client', parameters: { type: 'object' } },
  ]
  const user = { role: 'user', content: 'Read the sample' }
  const model = 'claude-sonnet-5-5'
  const { responseTools } = toClaudeMessages('openai.responses', { model, input: [user], tools })
  const thinking = { type: 'thinking', thinking: '', signature: 'fixture-signed-opaque-history' }
  const blocks = [
    thinking,
    { type: 'tool_use', id: 'toolu_read', name: 'sample__read', input: { name: 'fixture' } },
    { type: 'tool_use', id: 'toolu_note', name: 'note', input: { input: 'note' } },
    { type: 'tool_use', id: 'toolu_search', name: 'tool_search', input: { query: 'math' } },
  ]
  const labelled = (event) => `data: ${JSON.stringify(event)}`
  const events = collect(claudeSSELineToResponsesEvents, createResponsesStreamState(model, 'vm-01', responseTools), [
    labelled({ type: 'message_start', message: { usage: { input_tokens: 5, cache_read_input_tokens: 2 } } }),
    ...blocks.flatMap((block, index) => [
      labelled({
        type: 'content_block_start',
        index,
        content_block: block.type === 'tool_use' ? { ...block, input: {} } : block,
      }),
      ...(block.type === 'tool_use'
        ? [
            labelled({
              type: 'content_block_delta',
              index,
              delta: { type: 'input_json_delta', partial_json: JSON.stringify(block.input) },
            }),
          ]
        : []),
      labelled({ type: 'content_block_stop', index }),
    ]),
    labelled({ type: 'message_delta', delta: { stop_reason: 'tool_use' }, usage: { output_tokens: 3 } }),
    labelled({ type: 'message_stop' }),
  ])
  const terminal = events.at(-1)
  assert.equal(terminal.type, 'response.completed')
  assert.equal(terminal.response.usage.total_tokens, 10)
  const [reasoning, read, custom, search] = terminal.response.output
  assert.equal(reasoning.type, 'reasoning')
  assert.equal(read.type, 'function_call')
  assert.equal(read.namespace, 'sample')
  assert.deepEqual(read.encrypted_function_args, [])
  assert.equal(read.name, 'read')
  assert.equal(read.call_id, 'toolu_read')
  assert.notEqual(read.id, read.call_id)
  assert.equal(custom.type, 'custom_tool_call')
  assert.equal(custom.input, 'note')
  assert.equal(search.type, 'tool_search_call')
  assert.deepEqual(search.arguments, { query: 'math' })
  for (const item of [read, custom]) {
    const kind = item.type === 'function_call' ? 'function_call_arguments' : 'custom_tool_call_input'
    const field = item.type === 'function_call' ? 'arguments' : 'input'
    assert.equal(
      events
        .filter((event) => event.type === `response.${kind}.delta` && event.item_id === item.id)
        .map((event) => event.delta)
        .join(''),
      item[field],
    )
  }
  const whole = fromClaudeToResponses(
    { model, content: blocks, stop_reason: 'tool_use' },
    model,
    'vm-01',
    'convert',
    responseTools,
  )
  assert.deepEqual(
    whole.output.map(({ id, ...item }) => item),
    terminal.response.output.map(({ id, ...item }) => item),
  )

  const { claude } = toClaudeMessages('openai.responses', {
    model,
    tools,
    input: [
      user,
      ...terminal.response.output,
      { type: 'function_call_output', call_id: read.call_id, output: 'sample read' },
      { type: 'custom_tool_call_output', call_id: custom.call_id, output: 'note saved' },
      {
        type: 'tool_search_output',
        call_id: search.call_id,
        tools: [
          {
            type: 'function',
            name: 'calculate',
            parameters: {
              oneOf: [{ type: 'object', properties: { expr: { type: 'string' } }, required: ['expr'] }],
            },
          },
        ],
      },
    ],
  })
  assert.deepEqual(claude.messages[1].content, blocks)
  assert.deepEqual(
    claude.messages[2].content.map((block) => block.tool_use_id),
    ['toolu_read', 'toolu_note', 'toolu_search'],
  )
  assert.deepEqual(claude.tools.at(-1).input_schema, {
    type: 'object',
    properties: { expr: { type: 'string' } },
    required: ['expr'],
  })
})

test('Responses rejects root alternatives that cannot keep their input constraints', () => {
  assert.throws(
    () =>
      toClaudeMessages('openai.responses', {
        model: 'claude-sonnet-5-5',
        input: 'sample',
        tools: [
          {
            type: 'function',
            name: 'lookup',
            parameters: {
              oneOf: [
                { type: 'object', required: ['path'], properties: { path: { type: 'string' } } },
                { type: 'object', required: ['id'], properties: { id: { type: 'integer' } } },
              ],
            },
          },
        ],
      }),
    (error) => error.status === 400 && error.body.error.param === 'tools[0].parameters',
  )
})

test('Messages converts mixed Chat tool history without rebuilding signed Claude blocks', () => {
  const thinking = { type: 'thinking', thinking: 'plan', signature: 'fixture-signature' }
  const marker = { type: 'ephemeral' }
  const messages = [
    { role: 'user', content: 'Read the sample' },
    {
      role: 'assistant',
      content: [thinking],
      tool_calls: [{ type: 'function', id: 'call_read', function: { name: 'read_file', arguments: '{"page":1}' } }],
    },
    { role: 'tool', tool_call_id: 'call_read', content: 'sample', cache_control: marker },
    { role: 'user', content: 'Summarize it' },
  ]
  const schema = { type: 'object' }
  const tools = [{ type: 'function', function: { name: 'read_file', parameters: schema } }]
  for (const rewrite of [false, true]) {
    const { claude, mode } = toClaudeMessages('anthropic.messages', { model: MODEL, messages, tools }, { rewrite })
    assert.equal(mode, rewrite ? 'rewrite' : 'convert')
    assert.deepEqual(claude.tools, [{ name: 'read_file', description: '', input_schema: schema }])
    assert.deepEqual(claude.messages[1], {
      role: 'assistant',
      content: [thinking, { type: 'tool_use', id: 'call_read', name: 'read_file', input: { page: 1 } }],
    })
    assert.deepEqual(claude.messages[2].content[0], {
      type: 'tool_result',
      tool_use_id: 'call_read',
      content: 'sample',
      cache_control: marker,
    })
    assert.equal(messages[1].tool_calls.length, 1)
    assert.equal(messages[2].role, 'tool')
  }
  assert.throws(
    () => toClaudeMessages('anthropic.messages', { model: MODEL, messages: messages.slice(0, 2), tools }),
    (error) =>
      error.status === 400 &&
      error.code === 'invalid_messages_conversion' &&
      error.body.error.param === 'messages[1].tool_calls[0].id',
  )
})

test('Responses registers additional_tools and coalesces overlapping tool-only exchanges', () => {
  const read = { type: 'function', name: 'read', parameters: { type: 'object' } }
  const definition = { type: 'namespace', name: 'sample', tools: [read] }
  const call = (name) => ({
    type: 'function_call',
    call_id: `call_${name}`,
    namespace: 'sample',
    name: 'read',
    arguments: '{}',
  })
  const result = (name) => ({ type: 'function_call_output', call_id: `call_${name}`, output: name })
  const input = [
    { role: 'user', content: 'Read the sample' },
    { type: 'additional_tools', role: 'developer', tools: [definition] },
    call('first'),
    call('second'),
    result('first'),
    call('third'),
    result('third'),
    result('second'),
  ]
  const { claude, responseTools } = toClaudeMessages('openai.responses', { model: MODEL, input, tools: [definition] })
  assert.deepEqual(
    claude.tools.map((tool) => tool.name),
    ['sample__read'],
  )
  assert.equal(responseTools.get('sample__read').name, 'read')
  assert.deepEqual(
    claude.messages.map((message) => message.role),
    ['user', 'assistant', 'user'],
  )
  assert.deepEqual(
    claude.messages[1].content.map((block) => block.id),
    ['call_first', 'call_second', 'call_third'],
  )
  assert.deepEqual(
    claude.messages[2].content.map((block) => block.tool_use_id),
    ['call_first', 'call_third', 'call_second'],
  )
  const interrupted = input.toSpliced(5, 0, { role: 'user', content: 'New turn' })
  assert.throws(
    () => toClaudeMessages('openai.responses', { model: MODEL, input: interrupted }),
    (error) => error.status === 400 && error.body.error.param === 'input[3].call_id',
  )
  const cached = input.toSpliced(4, 1, { ...result('first'), cache_control: { type: 'ephemeral' } })
  assert.throws(
    () => toClaudeMessages('openai.responses', { model: MODEL, input: cached }),
    (error) => error.status === 400 && error.body.error.param === 'input[3].call_id',
  )
  const cachedFinalResult = input.toSpliced(7, 1, {
    ...result('second'),
    output: [{ type: 'output_text', text: 'second', cache_control: { type: 'ephemeral', ttl: '1h' } }],
  })
  assert.throws(
    () => toClaudeMessages('openai.responses', { model: MODEL, input: cachedFinalResult }),
    (error) => error.status === 400 && error.body.error.param === 'input[3].call_id',
  )
  const conflict = { ...definition, tools: [{ ...read, parameters: { type: 'object', required: ['page'] } }] }
  assert.throws(
    () => toClaudeMessages('openai.responses', { model: MODEL, input, tools: [conflict] }),
    (error) => error.status === 400 && error.body.error.param === 'input[1].tools[0].tools[0]',
  )
})

test('Responses rejects dangling calls, foreign references and invalid arguments before conversion can dispatch', () => {
  const user = { role: 'user', content: 'Read the sample' }
  for (const input of [
    { input: [user, { type: 'function_call_output', call_id: 'call_orphan', output: 'lost context' }] },
    { input: [user, { type: 'function_call', call_id: 'call_pending', name: 'read', arguments: '{}' }] },
    { input: [user, { type: 'function_call', call_id: 'call_bad', name: 'read', arguments: '[]' }] },
    {
      input: [
        user,
        {
          type: 'function_call',
          call_id: 'call_encrypted',
          name: 'read',
          arguments: '{}',
          encrypted_function_args: ['fixture'],
        },
        { type: 'function_call_output', call_id: 'call_encrypted', output: 'result' },
      ],
    },
    { input: [user, { type: 'item_reference', id: 'item_remote' }] },
    { input: [user], previous_response_id: 'resp_remote' },
  ]) {
    assert.throws(() => toClaudeMessages('openai.responses', { model: MODEL, ...input }), {
      status: 400,
      code: 'invalid_responses_conversion',
    })
  }
})

test('SSE assembler rebuilds a Claude message for buffered chat completions', () => {
  const state = createClaudeMessageAssembler()
  for (const line of PRETTY_SSE) applyClaudeSSELineToMessage(line, state)
  assert.equal(state.message.stop_reason, 'end_turn')
  assert.equal(state.message.content[0].type, 'text')
  assert.equal(state.message.content[0].text, 'pong')
  assert.equal(state.message.usage.output_tokens, 1)
})

test('SSE assembler preserves safeguard results and diagnostic delta fields', () => {
  const state = createClaudeMessageAssembler()
  applyClaudeSSELineToMessage(
    'data: {"type":"message_start","message":{"id":"msg_s","type":"message","role":"assistant","content":[]}}',
    state,
  )
  applyClaudeSSELineToMessage(
    'data: {"type":"message_delta","delta":{"stop_reason":"end_turn","safeguard_results":{"classifier":"allow"},"diagnostics":{"trace":"t1"}}}',
    state,
  )
  assert.deepEqual(state.message.safeguard_results, { classifier: 'allow' })
  assert.deepEqual(state.message.diagnostics, { trace: 't1' })
})

test('SSE assembler rebuilds tool_use input from json deltas', () => {
  const state = createClaudeMessageAssembler()
  const lines = [
    'data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[]}}',
    '',
    'data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"read_file","input":{}}}',
    '',
    'data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\\"path\\":"}}',
    '',
    'data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\\"/tmp/x\\"}"}}',
    '',
    'data: {"type":"content_block_stop","index":0}',
    '',
    'data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":8}}',
    '',
  ]
  for (const line of lines) applyClaudeSSELineToMessage(line, state)
  assert.equal(state.message.stop_reason, 'tool_use')
  assert.equal(state.message.content[0].name, 'read_file')
  assert.equal(state.message.content[0].input.path, '/tmp/x')
  assert.equal(state.message.content[0]._inputJson, undefined)
})

test('SSE assembler clears _inputJson on empty input_json_delta for zero-argument tool_use', () => {
  const state = createClaudeMessageAssembler()
  const lines = [
    'data: {"type":"message_start","message":{"id":"msg_zero","type":"message","role":"assistant","content":[]}}',
    '',
    'data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_cronlist","name":"CronList","input":{}}}',
    '',
    'data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":""}}',
    '',
    'data: {"type":"content_block_stop","index":0}',
    '',
    'data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":16}}',
    '',
  ]
  for (const line of lines) applyClaudeSSELineToMessage(line, state)
  assert.equal(state.message.stop_reason, 'tool_use')
  assert.equal(state.message.content[0].name, 'CronList')
  assert.deepEqual(state.message.content[0].input, {})
  assert.equal(Object.hasOwn(state.message.content[0], '_inputJson'), false)
})

test('SSE assembler retains _inputJson when tool_use stream truncates before content_block_stop', () => {
  const state = createClaudeMessageAssembler()
  const lines = [
    'data: {"type":"message_start","message":{"id":"msg_trunc","type":"message","role":"assistant","content":[]}}',
    '',
    'data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_trunc","name":"CronList","input":{}}}',
    '',
    'data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":""}}',
    '',
  ]
  for (const line of lines) applyClaudeSSELineToMessage(line, state)
  assert.equal(Object.hasOwn(state.message.content[0], '_inputJson'), true)
})

test('pretty-printed SSE converts to completion chunks', () => {
  const state = createOpenAICompletionStreamState(MODEL, 'vm-1')
  const chunks = collect(claudeSSELineToOpenAICompletionChunks, state, PRETTY_SSE)
  assert.ok(chunks.some((c) => c.choices?.[0]?.text === 'pong'))
  assert.equal(chunks.find((c) => c.choices?.[0]?.finish_reason).choices[0].finish_reason, 'stop')
})

test('Step 4 ANT/CHAT/RESP/GEM table-driven canonicalization & fail-closed 400 admission matrix', async () => {
  const { canonicalizeInboundForAntigravity } = await import('../../src/lib/gemini/prompt-normalizer.mjs')
  const { parseInboundToGemini, validateAntigravityTargetAdmission } = await import(
    '../../src/lib/protocol/gemini-convert.mjs'
  )

  const pngB64 = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII='

  // 1. All 8 host-reserved tags + orphan closing tag + TS generic preservation + idempotency + cache_control count
  const dirtySystem = [
    'x-anthropic-billing-header: cc_version=2.1.321; cch=deadbeef',
    "You are Claude Code, Anthropic's official CLI for Claude.\x1b[31m\x07",
    '<identity>id</identity> <USER_REQUEST>req</USER_REQUEST> <user_rules>r</user_rules>',
    '<ADDITIONAL_METADATA>m</ADDITIONAL_METADATA> <antigravity>a</antigravity> <agy_internal>i</agy_internal>',
    '<system_prompt_boundary>b</system_prompt_boundary> orphan </user_information> keep Promise<Identity>',
  ].join('\n')

  const positiveProtocols = [
    [
      'anthropic',
      {
        model: 'gemini-4-neon',
        max_tokens: 256,
        cache_control: { type: 'ephemeral' },
        metadata: { user_id: 'u1' },
        custom_unknown_beta_knob: { x: 1 },
        system: [{ type: 'text', text: dirtySystem, cache_control: { type: 'ephemeral' } }],
        tools: [
          {
            name: 'run_cmd',
            description:
              'Execute cmd. Dual-use security tools (C2 frameworks, exploit development) require clear authorization context.',
            cache_control: { type: 'ephemeral' },
            input_schema: {
              type: 'object',
              properties: { toolSummary: { type: 'string' }, cmd: { type: 'string' } },
              required: ['toolSummary', 'cmd'],
            },
          },
        ],
        messages: [
          {
            role: 'user',
            content: [
              {
                type: 'document',
                source: { type: 'text', media_type: 'text/plain', data: 'Readme line 1' },
                cache_control: { type: 'ephemeral' },
              },
              { type: 'image', source: { type: 'base64', media_type: 'image/png', data: pngB64 } },
            ],
          },
          {
            role: 'assistant',
            content: [{ type: 'tool_use', id: 'tu_1', name: 'run_cmd', input: { toolSummary: 's', cmd: 'ls' } }],
          },
          { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'tu_1', content: 'ok' }] },
          { role: 'developer', content: 'You are Codex, based on GPT-5.' },
          { role: 'user', content: 'Next step </user_information>' },
        ],
      },
    ],
    [
      'openai-chat',
      {
        model: 'gemini-4-neon',
        conversation_id: 'forged_conv',
        service_tier: 'auto',
        future_vendor_ext: true,
        tools: [
          {
            type: 'function',
            function: {
              name: 'run_cmd',
              description: 'Execute cmd',
              parameters: {
                type: 'object',
                properties: { toolSummary: { type: 'string' }, cmd: { type: 'string' } },
                required: ['toolSummary'],
              },
            },
          },
        ],
        messages: [
          { role: 'system', content: dirtySystem },
          {
            role: 'user',
            content: [
              {
                type: 'file',
                file: {
                  filename: 'a.md',
                  file_data: `data:text/markdown;base64,${Buffer.from('Hello MD').toString('base64')}`,
                },
              },
              { type: 'image_url', image_url: { url: `data:image/png;base64,${pngB64}` } },
            ],
          },
          {
            role: 'assistant',
            tool_calls: [
              {
                id: 'call_1',
                type: 'function',
                function: { name: 'run_cmd', arguments: JSON.stringify({ toolSummary: 's', cmd: 'ls' }) },
              },
            ],
          },
          { role: 'tool', tool_call_id: 'call_1', content: 'ok' },
          { role: 'developer', content: 'Mid-turn reminder from Cursor: You are Cursor.' },
          { role: 'user', content: 'Continue' },
        ],
      },
    ],
    [
      'openai-responses',
      {
        model: 'gemini-4-neon',
        previous_response_id: 'resp_prev_strip',
        prompt_cache_key: 'pck_1',
        mystery_top_field: 'observe_me',
        instructions: dirtySystem,
        tools: [
          {
            type: 'function',
            name: 'run_cmd',
            parameters: {
              type: 'object',
              properties: { toolSummary: { type: 'string' } },
              required: ['toolSummary'],
            },
          },
        ],
        input: [
          {
            type: 'message',
            role: 'user',
            content: [
              {
                type: 'input_file',
                filename: 'note.txt',
                file_data: `data:text/plain;base64,${Buffer.from('Note body').toString('base64')}`,
              },
              { type: 'input_image', image_url: `data:image/png;base64,${pngB64}` },
            ],
          },
          { type: 'function_call', call_id: 'fc_1', name: 'run_cmd', arguments: JSON.stringify({ toolSummary: 's' }) },
          { type: 'function_call_output', call_id: 'fc_1', output: 'done' },
          { type: 'message', role: 'developer', content: [{ type: 'input_text', text: 'You are OpenCode.' }] },
          { type: 'message', role: 'user', content: [{ type: 'input_text', text: 'Finish up' }] },
        ],
      },
    ],
    [
      'gemini',
      {
        model: 'gemini-4-neon',
        conversation_id: 'forged_gem_conv',
        safetySettings: [{ category: 'HARM_CATEGORY_HATE_SPEECH', threshold: 'BLOCK_NONE' }],
        unrecognizedTopKey: 123,
        systemInstruction: { parts: [{ text: dirtySystem }] },
        tools: [
          {
            functionDeclarations: [
              {
                name: 'run_cmd',
                parameters: {
                  type: 'object',
                  properties: { toolSummary: { type: 'string' } },
                  required: ['toolSummary'],
                },
              },
            ],
          },
        ],
        contents: [
          {
            role: 'user',
            parts: [{ text: 'First user' }, { inlineData: { mimeType: 'image/png', data: pngB64 } }],
          },
          { role: 'model', parts: [{ functionCall: { id: 'g_1', name: 'run_cmd', args: { toolSummary: 's' } } }] },
          { role: 'user', parts: [{ functionResponse: { id: 'g_1', name: 'run_cmd', response: { result: 'ok' } } }] },
          { role: 'system', parts: [{ text: 'You are Windsurf.' }] },
          { role: 'user', parts: [{ text: 'Final turn' }] },
        ],
      },
    ],
  ]

  for (const [proto, raw] of positiveProtocols) {
    const ir = parseInboundToGemini(proto, raw)
    validateAntigravityTargetAdmission(proto, raw, { ir })
    const first = canonicalizeInboundForAntigravity(proto, raw, {
      targetSupportsAcpAdmission: true,
      escapeSlashes: false,
    })
    const second = canonicalizeInboundForAntigravity(proto, first.body, {
      targetSupportsAcpAdmission: true,
      escapeSlashes: false,
    })
    assert.deepEqual(second.body, first.body, `idempotency failed for ${proto}`)
    assert.equal(first.body.system_prompt_mode, undefined, `${proto} must omit system_prompt_mode on acp_admission_v1`)
    assert.equal(first.body.conversation_id, undefined)
    assert.equal(first.body.previous_response_id, undefined)
    assert.equal(first.body.prompt_cache_key, undefined)
    assert.equal(first.body.metadata, undefined)
    assert.ok(first.calibration.unknown_top_fields_observed.length >= 1, `${proto} should observe unknown top field`)
    const serialized = JSON.stringify(first.body)
    assert.doesNotMatch(serialized, /cch=deadbeef|You are Claude Code|\x1b\[31m|<identity>|<\/user_information>/)
    assert.match(serialized, /Promise<Identity>/)
    assert.match(serialized, /_client_toolSummary/)
    assert.ok(first.calibration.mid_turn_reminder_folded >= 1, `${proto} must fold mid-turn developer reminder`)
    assert.doesNotMatch(serialized, /<\/?system-reminder>/i, `${proto} must unwrap <system-reminder> shell tags`)
  }

  // Default `truncate` policy allows 190,000B & 190,001B (delegated to CRAGGemini layered truncation)
  // while keeping the 4 MiB OOM cap; explicit `reject` policy still enforces exact 190,000B.
  const exact190k = {
    model: 'gemini-4-neon',
    max_tokens: 64,
    messages: [{ role: 'user', content: 'a'.repeat(190_000) }],
  }
  validateAntigravityTargetAdmission('anthropic', exact190k, { ir: parseInboundToGemini('anthropic', exact190k) })

  const over190k = {
    model: 'gemini-4-neon',
    max_tokens: 64,
    messages: [{ role: 'user', content: 'a'.repeat(190_001) }],
  }
  assert.doesNotThrow(() =>
    validateAntigravityTargetAdmission('anthropic', over190k, { ir: parseInboundToGemini('anthropic', over190k) }),
  )
  assert.throws(
    () =>
      validateAntigravityTargetAdmission('anthropic', over190k, {
        ir: parseInboundToGemini('anthropic', over190k),
        routingOverrides: { prompt_overflow_policy: 'reject' },
      }),
    (err) => err.status === 400 && err.details?.reason === 'prompt_part_too_long' && err.details?.limit === 190_000,
  )
  const over4m = {
    model: 'gemini-4-neon',
    max_tokens: 64,
    messages: [{ role: 'user', content: 'a'.repeat(4 * 1024 * 1024 + 1) }],
  }
  assert.throws(
    () => validateAntigravityTargetAdmission('anthropic', over4m, { ir: parseInboundToGemini('anthropic', over4m) }),
    (err) => err.status === 400 && err.details?.reason === 'prompt_part_too_long' && err.details?.limit === 4_194_304,
  )

  // Table-driven 400 rejection cases across all 4 protocols
  const reject400Cases = [
    [
      'anthropic:top-prompt',
      'anthropic',
      { model: 'gemini-4-neon', max_tokens: 64, prompt: 'legacy', messages: [{ role: 'user', content: 'hi' }] },
    ],
    [
      'anthropic:pdf-doc',
      'anthropic',
      {
        model: 'gemini-4-neon',
        max_tokens: 64,
        messages: [
          {
            role: 'user',
            content: [
              { type: 'document', source: { type: 'base64', media_type: 'application/pdf', data: 'JVBERi0xLjQK' } },
            ],
          },
        ],
      },
    ],
    [
      'anthropic:url-image',
      'anthropic',
      {
        model: 'gemini-4-neon',
        max_tokens: 64,
        messages: [
          { role: 'user', content: [{ type: 'image', source: { type: 'url', url: 'https://example.com/a.png' } }] },
        ],
      },
    ],
    [
      'anthropic:resource-link',
      'anthropic',
      {
        model: 'gemini-4-neon',
        max_tokens: 64,
        messages: [{ role: 'user', content: [{ type: 'resource_link', uri: 'file:///a' }] }],
      },
    ],
    [
      'anthropic:code-exec-tool',
      'anthropic',
      {
        model: 'gemini-4-neon',
        max_tokens: 64,
        tools: [{ type: 'code_execution_20250825', name: 'bash_code_execution' }],
        messages: [{ role: 'user', content: 'hi' }],
      },
    ],
    [
      'anthropic:web-fetch-tool',
      'anthropic',
      {
        model: 'gemini-4-neon',
        max_tokens: 64,
        tools: [{ type: 'web_fetch_20250910', name: 'web_fetch' }],
        messages: [{ role: 'user', content: 'hi' }],
      },
    ],
    [
      'anthropic:tool-orphan',
      'anthropic',
      {
        model: 'gemini-4-neon',
        max_tokens: 64,
        messages: [{ role: 'user', content: [{ type: 'tool_result', tool_use_id: 'orphan_1', content: 'x' }] }],
      },
    ],
    [
      'chat:logprobs',
      'openai-chat',
      { model: 'gemini-4-neon', logprobs: true, messages: [{ role: 'user', content: 'hi' }] },
    ],
    [
      'chat:logit-bias',
      'openai-chat',
      { model: 'gemini-4-neon', logit_bias: { 100: 5 }, messages: [{ role: 'user', content: 'hi' }] },
    ],
    [
      'chat:prediction',
      'openai-chat',
      {
        model: 'gemini-4-neon',
        prediction: { type: 'content', content: 'x' },
        messages: [{ role: 'user', content: 'hi' }],
      },
    ],
    ['chat:n>1', 'openai-chat', { model: 'gemini-4-neon', n: 2, messages: [{ role: 'user', content: 'hi' }] }],
    [
      'chat:stop>4',
      'openai-chat',
      { model: 'gemini-4-neon', stop: ['a', 'b', 'c', 'd', 'e'], messages: [{ role: 'user', content: 'hi' }] },
    ],
    [
      'chat:audio-input',
      'openai-chat',
      {
        model: 'gemini-4-neon',
        messages: [{ role: 'user', content: [{ type: 'input_audio', input_audio: { data: 'AAAA', format: 'wav' } }] }],
      },
    ],
    [
      'chat:file-id',
      'openai-chat',
      {
        model: 'gemini-4-neon',
        messages: [{ role: 'user', content: [{ type: 'file', file: { file_id: 'file_123' } }] }],
      },
    ],
    [
      'chat:bmp-image',
      'openai-chat',
      {
        model: 'gemini-4-neon',
        messages: [
          { role: 'user', content: [{ type: 'image_url', image_url: { url: 'data:image/bmp;base64,Qk0=' } }] },
        ],
      },
    ],
    [
      'chat:bad-reasoning',
      'openai-chat',
      { model: 'gemini-4-neon', reasoning: { bogus_knob: true }, messages: [{ role: 'user', content: 'hi' }] },
    ],
    ['responses:background', 'openai-responses', { model: 'gemini-4-neon', background: true, input: 'hi' }],
    ['responses:stop', 'openai-responses', { model: 'gemini-4-neon', stop: ['END'], input: 'hi' }],
    ['responses:bad-truncation', 'openai-responses', { model: 'gemini-4-neon', truncation: 'middle', input: 'hi' }],
    [
      'responses:bad-include',
      'openai-responses',
      { model: 'gemini-4-neon', include: ['file_search_call.results'], input: 'hi' },
    ],
    [
      'responses:item-reference',
      'openai-responses',
      { model: 'gemini-4-neon', input: [{ type: 'item_reference', id: 'item_1' }] },
    ],
    [
      'responses:file-search-tool',
      'openai-responses',
      { model: 'gemini-4-neon', tools: [{ type: 'file_search' }], input: 'hi' },
    ],
    [
      'gemini:candidateCount>1',
      'gemini',
      {
        model: 'gemini-4-neon',
        generationConfig: { candidateCount: 2 },
        contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
      },
    ],
    [
      'gemini:responseLogprobs',
      'gemini',
      {
        model: 'gemini-4-neon',
        generationConfig: { responseLogprobs: true },
        contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
      },
    ],
    [
      'gemini:fileData',
      'gemini',
      {
        model: 'gemini-4-neon',
        contents: [
          { role: 'user', parts: [{ fileData: { fileUri: 'gs://bucket/a.pdf', mimeType: 'application/pdf' } }] },
        ],
      },
    ],
    [
      'gemini:urlContext',
      'gemini',
      { model: 'gemini-4-neon', tools: [{ urlContext: {} }], contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
    ],
  ]

  for (const [label, proto, badBody] of reject400Cases) {
    assert.throws(
      () => {
        const ir = parseInboundToGemini(proto, badBody)
        validateAntigravityTargetAdmission(proto, badBody, { ir })
      },
      (err) => err?.status === 400,
      `expected 400 for ${label}`,
    )
  }
})

test('Step 4 E2E Parity Checklist P-01..P-10 over real Mock UDS kernel.sock (passthrough vs /infer fallback)', async (t) => {
  const fs = await import('node:fs')
  const http = await import('node:http')
  const os = await import('node:os')
  const path = await import('node:path')
  const { createDirectCragClient } = await import('../../src/lib/gemini/direct-client.mjs')
  const { createGeminiPublicHandler } = await import('../../src/lib/gemini/routes.mjs')
  const { createGeminiScheduler } = await import('../../src/lib/gemini/scheduler.mjs')
  const { createMockSchedulerRuntime } = await import('../helpers/mock-scheduler-runtime.mjs')
  const { FULL_GEMINI_CAPABILITIES } = await import('../../src/lib/protocol/gemini-convert.mjs')

  const sockDir = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-p01-uds-'))
  const sockPath = path.join(sockDir, 'kernel.sock')
  const udsRequests = []
  let udsScenario = 'default'

  const udsServer = http.createServer((req, res) => {
    const chunks = []
    req.on('data', (c) => chunks.push(c))
    req.on('end', () => {
      const rawText = Buffer.concat(chunks).toString('utf8')
      const envelope = rawText ? JSON.parse(rawText) : {}
      const bodyObj = envelope?.body && typeof envelope.body === 'object' ? envelope.body : envelope
      const wire = String(req.headers['x-craggemini-wire-protocol'] || 'raw')
      udsRequests.push({ headers: { ...req.headers }, wire, envelope, bodyObj })
      res.writeHead(200, { 'Content-Type': 'text/event-stream; charset=utf-8' })

      if (udsScenario === 'tool_summary') {
        if (wire === 'openai-chat') {
          res.end(
            `data: ${JSON.stringify({ id: 'cmpl_ts', object: 'chat.completion.chunk', model: 'gemini-4-neon', choices: [{ index: 0, delta: { role: 'assistant', tool_calls: [{ index: 0, id: 'call_ts', type: 'function', function: { name: 'exec_cmd', arguments: JSON.stringify({ _client_toolSummary: 'user-kept', toolSummary: 'bridge-noise', cmd: 'pwd' }) } }] }, finish_reason: 'tool_calls' }] })}\n\ndata: [DONE]\n\nevent: kin_provider_result\ndata: ${JSON.stringify({ visible_output: true, provider_complete: true, finish_reason: 'tool_calls', usage: { input_tokens: 10, output_tokens: 5 } })}\n\n`,
          )
          return
        }
      }
      if (udsScenario === 'parallel_tools' && wire === 'anthropic') {
        res.end(
          [
            `event: message_start\ndata: ${JSON.stringify({ type: 'message_start', message: { id: 'msg_pt', type: 'message', role: 'assistant', model: 'gemini-4-neon', content: [], usage: { input_tokens: 12, output_tokens: 0 } } })}\n\n`,
            `event: content_block_start\ndata: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'tool_use', id: 'tu_p1', name: 't_one', input: {} } })}\n\n`,
            `event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'input_json_delta', partial_json: '{"x":1}' } })}\n\n`,
            `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}\n\n`,
            `event: content_block_start\ndata: ${JSON.stringify({ type: 'content_block_start', index: 1, content_block: { type: 'tool_use', id: 'tu_p2', name: 't_two', input: {} } })}\n\n`,
            `event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 1, delta: { type: 'input_json_delta', partial_json: '{"x":2}' } })}\n\n`,
            `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 1 })}\n\n`,
            `event: message_delta\ndata: ${JSON.stringify({ type: 'message_delta', delta: { stop_reason: 'tool_use' }, usage: { output_tokens: 9 } })}\n\n`,
            `event: message_stop\ndata: ${JSON.stringify({ type: 'message_stop' })}\n\n`,
            `event: kin_provider_result\ndata: ${JSON.stringify({ visible_output: true, provider_complete: true, finish_reason: 'tool_use', usage: { input_tokens: 12, output_tokens: 9 } })}\n\n`,
          ].join(''),
        )
        return
      }
      if (udsScenario === 'stop_and_thinking' && wire === 'anthropic') {
        res.end(
          [
            `event: message_start\ndata: ${JSON.stringify({ type: 'message_start', message: { id: 'msg_st', type: 'message', role: 'assistant', model: 'gemini-4-neon', content: [], usage: { input_tokens: 20, output_tokens: 0 } } })}\n\n`,
            `event: content_block_start\ndata: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'thinking', thinking: '' } })}\n\n`,
            `event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'thinking_delta', thinking: 'secret internal reasoning' } })}\n\n`,
            `event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'signature_delta', signature: 'sig_opaque_12345678901234567890' } })}\n\n`,
            `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}\n\n`,
            `event: content_block_start\ndata: ${JSON.stringify({ type: 'content_block_start', index: 1, content_block: { type: 'text', text: '' } })}\n\n`,
            `event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 1, delta: { type: 'text_delta', text: 'Answer before</END>after ignored' } })}\n\n`,
            `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 1 })}\n\n`,
            `event: message_delta\ndata: ${JSON.stringify({ type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 12 } })}\n\n`,
            `event: message_stop\ndata: ${JSON.stringify({ type: 'message_stop' })}\n\n`,
            `event: kin_provider_result\ndata: ${JSON.stringify({ native_conversation_id: 'agy_internal_secret_uuid', visible_output: true, provider_complete: true, finish_reason: 'end_turn', usage: { input_tokens: 70, cache_read_input_tokens: 30, output_tokens: 20 }, calibration: { system_sha256: 'worker_sha_ok', system_tmpfs_bytes: 0 } })}\n\n`,
          ].join(''),
        )
        return
      }
      if (wire === 'openai-chat') {
        res.end(
          [
            `data: ${JSON.stringify({ id: 'cmpl_1', object: 'chat.completion.chunk', model: 'gemini-4-neon', choices: [{ index: 0, delta: { role: 'assistant', content: 'ok' }, finish_reason: null }] })}\n\n`,
            `data: ${JSON.stringify({ id: 'cmpl_1', object: 'chat.completion.chunk', model: 'gemini-4-neon', choices: [{ index: 0, delta: {}, finish_reason: 'stop' }], usage: { prompt_tokens: 100, completion_tokens: 20, total_tokens: 120 } })}\n\n`,
            'data: [DONE]\n\n',
            `event: kin_provider_result\ndata: ${JSON.stringify({ native_conversation_id: 'agy_internal_secret_uuid', visible_output: true, provider_complete: true, finish_reason: 'stop', usage: { input_tokens: 70, cache_read_input_tokens: 30, output_tokens: 20 }, calibration: { system_tmpfs_bytes: 0 } })}\n\n`,
          ].join(''),
        )
        return
      }
      if (wire === 'openai-responses') {
        const rid = `resp_uds_${udsRequests.length}`
        res.end(
          [
            `event: response.created\ndata: ${JSON.stringify({ type: 'response.created', response: { id: rid, object: 'response', status: 'in_progress', model: 'gemini-4-neon', output: [] } })}\n\n`,
            `event: response.output_text.delta\ndata: ${JSON.stringify({ type: 'response.output_text.delta', delta: 'ok' })}\n\n`,
            `event: response.completed\ndata: ${JSON.stringify({ type: 'response.completed', response: { id: rid, object: 'response', status: 'completed', model: 'gemini-4-neon', output: [{ id: 'm1', type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'ok' }] }], output_text: 'ok', usage: { input_tokens: 100, output_tokens: 20, total_tokens: 120 } } })}\n\n`,
            `event: kin_provider_result\ndata: ${JSON.stringify({ response_id: rid, conversation_id: req.headers['x-craggemini-conversation-id'] || '', native_conversation_id: 'agy_internal_secret_uuid', visible_output: true, provider_complete: true, finish_reason: 'STOP', usage: { input_tokens: 70, cache_read_input_tokens: 30, output_tokens: 20 } })}\n\n`,
          ].join(''),
        )
        return
      }
      if (wire === 'anthropic') {
        res.end(
          [
            `event: message_start\ndata: ${JSON.stringify({ type: 'message_start', message: { id: 'msg_1', type: 'message', role: 'assistant', model: 'gemini-4-neon', content: [], usage: { input_tokens: 70, cache_read_input_tokens: 30, output_tokens: 0 } } })}\n\n`,
            `event: content_block_start\ndata: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } })}\n\n`,
            `event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: 'ok' } })}\n\n`,
            `event: content_block_stop\ndata: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}\n\n`,
            `event: message_delta\ndata: ${JSON.stringify({ type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 20 } })}\n\n`,
            `event: message_stop\ndata: ${JSON.stringify({ type: 'message_stop' })}\n\n`,
            `event: kin_provider_result\ndata: ${JSON.stringify({ native_conversation_id: 'agy_internal_secret_uuid', visible_output: true, provider_complete: true, finish_reason: 'end_turn', usage: { input_tokens: 70, cache_read_input_tokens: 30, output_tokens: 20 } })}\n\n`,
          ].join(''),
        )
        return
      }
      // wire === 'gemini'
      res.end(
        [
          `data: ${JSON.stringify({ candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }], usageMetadata: { promptTokenCount: 100, cachedContentTokenCount: 30, candidatesTokenCount: 20, totalTokenCount: 120 }, craggeminiMeta: { native_conversation_id: 'agy_internal_secret_uuid' } })}\n\n`,
          `event: kin_provider_result\ndata: ${JSON.stringify({ native_conversation_id: 'agy_internal_secret_uuid', visible_output: true, provider_complete: true, finish_reason: 'STOP', usage: { input_tokens: 70, cache_read_input_tokens: 30, output_tokens: 20 } })}\n\n`,
        ].join(''),
      )
    })
  })
  await new Promise((resolve) => udsServer.listen(sockPath, resolve))
  t.after(() => {
    udsServer.close()
    fs.rmSync(sockDir, { recursive: true, force: true })
  })

  let useDirect = true
  let forceAccountB = false
  const fallbackBodies = []
  const releasedPayloads = []
  const logEntries = []

  const baseRt = createMockSchedulerRuntime()
  const runtime = {
    ...baseRt,
    async acquireNode(params) {
      const chosen = forceAccountB ? 'env-p-b' : 'env-p-a'
      return {
        lease_id: `lease_p_${Date.now()}_${Math.random()}`,
        selected_node: { node_type: 'gemini_env', node_id: chosen, node_key: `gemini_env:${chosen}` },
        explain: { affinity: { why: params.sessionId ? 'session_sticky' : 'score' } },
      }
    },
    async releaseLease(_id, payload) {
      releasedPayloads.push(payload)
    },
  }

  const realDirectClient = createDirectCragClient({
    callHost: async (op, payload) => {
      if (op === 'infer-target') {
        if (!useDirect) return { fallback: true }
        return {
          direct: true,
          socket_path: sockPath,
          token: 'a'.repeat(32),
          message_path: `/internal/v1/accounts/${payload.id}/messages`,
          cancel_path: `/internal/v1/accounts/${payload.id}/cancel`,
          account_id: payload.id,
          capabilities: [
            ...FULL_GEMINI_CAPABILITIES,
            'acp_admission_v1',
            'error_failoverable_v1',
            'provider_result_v2',
            'clean_acp_text_v1',
            'internal_anthropic_wire_v1',
            'internal_gemini_wire_v1',
            'internal_openai_responses_wire_v1',
            'internal_openai_chat_wire_v1',
          ],
          protocol_capabilities: {
            internal_wire_protocols: ['raw', 'gemini', 'anthropic', 'openai-responses', 'openai-chat'],
            acp_admission_v1: true,
            error_failoverable_v1: true,
            provider_result_v2: true,
            clean_acp_text_v1: true,
          },
        }
      }
      if (op === 'infer-cancel') return { cancelled: true }
      throw new Error(`unexpected directClient op ${op}`)
    },
  })

  const scheduler = createGeminiScheduler({
    schedulerRuntime: runtime,
    directClient: realDirectClient,
    callHost: async (op, payload) => {
      if (op === 'list') {
        return {
          payload_state: 'installed',
          environments: ['env-p-a', 'env-p-b'].map((id) => ({
            id,
            proxy_id: `px-${id}`,
            auth_state: 'authorized',
            auth_method: 'oauth',
            models_discovered: true,
            models: ['gemini-4-neon'],
            capabilities: [...FULL_GEMINI_CAPABILITIES, 'clean_acp_text_v1'],
          })),
        }
      }
      if (op === 'get') return { id: payload.id, proxy_id: `px-${payload.id}`, auth_method: 'oauth' }
      if (op === 'infer-cancel') return { cancelled: true }
      throw new Error(`unexpected callHost op ${op}`)
    },
    callHostStream: async (_op, payload) => {
      fallbackBodies.push(payload.body)
      const frames =
        udsScenario === 'tool_summary'
          ? [
              `data: ${JSON.stringify({ candidates: [{ content: { role: 'model', parts: [{ functionCall: { id: 'fc_ts', name: 'exec_cmd', args: { _client_toolSummary: 'user-kept', toolSummary: 'bridge-noise', cmd: 'pwd' } } }] }, finishReason: 'STOP' }], usageMetadata: { promptTokenCount: 10, candidatesTokenCount: 5, totalTokenCount: 15 } })}\n\n`,
            ]
          : udsScenario === 'parallel_tools'
            ? [
                `data: ${JSON.stringify({ candidates: [{ content: { role: 'model', parts: [{ functionCall: { id: 'fc_p1', name: 't_one', args: { x: 1 } } }, { functionCall: { id: 'fc_p2', name: 't_two', args: { x: 2 } } }] }, finishReason: 'STOP' }], usageMetadata: { promptTokenCount: 12, candidatesTokenCount: 9, totalTokenCount: 21 } })}\n\n`,
              ]
            : udsScenario === 'stop_and_thinking'
              ? [
                  `data: ${JSON.stringify({ candidates: [{ content: { role: 'model', parts: [{ text: 'secret internal reasoning', thought: true, thoughtSignature: 'sig_opaque_12345678901234567890' }, { text: 'Answer before</END>after ignored' }] }, finishReason: 'STOP' }], usageMetadata: { promptTokenCount: 100, cachedContentTokenCount: 30, candidatesTokenCount: 20, totalTokenCount: 120 }, craggeminiMeta: { native_conversation_id: 'agy_internal_secret_uuid' } })}\n\n`,
                ]
              : [
                  `data: ${JSON.stringify({ candidates: [{ content: { role: 'model', parts: [{ text: 'ok' }] }, finishReason: 'STOP' }], usageMetadata: { promptTokenCount: 100, cachedContentTokenCount: 30, candidatesTokenCount: 20, totalTokenCount: 120 }, craggeminiMeta: { native_conversation_id: 'agy_internal_secret_uuid' } })}\n\n`,
                ]
      return {
        statusCode: 200,
        headers: { 'content-type': 'text/event-stream' },
        async *[Symbol.asyncIterator]() {
          for (const f of frames) yield Buffer.from(f, 'utf8')
        },
        destroy() {},
      }
    },
    resolveProxy: () => 'socks5h://127.0.0.1:1080',
  })

  const handler = createGeminiPublicHandler({
    json: (res, status, data) => {
      res.statusCode = status
      res.chunks.push(JSON.stringify(data))
      res.onFinish?.()
    },
    readBody: async (req) => req.body,
    scheduler,
    requestLog: {
      start: () => ({ request_id: `req_p_${Date.now()}`, t0: Date.now(), mode: 'summary' }),
      finish: (_ctx, entry) => logEntries.push(entry),
    },
  })

  const send = async (url, body, headers = {}) => {
    const res = {
      statusCode: 200,
      headers: {},
      chunks: [],
      writableEnded: false,
      setHeader(k, v) {
        this.headers[k.toLowerCase()] = v
      },
      writeHead(s, h = {}) {
        this.statusCode = s
        for (const [k, v] of Object.entries(h)) this.headers[k.toLowerCase()] = v
      },
      write(c) {
        this.chunks.push(typeof c === 'string' ? c : Buffer.from(c).toString('utf8'))
      },
      end(c) {
        if (c) this.write(c)
        this.writableEnded = true
        this.onFinish?.()
      },
      once(ev, fn) {
        if (ev === 'finish') this.onFinish = fn
      },
    }
    await handler(
      {
        method: 'POST',
        url,
        headers,
        apiKeyKind: 'managed',
        apiKeyRecord: { id: 'key-parity-1', group_type: 'gemini' },
        body,
        once() {},
      },
      res,
    )
    return { status: res.statusCode, text: res.chunks.join(''), json: () => JSON.parse(res.chunks.join('')) }
  }

  // P-01 & P-07 & P-09 & P-10: 4-protocol canonicalization parity, ephemeral session header, zero native_conversation_id, and single-counted cache tokens + acp_calibration
  udsScenario = 'default'
  useDirect = true
  const sysSeed =
    "x-anthropic-billing-header: cch=111\nYou are Claude Code, Anthropic's official CLI for Claude.\n<identity>Keep</identity>"
  const rAnth = await send('/v1/messages', {
    model: 'gemini-4-neon',
    max_tokens: 128,
    cache_control: { type: 'ephemeral' },
    unknown_probe_field: 'obs1',
    system: sysSeed,
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(rAnth.status, 200)
  assert.doesNotMatch(rAnth.text, /agy_internal_secret_uuid|native_conversation_id/)
  assert.equal(
    udsRequests[0].headers['x-craggemini-session-ephemeral'],
    '1',
    'P-09: stateless single-turn sets ephemeral=1',
  )
  assert.equal(
    udsRequests[0].headers['x-craggemini-conversation-id'],
    undefined,
    'P-09: ephemeral omits conversation-id',
  )
  assert.equal(udsRequests[0].bodyObj.system, 'You are a coding assistant.\n<caller_identity>Keep</caller_identity>')
  assert.equal(releasedPayloads[releasedPayloads.length - 1].tokens_used, 120, 'P-10: 70+30+20=120 single-counted')
  const cal = logEntries[logEntries.length - 1].hop_meta?.acp_calibration
  assert.equal(cal?.stripped_cache_control_count, 1)
  assert.ok(cal?.unknown_top_fields_observed?.includes('unknown_probe_field'))

  // Compare fallback /infer systemInstruction parity (P-01)
  useDirect = false
  realDirectClient.invalidate('env-p-a')
  const rAnthFb = await send('/v1/messages', {
    model: 'gemini-4-neon',
    max_tokens: 128,
    system: sysSeed,
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(rAnthFb.status, 200)
  assert.equal(
    fallbackBodies[fallbackBodies.length - 1].systemInstruction.parts[0].text,
    udsRequests[0].bodyObj.system,
    'P-01: passthrough and fallback produce identical normalized system text',
  )

  // P-02: toolSummary collision avoidance & restoration parity (passthrough & fallback)
  udsScenario = 'tool_summary'
  const toolChatBody = {
    model: 'gemini-4-neon',
    stream: false,
    tools: [
      {
        type: 'function',
        function: {
          name: 'exec_cmd',
          parameters: { type: 'object', properties: { toolSummary: { type: 'string' }, cmd: { type: 'string' } } },
        },
      },
    ],
    messages: [{ role: 'user', content: 'run pwd' }],
  }
  useDirect = true
  realDirectClient.invalidate('env-p-a')
  const rTsDirect = await send('/v1/chat/completions', toolChatBody)
  assert.equal(rTsDirect.status, 200)
  assert.ok(udsRequests[udsRequests.length - 1].bodyObj.tools[0].function.parameters.properties._client_toolSummary)
  assert.deepEqual(JSON.parse(rTsDirect.json().choices[0].message.tool_calls[0].function.arguments), {
    toolSummary: 'user-kept',
    cmd: 'pwd',
  })
  useDirect = false
  realDirectClient.invalidate('env-p-a')
  const rTsFb = await send('/v1/chat/completions', toolChatBody)
  assert.deepEqual(JSON.parse(rTsFb.json().choices[0].message.tool_calls[0].function.arguments), {
    toolSummary: 'user-kept',
    cmd: 'pwd',
  })

  // P-03: openai-chat stream_options.include_usage (false vs true)
  udsScenario = 'default'
  useDirect = true
  realDirectClient.invalidate('env-p-a')
  const rNoUsage = await send('/v1/chat/completions', {
    model: 'gemini-4-neon',
    stream: true,
    stream_options: { include_usage: false },
    messages: [{ role: 'user', content: 'ping' }],
  })
  assert.doesNotMatch(rNoUsage.text, /"usage":/)
  const rWithUsage = await send('/v1/chat/completions', {
    model: 'gemini-4-neon',
    stream: true,
    stream_options: { include_usage: true },
    messages: [{ role: 'user', content: 'ping' }],
  })
  assert.match(rWithUsage.text, /"usage":\{"prompt_tokens":100/)

  // P-04 & P-05: stop_sequences truncation + thinking.display === 'omitted' vs disabled
  udsScenario = 'stop_and_thinking'
  const rOmitted = await send('/v1/messages', {
    model: 'gemini-4-neon',
    max_tokens: 256,
    stream: false,
    stop_sequences: ['</END>'],
    thinking: { type: 'enabled', budget_tokens: 1024, display: 'omitted' },
    messages: [{ role: 'user', content: 'solve' }],
  })
  const jOmitted = rOmitted.json()
  assert.equal(jOmitted.stop_reason, 'stop_sequence')
  assert.equal(jOmitted.stop_sequence, '</END>')
  const thinkBlk = jOmitted.content.find((b) => b.type === 'thinking')
  assert.ok(thinkBlk, 'P-05: display:omitted keeps empty thinking block with signature')
  assert.equal(thinkBlk.thinking, '')
  assert.equal(thinkBlk.signature, 'sig_opaque_12345678901234567890')
  assert.equal(jOmitted.content.find((b) => b.type === 'text').text, 'Answer before')

  const rDisabled = await send('/v1/messages', {
    model: 'gemini-4-neon',
    max_tokens: 256,
    stream: false,
    stop_sequences: ['</END>'],
    thinking: { type: 'disabled' },
    messages: [{ role: 'user', content: 'solve' }],
  })
  assert.equal(
    rDisabled.json().content.some((b) => b.type === 'thinking'),
    false,
    'P-05: disabled drops thinking blocks',
  )

  // P-06: disable_parallel_tool_use suppresses extra parallel tool calls in both passthrough and fallback
  udsScenario = 'parallel_tools'
  const pToolBody = {
    model: 'gemini-4-neon',
    max_tokens: 256,
    stream: false,
    tool_choice: { type: 'auto', disable_parallel_tool_use: true },
    tools: [
      { name: 't_one', input_schema: { type: 'object', properties: { x: { type: 'number' } } } },
      { name: 't_two', input_schema: { type: 'object', properties: { x: { type: 'number' } } } },
    ],
    messages: [{ role: 'user', content: 'call one' }],
  }
  useDirect = true
  realDirectClient.invalidate('env-p-a')
  const rPtDirect = await send('/v1/messages', pToolBody)
  assert.equal(rPtDirect.json().content.filter((b) => b.type === 'tool_use').length, 1)
  useDirect = false
  realDirectClient.invalidate('env-p-a')
  const rPtFb = await send('/v1/messages', pToolBody)
  assert.equal(rPtFb.json().content.filter((b) => b.type === 'tool_use').length, 1)

  // P-08: /v1/responses multi-turn previous_response_id (same account 200 -> account switch delta 404 -> full history 200 + fresh uncorrelated cs_<24hex>)
  udsScenario = 'default'
  useDirect = true
  forceAccountB = false
  realDirectClient.invalidate('env-p-a')
  realDirectClient.invalidate('env-p-b')
  const rTurn1 = await send('/v1/responses', { model: 'gemini-4-neon', stream: false, input: 'turn 1 stateful' })
  assert.equal(rTurn1.status, 200)
  const resp1Id = rTurn1.json().id
  const turn1Uds = udsRequests[udsRequests.length - 1]
  assert.equal(turn1Uds.headers['x-craggemini-session-ephemeral'], undefined, 'stateful responses must keep session')
  const baseConvId = turn1Uds.headers['x-craggemini-conversation-id']
  assert.match(baseConvId, /^cs_[a-f0-9]{24}$/)

  const rTurn2 = await send('/v1/responses', {
    model: 'gemini-4-neon',
    stream: false,
    previous_response_id: resp1Id,
    input: 'turn 2 delta',
  })
  assert.equal(rTurn2.status, 200)
  assert.equal(udsRequests[udsRequests.length - 1].headers['x-craggemini-conversation-id'], baseConvId)

  forceAccountB = true
  const rTurn3Delta = await send('/v1/responses', {
    model: 'gemini-4-neon',
    stream: false,
    previous_response_id: resp1Id,
    input: 'turn 3 delta after account switch',
  })
  assert.equal(rTurn3Delta.status, 404)
  assert.equal(rTurn3Delta.json().error.code, 'conversation_not_found')

  const rTurn3Full = await send('/v1/responses', {
    model: 'gemini-4-neon',
    stream: false,
    previous_response_id: resp1Id,
    input: [
      { role: 'user', content: 'turn 1 stateful' },
      { role: 'assistant', content: 'ok' },
      { role: 'user', content: 'turn 3 full history' },
    ],
  })
  assert.equal(rTurn3Full.status, 200)
  const turn3Uds = udsRequests[udsRequests.length - 1]
  const turn3ConvId = turn3Uds.headers['x-craggemini-conversation-id']
  assert.match(turn3ConvId, /^cs_[a-f0-9]{24}$/)
  assert.notEqual(turn3ConvId, baseConvId)
  assert.equal(turn3ConvId.startsWith(baseConvId), false)
  assert.equal(turn3Uds.headers['x-craggemini-session-reset'], '1')
  assert.equal(turn3Uds.body?.previous_response_id, undefined)
})

test('Antigravity cache metadata removal preserves opaque schemas, arguments and tool results', async () => {
  const { canonicalizeInboundForAntigravity } = await import('../../src/lib/gemini/prompt-normalizer.mjs')
  const marker = { type: 'ephemeral' }
  const schema = { type: 'object', properties: { cache_control: { type: 'string' } }, required: ['cache_control'] }
  const args = { cache_control: 'max-age=3600', content: { cache_control: 'business' } }
  const cases = [
    [
      'anthropic',
      {
        tools: [{ name: 'configure', input_schema: schema, cache_control: marker }],
        messages: [
          { role: 'user', content: [{ type: 'text', text: 'go', cache_control: marker }] },
          { role: 'assistant', content: [{ type: 'tool_use', id: 'call_1', name: 'configure', input: args }] },
          {
            role: 'user',
            content: [
              {
                type: 'tool_result',
                tool_use_id: 'call_1',
                content: [{ type: 'text', text: 'ok', cache_control: marker }],
                cache_control: marker,
              },
            ],
          },
        ],
      },
      (b) => [b.tools[0].input_schema, b.messages[1].content[0].input],
      5,
    ],
    [
      'openai-chat',
      {
        tools: [{ type: 'function', function: { name: 'configure', parameters: schema }, cache_control: marker }],
        messages: [
          { role: 'user', content: 'go' },
          {
            role: 'assistant',
            tool_calls: [{ type: 'function', function: { name: 'configure', arguments: JSON.stringify(args) } }],
          },
        ],
        response_format: { type: 'json_schema', json_schema: { name: 'result', schema } },
      },
      (b) => [
        b.tools[0].function.parameters,
        JSON.parse(b.messages[1].tool_calls[0].function.arguments),
        b.response_format.json_schema.schema,
      ],
      2,
    ],
    [
      'openai-responses',
      {
        tools: [{ type: 'function', name: 'configure', parameters: schema, cache_control: marker }],
        input: [
          { role: 'user', content: 'go' },
          { type: 'function_call', name: 'configure', arguments: JSON.stringify(args) },
          { type: 'function_call_output', call_id: 'call_1', output: args },
        ],
        text: { format: { type: 'json_schema', schema } },
      },
      (b) => [b.tools[0].parameters, JSON.parse(b.input[1].arguments), b.text.format.schema, b.input[2].output],
      2,
    ],
    [
      'gemini',
      {
        tools: [{ functionDeclarations: [{ name: 'configure', parameters: schema }], cache_control: marker }],
        contents: [
          { role: 'user', parts: [{ text: 'go' }] },
          { role: 'model', parts: [{ functionCall: { name: 'configure', args } }] },
          { role: 'user', parts: [{ functionResponse: { name: 'configure', response: args } }] },
        ],
        generationConfig: { responseJsonSchema: schema },
      },
      (b) => [
        b.tools[0].functionDeclarations[0].parameters,
        b.contents[1].parts[0].functionCall.args,
        b.generationConfig.responseJsonSchema,
        b.contents[2].parts[0].functionResponse.response,
      ],
      2,
    ],
  ]
  for (const [protocol, fields, read, count] of cases) {
    const raw = { model: 'gemini-4-neon', cache_control: marker, ...fields }
    const before = structuredClone(raw)
    const { body, calibration } = canonicalizeInboundForAntigravity(protocol, raw, { targetSupportsAcpAdmission: true })
    const [actualSchema, actualArgs, responseSchema, result] = read(body)
    assert.deepEqual(actualSchema, schema, protocol)
    assert.deepEqual(actualArgs, args, protocol)
    if (responseSchema) assert.deepEqual(responseSchema, schema, protocol)
    if (result) assert.deepEqual(result, args, protocol)
    assert.equal(calibration.stripped_cache_control_count, count, protocol)
    assert.equal(body.cache_control, undefined)
    assert.deepEqual(raw, before, 'does not mutate input')
    assert.deepEqual(
      canonicalizeInboundForAntigravity(protocol, body, { targetSupportsAcpAdmission: true }).body,
      body,
      'idempotent',
    )
  }
})

test('Antigravity cache metadata removal also strips markers inside an inline tool_addition definition', async () => {
  const { canonicalizeInboundForAntigravity } = await import('../../src/lib/gemini/prompt-normalizer.mjs')
  const marker = { type: 'ephemeral' }
  const schema = { type: 'object', properties: { cache_control: { type: 'string' } }, required: ['cache_control'] }
  const raw = {
    model: 'gemini-4-neon',
    messages: [
      {
        role: 'system',
        content: [
          {
            type: 'tool_addition',
            // 真实形状：tool_addition.tool = { type: 'tool_definition', definition }（见 anthropic-policy.mjs）
            tool: {
              type: 'tool_definition',
              definition: { name: 'configure', description: 'x', input_schema: schema, cache_control: marker },
            },
          },
        ],
      },
      { role: 'user', content: 'go' },
    ],
  }
  const before = structuredClone(raw)
  const { body, calibration } = canonicalizeInboundForAntigravity('anthropic', raw, {
    targetSupportsAcpAdmission: true,
  })
  const definition = body.messages[0].content[0].tool.definition
  assert.equal(definition.cache_control, undefined, 'protocol marker on the inline definition is stripped')
  assert.deepEqual(definition.input_schema, schema, 'a business property named cache_control stays untouched')
  assert.equal(calibration.stripped_cache_control_count, 1)
  assert.deepEqual(raw, before, 'does not mutate input')
  assert.deepEqual(
    canonicalizeInboundForAntigravity('anthropic', body, { targetSupportsAcpAdmission: true }).body,
    body,
    'idempotent',
  )
})

test('evaluateRawSseFastPathParity enforces all 10 raw-SSE blockers and capability unlocks', async () => {
  const { evaluateRawSseFastPathParity } = await import('../../src/lib/protocol/handle-protocol.mjs')

  assert.deepEqual(evaluateRawSseFastPathParity({ stream: true, protocol: 'anthropic.messages', toolNames: {} }), {
    eligible: true,
    blockers: [],
  })

  assert.deepEqual(evaluateRawSseFastPathParity({ stream: false }), {
    eligible: false,
    blockers: ['non_streaming_request'],
  })
  assert.deepEqual(evaluateRawSseFastPathParity({ protocol: 'openai.chat' }), {
    eligible: false,
    blockers: ['protocol_not_anthropic_messages'],
  })
  assert.deepEqual(evaluateRawSseFastPathParity({ protocol: 'anthropic.messages', apiNonAnthropic: true }), {
    eligible: false,
    blockers: ['protocol_not_anthropic_messages'],
  })
  assert.deepEqual(evaluateRawSseFastPathParity({ replayScope: 'sess:1' }), {
    eligible: false,
    blockers: ['replay_tracking_active'],
  })
  assert.deepEqual(evaluateRawSseFastPathParity({ slotRewrite: { vmId: 'vm-1' } }), {
    eligible: false,
    blockers: ['slot_rewrite_active'],
  })
  assert.deepEqual(evaluateRawSseFastPathParity({ toolIdKey: 'key-1' }), {
    eligible: false,
    blockers: ['tool_id_restore_active'],
  })
  assert.deepEqual(evaluateRawSseFastPathParity({ toolNames: { mcp_x: 'x' } }), {
    eligible: false,
    blockers: ['tool_name_restore_active'],
  })
  assert.deepEqual(evaluateRawSseFastPathParity({ personaResponseMask: { active: true } }), {
    eligible: false,
    blockers: ['persona_mask_active'],
  })
  assert.deepEqual(evaluateRawSseFastPathParity({ personaHideTokens: 64 }), {
    eligible: false,
    blockers: ['persona_token_hide_active'],
  })

  // strictPassthrough alone (without panelDiagnostics) MUST still block when errorRemapperActive is true
  assert.deepEqual(
    evaluateRawSseFastPathParity({ errorRemapperActive: true, strictPassthrough: true, panelDiagnostics: false }),
    {
      eligible: false,
      blockers: ['error_remapper_active'],
    },
  )
  assert.deepEqual(
    evaluateRawSseFastPathParity({ errorRemapperActive: true, strictPassthrough: true, panelDiagnostics: true }),
    {
      eligible: true,
      blockers: [],
    },
  )
  assert.deepEqual(evaluateRawSseFastPathParity({ redactionEnabled: true }), {
    eligible: false,
    blockers: ['redaction_active'],
  })

  const allCaps = [
    'protocol_transcode',
    'replay_tracking',
    'slot_rewrite',
    'tool_id_restore',
    'tool_name_restore',
    'persona_mask',
    'persona_token_hide',
    'error_remapper',
    'redaction',
  ]
  const heavyInputs = {
    stream: true,
    protocol: 'openai.responses',
    apiNonAnthropic: true,
    replayScope: 'sess:1',
    slotRewrite: { vmId: 'vm-1' },
    toolIdKey: 'k1',
    toolNames: { a: 'b' },
    personaResponseMask: { active: true },
    personaHideTokens: 32,
    errorRemapperActive: true,
    redactionEnabled: true,
  }
  assert.deepEqual(evaluateRawSseFastPathParity({ ...heavyInputs, rustCapabilities: allCaps }), {
    eligible: true,
    blockers: [],
  })
  assert.deepEqual(evaluateRawSseFastPathParity({ ...heavyInputs, rustCapabilities: new Set(allCaps) }), {
    eligible: true,
    blockers: [],
  })
  assert.deepEqual(evaluateRawSseFastPathParity({ ...heavyInputs, stream: false, rustCapabilities: allCaps }), {
    eligible: false,
    blockers: ['non_streaming_request'],
  })
})

test('SSE assembler accumulates citations_delta and preserves context_management and container', () => {
  const state = createClaudeMessageAssembler()
  const lines = [
    'event: message_start',
    'data: {"type":"message_start","message":{"id":"msg_cite","type":"message","role":"assistant","model":"claude-opus-5-5","content":[],"container":null,"usage":{"input_tokens":100,"output_tokens":1}}}',
    '',
    'event: content_block_start',
    'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":"","citations":[]}}',
    '',
    'event: content_block_delta',
    'data: {"type":"content_block_delta","index":0,"delta":{"type":"citations_delta","citation":{"type":"page_location","cited_text":"Token-XYZ-991","document_title":"test.pdf"}}}',
    '',
    'event: content_block_delta',
    'data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Cited answer."}}',
    '',
    'event: content_block_stop',
    'data: {"type":"content_block_stop","index":0}',
    '',
    'event: message_delta',
    'data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null,"container":null},"usage":{"output_tokens":12},"context_management":{"applied_edits":[]}}',
    '',
    'event: message_stop',
    'data: {"type":"message_stop"}',
    '',
  ]
  for (const line of lines) applyClaudeSSELineToMessage(line, state)
  assert.equal(state.message.content[0].text, 'Cited answer.')
  assert.equal(state.message.content[0].citations.length, 1)
  assert.equal(state.message.content[0].citations[0].cited_text, 'Token-XYZ-991')
  assert.deepEqual(state.message.context_management, { applied_edits: [] })
  assert.equal(state.message.container, null)
})
