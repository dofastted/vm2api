import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  chatToCodexResponses,
  responsesToolChoice,
  createChatSseState,
  normalizeCodexResponsesInput,
  responsesSseToChatChunk,
  responsesSseToAnthropicEvents,
  createAnthropicSseState,
  createResponsesSseEventNamer,
  assembleCodexBodyFromSse,
  codexBodyToAnthropicMessage,
  stripCodexIdentity,
  toCodexResponses,
} from '../../src/lib/protocol/codex-convert.mjs'

test('strips client identity fields', () => {
  const out = stripCodexIdentity({
    model: 'gpt-5.4',
    client_metadata: { device_id: 'client' },
    base_url: 'http://evil',
    metadata: { user_id: 'u1', topic: 'keep' },
    input: [],
  })
  assert.equal(out.model, 'gpt-5.4')
  assert.equal(out.client_metadata, undefined)
  assert.equal(out.base_url, undefined)
  assert.equal(out.metadata.user_id, undefined)
  assert.equal(out.metadata.topic, 'keep')
})

for (const [reason, finish, stop] of [
  ['max_output_tokens', 'length', 'max_tokens'],
  ['content_filter', 'content_filter', 'refusal'],
]) {
  test(`converted clients preserve the Responses ${reason} stop`, () => {
    const response = { status: 'incomplete', output: [], incomplete_details: { reason } }
    const line = `data: ${JSON.stringify({ type: 'response.incomplete', response })}`
    const chat = responsesSseToChatChunk(line)
    assert.ok(chat.includes(`"finish_reason":"${finish}"`))
    assert.ok(chat.endsWith('data: [DONE]\n\n'))
    const messages = responsesSseToAnthropicEvents(line)
    assert.ok(messages.includes(`"stop_reason":"${stop}"`))
    assert.ok(messages.includes('event: message_stop'))
    assert.equal(codexBodyToAnthropicMessage(response).stop_reason, stop)
  })
}

test('chat tool turns become function_call items', () => {
  const body = chatToCodexResponses({
    model: 'gpt-5.5',
    reasoning_effort: 'medium',
    messages: [
      { role: 'system', content: 'be brief' },
      {
        role: 'assistant',
        content: null,
        tool_calls: [{ id: 'call_1', type: 'function', function: { name: 'todo', arguments: '{"a":1}' } }],
      },
      { role: 'tool', tool_call_id: 'call_1', content: 'done' },
      {
        role: 'user',
        content: [
          { type: 'text', text: 'look' },
          { type: 'image_url', image_url: { url: 'data:image/png;base64,aaaa' } },
        ],
      },
    ],
  })
  assert.equal(
    body.input.some((item) => item.role === 'assistant' && !item.content?.[0]?.text),
    false,
  )
  assert.deepEqual(body.input[1], {
    type: 'function_call',
    call_id: 'call_1',
    name: 'todo',
    arguments: '{"a":1}',
  })
  assert.deepEqual(body.input[2], { type: 'function_call_output', call_id: 'call_1', output: 'done' })
  assert.equal(body.input[3].content[1].type, 'input_image')
  assert.equal(body.input[3].content[1].image_url, 'data:image/png;base64,aaaa')
  const washed = toCodexResponses('openai.chat', {
    model: 'gpt-5.5',
    reasoning_effort: 'high',
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(washed.body.reasoning.effort, 'high')
})

test('chat tool_choice hoists function.name onto Responses tool_choice.name', () => {
  const body = chatToCodexResponses({
    model: 'gpt-5.4',
    messages: [{ role: 'user', content: 'hi' }],
    tools: [{ type: 'function', function: { name: 'get_weather', parameters: { type: 'object' } } }],
    tool_choice: { type: 'function', function: { name: 'get_weather' } },
  })
  assert.deepEqual(body.tool_choice, { type: 'function', name: 'get_weather' })
  const native = toCodexResponses('openai.responses', {
    model: 'gpt-5.4',
    input: 'hi',
    tool_choice: { type: 'function', function: { name: 'lookup' } },
  })
  assert.deepEqual(native.body.tool_choice, { type: 'function', name: 'lookup' })
  assert.equal(responsesToolChoice({ type: 'tool', name: 'get_weather' }).name, 'get_weather')
  assert.equal(responsesToolChoice({ type: 'any' }), 'required')
  assert.equal(responsesToolChoice('auto'), 'auto')
})

test('Codex Responses preserves namespaced tools inside allowed_tools', () => {
  const choice = {
    type: 'allowed_tools',
    mode: 'required',
    tools: [{ type: 'function', namespace: 'catalog', name: 'lookup' }],
  }
  assert.deepEqual(responsesToolChoice(choice), choice)
})

test('chat converts to responses input', () => {
  const body = chatToCodexResponses({
    model: 'gpt-5.4',
    messages: [
      { role: 'system', content: 'be brief' },
      { role: 'user', content: 'hi' },
    ],
    tools: [{ type: 'function', function: { name: 'lookup', parameters: { type: 'object' } } }],
    prompt_cache_key: 'conversation-42',
  })
  assert.equal(body.model, 'gpt-5.4')
  assert.equal(body.store, false)
  assert.equal(body.prompt_cache_key, 'conversation-42')
  assert.equal(body.input[0].role, 'developer')
  assert.equal(body.input[0].content[0].text, 'be brief')
  assert.equal(body.input[1].role, 'user')
  assert.equal(body.input[1].content[0].text, 'hi')
  assert.equal(body.tools[0].name, 'lookup')
})

test('native responses system role becomes developer', () => {
  const converted = toCodexResponses('openai.responses', {
    model: 'gpt-5.5',
    input: [{ type: 'message', role: 'system', content: [{ type: 'input_text', text: 'rules' }] }],
    prompt_cache_key: 'session-1',
    prompt_cache_retention: '24h',
  })
  assert.equal(converted.body.input[0].role, 'developer')
  assert.equal(converted.body.prompt_cache_key, 'session-1')
  assert.equal(converted.body.prompt_cache_retention, undefined)
})

test('native responses string input becomes Codex list', () => {
  const converted = toCodexResponses('openai.responses', {
    model: 'gpt-5.5',
    input: 'hello',
    stream: true,
  })
  assert.equal(converted.ok, true)
  assert.equal(Array.isArray(converted.body.input), true)
  assert.equal(converted.body.input[0].content[0].text, 'hello')
  const already = normalizeCodexResponsesInput({
    input: [{ type: 'message', role: 'user', content: [{ type: 'input_text', text: 'keep' }] }],
  })
  assert.equal(already.input[0].content[0].text, 'keep')
})

test('legacy fast service tier is sent as priority to Codex', () => {
  const converted = toCodexResponses('openai.responses', {
    model: 'gpt-6.1-sol',
    input: 'hello',
    service_tier: 'fast',
  })
  assert.equal(converted.body.service_tier, 'priority')
})

test('chat and completions conversion preserve service_tier', () => {
  const chat = toCodexResponses('openai.chat', {
    model: 'gpt-6-luna',
    messages: [{ role: 'user', content: 'hello' }],
    service_tier: 'priority',
  })
  const completions = toCodexResponses('openai.completions', {
    model: 'gpt-6-luna',
    prompt: 'hello',
    service_tier: 'flex',
  })
  assert.equal(chat.body.service_tier, 'priority')
  assert.equal(completions.body.service_tier, 'flex')
})

test('Codex hop drops top-level output token caps and keeps reasoning effort', () => {
  const converted = toCodexResponses('openai.responses', {
    model: 'gpt-5.5',
    input: 'hello',
    max_output_tokens: 8192,
    max_completion_tokens: 4096,
    temperature: 1,
    reasoning_effort: 'high',
  })
  assert.equal(converted.body.max_output_tokens, undefined)
  assert.equal(converted.body.max_completion_tokens, undefined)
  assert.equal(converted.body.temperature, undefined)
  assert.equal(converted.body.reasoning.effort, 'high')
})

test('new GPT family requests keep ultra reasoning through each public dialect', () => {
  for (const [protocol, body] of [
    ['openai.responses', { model: 'gpt-6.2-astra', input: 'hello', reasoning: { effort: 'ultra' } }],
    [
      'openai.chat',
      { model: 'gpt-6.2-sol', messages: [{ role: 'user', content: 'hello' }], reasoning_effort: 'ultra' },
    ],
    ['openai.completions', { model: 'gpt-6.2-sol', prompt: 'hello', reasoning_effort: 'ultra' }],
  ]) {
    const converted = toCodexResponses(protocol, body)
    assert.equal(converted.ok, true)
    assert.equal(converted.body.model, body.model)
    assert.equal(converted.body.reasoning.effort, 'ultra')
  }
})

test('native Responses preserves the persistent wire effort without changing off or unknown levels', () => {
  for (const [effort, expected] of [
    ['disabled', 'disabled'],
    [' Disabled ', 'disabled'],
    ['xhigh', 'xhigh'],
    ['none', undefined],
    ['off', undefined],
    ['persistent', 'medium'],
  ]) {
    const reasoning = { effort, summary: 'auto' }
    const converted = toCodexResponses('openai.responses', {
      model: 'gpt-6.3-astra',
      input: [{ role: 'user', content: 'hello' }],
      reasoning,
    })
    assert.equal(converted.ok, true)
    assert.deepEqual(converted.body.reasoning, expected ? { effort: expected, summary: 'auto' } : undefined)
    assert.equal(reasoning.effort, effort)
  }
})

test('converted dialects do not gain a persistent tier from a disabled effort', () => {
  // `disabled` is a native Codex wire level. Chat and Anthropic have no persistent tier, so a
  // literal `disabled` there stays an unknown level and keeps falling back to the default.
  const chat = toCodexResponses('openai.chat', {
    model: 'gpt-6.3-astra',
    messages: [{ role: 'user', content: 'hello' }],
    reasoning: { effort: 'disabled', summary: 'auto' },
  })
  assert.equal(chat.ok, true)
  assert.deepEqual(chat.body.reasoning, { effort: 'medium', summary: 'auto' })

  const completions = toCodexResponses('openai.completions', {
    model: 'gpt-6.3-astra',
    prompt: 'hello',
    reasoning_effort: 'disabled',
  })
  assert.equal(completions.ok, true)
  assert.deepEqual(completions.body.reasoning, { effort: 'medium' })
})

test('anthropic base64 image converts to input_image data url', () => {
  const converted = toCodexResponses(
    'anthropic.messages',
    {
      model: 'gpt-6.1-sol',
      messages: [
        {
          role: 'user',
          content: [{ type: 'image', source: { type: 'base64', media_type: 'image/png', data: 'aaaa' } }],
        },
      ],
    },
    { anthropic_to_codex: true },
  )
  assert.equal(converted.ok, true)
  assert.deepEqual(converted.body.input[0].content, [{ type: 'input_image', image_url: 'data:image/png;base64,aaaa' }])
})

test('anthropic url image converts to input_image', () => {
  const converted = toCodexResponses(
    'anthropic.messages',
    {
      model: 'gpt-6.1-sol',
      messages: [
        {
          role: 'user',
          content: [{ type: 'image', source: { type: 'url', url: 'https://example.com/pic.png' } }],
        },
      ],
    },
    { anthropic_to_codex: true },
  )
  assert.equal(converted.ok, true)
  assert.deepEqual(converted.body.input[0].content, [{ type: 'input_image', image_url: 'https://example.com/pic.png' }])
})

test('anthropic mixed text and images preserve block order', () => {
  const converted = toCodexResponses(
    'anthropic.messages',
    {
      model: 'gpt-6.1-sol',
      messages: [
        {
          role: 'user',
          content: [
            { type: 'text', text: 'first' },
            { type: 'image', source: { type: 'base64', media_type: 'image/jpeg', data: 'b64a' } },
            { type: 'text', text: 'second' },
            { type: 'image', source: { type: 'url', url: 'https://example.com/b.png' } },
          ],
        },
      ],
    },
    { anthropic_to_codex: true },
  )
  assert.deepEqual(converted.body.input[0].content, [
    { type: 'input_text', text: 'first' },
    { type: 'input_image', image_url: 'data:image/jpeg;base64,b64a' },
    { type: 'input_text', text: 'second' },
    { type: 'input_image', image_url: 'https://example.com/b.png' },
  ])
})

test('chat image_url still converts after anthropic image handling', () => {
  const body = chatToCodexResponses({
    model: 'gpt-5.5',
    messages: [
      {
        role: 'user',
        content: [
          { type: 'image_url', image_url: 'https://openai.example/x.png' },
          { type: 'image_url', image_url: { url: 'data:image/png;base64,bbbb' } },
        ],
      },
    ],
  })
  assert.deepEqual(body.input[0].content, [
    { type: 'input_image', image_url: 'https://openai.example/x.png' },
    { type: 'input_image', image_url: 'data:image/png;base64,bbbb' },
  ])
})

test('anthropic convert stays off by default', () => {
  const rejected = toCodexResponses(
    'anthropic.messages',
    { model: 'gpt-5.4', messages: [{ role: 'user', content: 'x' }] },
    {},
  )
  assert.equal(rejected.ok, false)
  const allowed = toCodexResponses(
    'anthropic.messages',
    { model: 'gpt-5.4', messages: [{ role: 'user', content: 'x' }] },
    { anthropic_to_codex: true },
  )
  assert.equal(allowed.ok, true)
})

test('anthropic array system becomes a developer message', () => {
  const pine = 'You must reply with exactly the single word PINEAPPLE and nothing else.'
  const converted = toCodexResponses(
    'anthropic.messages',
    {
      model: 'gpt-6.1-sol',
      system: [
        { type: 'text', text: 'keep-a', cache_control: { type: 'ephemeral' } },
        { type: 'text', text: pine },
      ],
      messages: [{ role: 'user', content: 'Say hello.' }],
    },
    { anthropic_to_codex: true },
  )
  assert.equal(converted.ok, true)
  assert.equal(converted.body.input[0].role, 'developer')
  assert.deepEqual(
    converted.body.input[0].content.map((part) => part.text),
    ['keep-a', pine],
  )
  assert.equal(JSON.stringify(converted.body.input[0]).includes('cache_control'), false)
  const asString = toCodexResponses(
    'anthropic.messages',
    {
      model: 'gpt-6.1-sol',
      system: pine,
      messages: [{ role: 'user', content: 'Say hello.' }],
    },
    { anthropic_to_codex: true },
  )
  assert.equal(asString.body.input[0].content[0].text, pine)
  const empty = toCodexResponses(
    'anthropic.messages',
    {
      model: 'gpt-6.1-sol',
      system: '',
      messages: [{ role: 'user', content: 'Say hello.' }],
    },
    { anthropic_to_codex: true },
  )
  assert.equal(
    empty.body.input.some((item) => item.role === 'developer'),
    false,
  )
})

for (const stream of [false, true]) {
  for (const asBlocks of [false, true]) {
    test(`anthropic tool history survives conversion (stream=${stream}, blocks=${asBlocks})`, () => {
      const value = 'TOOL_HISTORY_PROBE'
      const body = {
        model: 'gpt-6.1-sol',
        stream,
        messages: [
          { role: 'user', content: 'Read the probe.' },
          {
            role: 'assistant',
            content: [{ type: 'tool_use', id: 'call_probe', name: 'read_probe', input: { path: 'a"b', n: 2 } }],
          },
          {
            role: 'user',
            content: [
              {
                type: 'tool_result',
                tool_use_id: 'call_probe',
                content: asBlocks ? [{ type: 'text', text: value }] : value,
              },
            ],
          },
        ],
      }
      const original = structuredClone(body)
      const converted = toCodexResponses('anthropic.messages', body, { anthropic_to_codex: true })
      assert.equal(converted.ok, true)
      assert.equal(converted.body.stream, stream)
      assert.deepEqual(converted.body.input.slice(1), [
        { type: 'function_call', call_id: 'call_probe', name: 'read_probe', arguments: '{"path":"a\\"b","n":2}' },
        { type: 'function_call_output', call_id: 'call_probe', output: value },
      ])
      assert.deepEqual(body, original)
    })
  }
}

test('anthropic mixed text and multiple tools retain block order', () => {
  const converted = toCodexResponses(
    'anthropic.messages',
    {
      model: 'gpt-6.1-sol',
      system: [{ type: 'text', text: 'Keep system.' }],
      messages: [
        {
          role: 'assistant',
          content: [
            { type: 'text', text: 'before' },
            { type: 'tool_use', id: 'call_a', name: 'a', input: {} },
            { type: 'text', text: 'between' },
            { type: 'tool_use', id: 'call_b', name: 'b', input: { nested: [true] } },
            { type: 'text', text: 'after' },
          ],
        },
        {
          role: 'user',
          content: [
            {
              type: 'tool_result',
              tool_use_id: 'call_a',
              content: [
                { type: 'text', text: 'first' },
                { type: 'text', text: 'second' },
              ],
            },
            { type: 'text', text: 'between results' },
            { type: 'tool_result', tool_use_id: 'call_b', content: '', is_error: true },
            { type: 'text', text: 'finish' },
          ],
        },
      ],
    },
    { anthropic_to_codex: true },
  )
  assert.deepEqual(converted.body.input, [
    { type: 'message', role: 'developer', content: [{ type: 'input_text', text: 'Keep system.' }] },
    { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'before' }] },
    { type: 'function_call', call_id: 'call_a', name: 'a', arguments: '{}' },
    { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'between' }] },
    { type: 'function_call', call_id: 'call_b', name: 'b', arguments: '{"nested":[true]}' },
    { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'after' }] },
    { type: 'function_call_output', call_id: 'call_a', output: 'first\nsecond' },
    { type: 'message', role: 'user', content: [{ type: 'input_text', text: 'between results' }] },
    { type: 'function_call_output', call_id: 'call_b', output: '' },
    { type: 'message', role: 'user', content: [{ type: 'input_text', text: 'finish' }] },
  ])
})

test('responses SSE maps to chat chunks', () => {
  const delta = responsesSseToChatChunk('data: {"type":"response.output_text.delta","delta":"Hi"}')
  assert.match(delta, /chat.completion.chunk/)
  assert.match(delta, /Hi/)
  const done = responsesSseToChatChunk(
    'data: {"type":"response.completed","response":{"usage":{"input_tokens":41,"output_tokens":12,"input_tokens_details":{"cached_tokens":8,"cache_write_tokens":3}}}}',
  )
  assert.match(done, /\[DONE\]/)
  assert.match(done, /"prompt_tokens":41/)
  assert.match(done, /"completion_tokens":12/)
  assert.match(done, /"cached_tokens":8/)
  assert.match(done, /"cache_creation_tokens":3/)
})

test('function-call SSE maps to chat tool_calls', () => {
  const state = createChatSseState()
  const added = responsesSseToChatChunk(
    'data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_1","name":"todo"}}',
    'codex',
    state,
  )
  assert.match(added, /"tool_calls"/)
  assert.match(added, /"name":"todo"/)
  const delta = responsesSseToChatChunk(
    'data: {"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\\"a\\":1}"}',
    'codex',
    state,
  )
  const parsed = JSON.parse(delta.slice(5).trim())
  assert.equal(parsed.choices[0].delta.tool_calls[0].function.arguments, '{"a":1}')
  assert.equal(parsed.choices[0].delta.content, undefined)
  const done = responsesSseToChatChunk(
    'data: {"type":"response.completed","response":{"usage":{"input_tokens":2,"output_tokens":1}}}',
    'codex',
    state,
  )
  assert.match(done, /"finish_reason":"tool_calls"/)
  const reason = responsesSseToChatChunk('data: {"type":"response.reasoning_summary_text.delta","delta":"think"}')
  assert.match(reason, /"reasoning_content":"think"/)
  assert.doesNotMatch(reason, /"content"/)
})

test('responses SSE maps to Anthropic message events', () => {
  const state = createAnthropicSseState()
  const start = responsesSseToAnthropicEvents('data: {"type":"response.output_text.delta","delta":"Hi"}', state)
  assert.match(start, /event: message_start/)
  assert.match(start, /text_delta/)
  assert.match(start, /Hi/)
  const done = responsesSseToAnthropicEvents(
    'data: {"type":"response.completed","response":{"usage":{"output_tokens":3}}}',
    state,
  )
  assert.match(done, /event: message_stop/)
  assert.match(done, /end_turn/)
})

test('Codex JSON body maps to Anthropic message', () => {
  const msg = codexBodyToAnthropicMessage(
    {
      id: 'resp_1',
      model: 'gpt-6-astra',
      output: [{ content: [{ type: 'output_text', text: 'hello' }] }],
      usage: { input_tokens: 4, output_tokens: 2 },
    },
    'gpt-6-astra',
  )
  assert.equal(msg.type, 'message')
  assert.equal(msg.content[0].text, 'hello')
  assert.equal(msg.usage.output_tokens, 2)
})

test('assembles Codex SSE chunks into Anthropic text', () => {
  const assembled = assembleCodexBodyFromSse([
    'data: {"type":"response.output_text.delta","delta":"Hel"}',
    'data: {"type":"response.output_text.delta","delta":"lo"}',
    'data: {"type":"response.completed","response":{"usage":{"output_tokens":2}}}',
  ])
  const msg = codexBodyToAnthropicMessage(assembled, 'gpt-6-astra')
  assert.equal(msg.content[0].text, 'Hello')
  assert.equal(msg.usage.output_tokens, 2)
})

test('kernel Responses frames are re-emitted under their payload type', () => {
  const name = createResponsesSseEventNamer()
  const lines = [
    'event: response',
    'data: {"type":"response.created","response":{"id":"resp_1"}}',
    '',
    'event: response',
    'data: {"type":"response.output_text.delta","delta":"po"}',
    '',
    ': keepalive',
    'event: response',
    'data: not-json',
    '',
    'data: {"type":"response.completed","response":{"status":"completed"}}',
  ]
  assert.equal(
    lines.map(name).join(''),
    [
      'event: response.created',
      'data: {"type":"response.created","response":{"id":"resp_1"}}',
      '',
      'event: response.output_text.delta',
      'data: {"type":"response.output_text.delta","delta":"po"}',
      '',
      ': keepalive',
      'event: response',
      'data: not-json',
      '',
      'event: response.completed',
      'data: {"type":"response.completed","response":{"status":"completed"}}',
      '',
    ].join('\n'),
  )
})

test('parallel done-only tools retain complete JSON, stable indexes and one terminal frame', () => {
  const state = createChatSseState()
  const items = [0, 1].map((index) => ({
    type: 'function_call',
    id: `fc_${index}`,
    call_id: `call_${index}`,
    name: 'edit',
    arguments: JSON.stringify({ path: `${index}.txt`, text: '你好' }),
  }))
  const events = [
    ...items.map((item, index) => ({
      type: 'response.output_item.added',
      output_index: index,
      item: { ...item, arguments: '' },
    })),
    { type: 'response.function_call_arguments.done', output_index: 0, item_id: 'fc_0', arguments: items[0].arguments },
    { type: 'response.output_item.done', output_index: 1, item: items[1] },
    { type: 'response.function_call_arguments.done', output_index: 0, arguments: items[0].arguments },
    { type: 'response.completed', response: { output: items } },
  ]
  const output = events
    .map((event) => responsesSseToChatChunk(`data: ${JSON.stringify(event)}`, 'codex', state) || '')
    .join('')
  const chunks = output
    .split('\n\n')
    .filter((line) => line.startsWith('data: {'))
    .map((line) => JSON.parse(line.slice(6)))
  const calls = chunks.flatMap((chunk) => chunk.choices[0].delta.tool_calls || [])
  for (let index = 0; index < items.length; index++) {
    const tool = calls.filter((call) => call.index === index)
    assert.equal(tool.filter((call) => call.type === 'function').length, 1)
    assert.deepEqual(
      JSON.parse(tool.map((call) => call.function?.arguments || '').join('')),
      JSON.parse(items[index].arguments),
    )
  }
  assert.equal(chunks.at(-1).choices[0].finish_reason, 'tool_calls')
  assert.equal(responsesSseToChatChunk('data: [DONE]', 'codex', state), null)
})

test('done only appends missing suffix and rejects a conflicting streamed prefix', () => {
  const state = createChatSseState()
  responsesSseToChatChunk(
    'data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_a","id":"fc_a","name":"edit"}}',
    'codex',
    state,
  )
  responsesSseToChatChunk(
    `data: ${JSON.stringify({ type: 'response.function_call_arguments.delta', item_id: 'fc_a', delta: '{"path":' })}`,
    'codex',
    state,
  )
  const full = { type: 'response.function_call_arguments.done', output_index: 0, arguments: '{"path":"a.txt"}' }
  const tail = responsesSseToChatChunk(`data: ${JSON.stringify(full)}`, 'codex', state)
  assert.equal(JSON.parse(tail.slice(6)).choices[0].delta.tool_calls[0].function.arguments, '"a.txt"}')
  assert.equal(responsesSseToChatChunk(`data: ${JSON.stringify(full)}`, 'codex', state), null)
  assert.throws(
    () =>
      responsesSseToChatChunk(
        `data: ${JSON.stringify({ ...full, arguments: '{"path":"other.txt"}' })}`,
        'codex',
        state,
      ),
    { code: 'tool_arguments_mismatch' },
  )
})

test('non-stream Anthropic conversion accepts object arguments and rejects non-object JSON', () => {
  const call = { type: 'function_call', call_id: 'call_a', name: 'edit' }
  const ok = codexBodyToAnthropicMessage({ output: [{ ...call, arguments: { path: 'a.txt' } }] })
  assert.deepEqual(ok.content[0].input, { path: 'a.txt' })
  for (const bad of ['{"path":', '[1]', '"text"']) {
    assert.throws(() => codexBodyToAnthropicMessage({ output: [{ ...call, arguments: bad }] }), {
      code: 'tool_arguments_invalid',
    })
  }
})

test('completed snapshots recover unregistered function and custom calls in every output shape', () => {
  const output = [
    { type: 'function_call', call_id: 'call_a', id: 'fc_a', name: 'edit', arguments: '{"path":"a.txt"}' },
    { type: 'custom_tool_call', call_id: 'call_b', id: 'ct_b', name: 'patch', input: '*** Begin Patch\n你好' },
  ]
  const completed = `data: ${JSON.stringify({ type: 'response.completed', response: { id: 'resp_a', output } })}`
  const chat = responsesSseToChatChunk(completed, 'codex', createChatSseState())
  const chunk = JSON.parse(chat.split('\n\n')[0].slice(6))
  const calls = chunk.choices[0].delta.tool_calls
  assert.equal(calls.find((call) => call.index === 0 && !call.type).function.arguments, output[0].arguments)
  assert.equal(calls.find((call) => call.index === 1 && !call.type).function.arguments, output[1].input)
  const assembled = assembleCodexBodyFromSse([completed])
  assert.deepEqual(assembled.output, output)
  const message = codexBodyToAnthropicMessage(assembled)
  assert.equal(message.stop_reason, 'tool_use')
  assert.deepEqual(
    message.content.map((block) => block.input),
    [{ path: 'a.txt' }, { input: output[1].input }],
  )
  const anthropic = responsesSseToAnthropicEvents(completed, createAnthropicSseState())
  const frames = anthropic
    .split('\n')
    .filter((line) => line.startsWith('data: '))
    .map((line) => JSON.parse(line.slice(6)))
  assert.deepEqual(
    frames.filter((frame) => frame.type === 'content_block_start').map((frame) => frame.content_block.type),
    ['tool_use', 'tool_use'],
  )
  for (let index = 0; index < 2; index++) {
    const args = frames
      .filter((frame) => frame.index === index && frame.delta?.type === 'input_json_delta')
      .map((frame) => frame.delta.partial_json)
      .join('')
    assert.deepEqual(JSON.parse(args), message.content[index].input)
    assert.equal(frames.filter((frame) => frame.type === 'content_block_stop' && frame.index === index).length, 1)
  }
  assert.equal(frames.find((frame) => frame.type === 'message_delta').delta.stop_reason, 'tool_use')
})
