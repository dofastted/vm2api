import { buildDirectEnvelope } from '../../src/lib/gemini/direct-client.mjs'
import { createGeminiPublicHandler } from '../../src/lib/gemini/routes.mjs'
import {
  MAX_INLINE_TEXT_DECODE_BYTES,
  canonicalizeInboundForAntigravity,
  normalizeGeminiOutboundPrompt,
} from '../../src/lib/gemini/prompt-normalizer.mjs'
import { resolveUpstreamModel } from '../../src/lib/gemini/model-catalog.mjs'
import { DEFAULT_GEMINI_EFFORT } from '../../src/lib/protocol/gemini-model-policy.mjs'
import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import test from 'node:test'
import {
  MAX_ANTIGRAVITY_TURN_TEXT_BYTES,
  SKIP_THOUGHT_SIGNATURE,
  buildGeminiRequest,
  buildThinkingConfig,
  classifyGeminiCapabilities,
  createGeminiCollector,
  createGeminiEventDecoder,
  createGeminiProtocolStreamEncoder,
  createGeminiRestoreTransform,
  createSseFrameSplitter,
  escapeLeadingCliSlashCommands,
  escapeNativeTuiSlashes,
  formatGeminiProtocolError,
  formatGeminiProtocolStreamError,
  geminiCamelCase,
  geminiFuncName,
  geminiToolNameFromCall,
  normalizeGeminiUsage,
  parseGeminiSseFrame,
  parseInboundToGemini,
  renderGeminiProtocolResponse,
  avoidAgyBridgeParamCollisions,
  clientDeclaredAgyBridgeParam,
  forwardAgyBridgeToolArgs,
  restoreAgyBridgeToolArgs,
  isRe2CompatibleRegex,
  sanitizeGeminiSchema,
  sanitizeNativeTuiText,
  signedToolCallId,
  stripIllegalControlChars,
  toAnthropicUsage,
  toGoogleUsageMetadata,
  toOpenAIChatUsage,
  toOpenAIResponsesUsage,
  unsignedToolCallId,
  validateAntigravityTargetAdmission,
} from '../../src/lib/protocol/gemini-convert.mjs'

test('R7 duplicate exact tool result cannot steal another same-name call', () => {
  for (const withName of [true, false]) {
    const ir = parseInboundToGemini('openai-chat', {
      model: 'gemini-4-hydrogen',
      messages: [
        { role: 'user', content: 'lookup both' },
        {
          role: 'assistant',
          tool_calls: [
            { id: 'c1', type: 'function', function: { name: 'lookup', arguments: '{"q":1}' } },
            { id: 'c2', type: 'function', function: { name: 'lookup', arguments: '{"q":2}' } },
          ],
        },
        { role: 'tool', tool_call_id: 'c1', ...(withName ? { name: 'lookup' } : {}), content: 'A' },
        { role: 'tool', tool_call_id: 'c1', ...(withName ? { name: 'lookup' } : {}), content: 'A-duplicate' },
        { role: 'tool', tool_call_id: 'c2', ...(withName ? { name: 'lookup' } : {}), content: 'B-real' },
      ],
    })
    const results = ir.messages.flatMap((m) => m.parts).filter((p) => p.kind === 'tool_result')
    assert.equal(results.find((p) => p.callId === 'c2')?.text, 'B-real', 'IR c2 keeps its actual result')
    for (const target of ['gemini', 'antigravity']) {
      const wire = buildGeminiRequest(ir, { target })
      const responses = wire.contents
        .flatMap((m) => m.parts)
        .filter((p) => p.functionResponse)
        .map((p) => p.functionResponse)
      assert.equal(responses.filter((p) => p.id === 'c2').length, 1)
      assert.match(JSON.stringify(responses.find((p) => p.id === 'c2')), /B-real/)
      assert.doesNotMatch(JSON.stringify(responses.find((p) => p.id === 'c2')), /A-duplicate/)
    }
  }
})

test('geminiCamelCase converts proto keys while preserving caller-owned payloads', () => {
  const input = {
    system_instruction: { parts: [{ text: 'be helpful' }] },
    generation_config: {
      max_output_tokens: 512,
      thinking_config: { thinking_budget: 2048, include_thoughts: true },
      response_schema: { type: 'OBJECT', properties: { user_name: { type: 'STRING' } } },
    },
    contents: [
      {
        role: 'model',
        parts: [
          {
            function_call: {
              id: 'fc_1',
              name: 'read_file',
              args: { file_path: '/tmp/a.txt', keep_snake: true },
            },
            thought_signature: 'sig-abc',
          },
        ],
      },
      {
        role: 'user',
        parts: [
          {
            function_response: {
              id: 'fc_1',
              name: 'read_file',
              response: { raw_result: 'ok' },
            },
          },
        ],
      },
    ],
    labels: { env_name: 'prod' },
  }
  const camel = geminiCamelCase(input)
  assert.equal(camel.systemInstruction.parts[0].text, 'be helpful')
  assert.equal(camel.generationConfig.maxOutputTokens, 512)
  assert.equal(camel.generationConfig.thinkingConfig.thinkingBudget, 2048)
  assert.deepEqual(camel.generationConfig.responseSchema, input.generation_config.response_schema)
  assert.deepEqual(camel.contents[0].parts[0].functionCall.args, { file_path: '/tmp/a.txt', keep_snake: true })
  assert.equal(camel.contents[0].parts[0].thoughtSignature, 'sig-abc')
  assert.deepEqual(camel.contents[1].parts[0].functionResponse.response, { raw_result: 'ok' })
  assert.deepEqual(camel.labels, { env_name: 'prod' })
})

test('tool name prefixes and signedToolCallId round-trip safely', () => {
  assert.equal(geminiFuncName('read_file'), 'read_file')
  assert.equal(geminiFuncName('123run'), '_x_123run')
  assert.equal(geminiFuncName('-dash'), '_x_-dash')
  assert.equal(geminiToolNameFromCall('default_api:read_file'), 'read_file')
  assert.equal(geminiToolNameFromCall('default_api._x_123run'), '123run')
  assert.equal(geminiToolNameFromCall('mcp_crag_Bash'), 'Bash')
  assert.equal(geminiToolNameFromCall('mcp_crag_Read'), 'Read')
  assert.equal(geminiToolNameFromCall('mcp__crag__Bash'), 'Bash')
  assert.equal(geminiToolNameFromCall('mcp_craggemini_Bash'), 'Bash')
  assert.equal(geminiToolNameFromCall('mcp__craggemini__Bash'), 'Bash')

  // Canonical base64 signature round-trips cleanly.
  const b64Sig = Buffer.from('gemini-thought-sig-bytes').toString('base64')
  const signed = signedToolCallId('call_42', b64Sig)
  assert.ok(signed.startsWith('call_42__ts'))
  assert.deepEqual(unsignedToolCallId(signed), { id: 'call_42', signature: b64Sig })

  // Non-base64 UTF-8 signature also round-trips via raw marker.
  const rawSig = 'non-b64:signature!'
  const signedRaw = signedToolCallId('call_raw', rawSig)
  assert.deepEqual(unsignedToolCallId(signedRaw), { id: 'call_raw', signature: rawSig })

  // Truncated signed ID fails closed (returns whole ID with empty signature).
  const truncated = signed.slice(0, -3)
  assert.deepEqual(unsignedToolCallId(truncated), { id: truncated, signature: '' })

  // Plain ID passes through unchanged.
  assert.deepEqual(unsignedToolCallId('call_plain'), { id: 'call_plain', signature: '' })
})

test('sanitizeGeminiSchema handles JSON Schema and plain OpenAPI modes', () => {
  const richSchema = {
    type: 'object',
    'x-internal': 'drop-me',
    $defs: {
      Node: {
        type: 'object',
        properties: {
          name: { type: 'string', 'x-ui': 'text' },
          child: { $ref: '#/$defs/Node' },
        },
        required: ['name', 'missing_field'],
      },
      Extra: {
        type: 'object',
        properties: { tag: { type: 'string', enum: ['a', ' ', 'b'] } },
        required: ['tag'],
      },
    },
    allOf: [{ $ref: '#/$defs/Node' }, { $ref: '#/$defs/Extra' }],
    properties: {
      allowAny: true,
      forbid: false,
      tags: { type: 'array', enum: ['x', 'y'], items: { type: 'string' } },
      nullableInt: { anyOf: [{ type: 'integer', exclusiveMinimum: 1 }, { type: 'null' }] },
      bareArray: { type: 'array' },
    },
  }

  const jsonMode = sanitizeGeminiSchema(richSchema, { plain: false })
  assert.equal(jsonMode['x-internal'], undefined)
  assert.deepEqual(jsonMode.properties.allowAny, {})
  assert.equal(Object.hasOwn(jsonMode.properties, 'forbid'), false)
  assert.ok(jsonMode.$defs.Node)

  const plainMode = sanitizeGeminiSchema(richSchema, { plain: true })
  assert.equal(plainMode.type, 'object')
  assert.equal(plainMode.$defs, undefined)
  assert.equal(plainMode.allOf, undefined)
  assert.equal(plainMode.properties.name.type, 'string')
  // Cyclic $ref resolves safely without throwing or infinite recursion.
  assert.deepEqual(plainMode.properties.child, { type: 'object' })
  assert.deepEqual(plainMode.properties.tag.enum, ['a', 'b'])
  assert.deepEqual(plainMode.properties.tags.items, { type: 'string', enum: ['x', 'y'] })
  assert.equal(plainMode.properties.tags.enum, undefined)
  assert.equal(plainMode.properties.nullableInt.type, 'integer')
  assert.equal(plainMode.properties.nullableInt.nullable, true)
  assert.equal(plainMode.properties.nullableInt.minimum, 1)
  assert.deepEqual(plainMode.properties.bareArray, { type: 'array', items: {} })
  // Required prunes fields missing from properties.
  assert.deepEqual(plainMode.required.sort(), ['name', 'tag'])
})

test('sanitizeGeminiSchema dedupes duplicate required entries without changing property order', () => {
  const raw = {
    type: 'object',
    properties: {
      CommandLine: { type: 'string' },
      toolSummary: { type: 'string' },
      WaitMsBeforeAsync: { type: 'integer' },
    },
    required: ['CommandLine', 'toolSummary', 'WaitMsBeforeAsync', 'toolSummary'],
  }
  const plain = sanitizeGeminiSchema(raw, { plain: true })
  assert.deepEqual(plain.required, ['CommandLine', 'toolSummary', 'WaitMsBeforeAsync'])
  const json = sanitizeGeminiSchema(raw, { plain: false })
  assert.deepEqual(json.required, ['CommandLine', 'toolSummary', 'WaitMsBeforeAsync'])
})

test('avoidAgyBridgeParamCollisions renames bridge-colliding parameters for antigravity', () => {
  const runCommand = {
    type: 'object',
    properties: {
      CommandLine: { type: 'string' },
      toolSummary: { type: 'string', description: 'What this command does' },
      WaitMsBeforeAsync: { type: 'integer' },
    },
    required: ['CommandLine', 'toolSummary', 'WaitMsBeforeAsync'],
  }
  const adjusted = avoidAgyBridgeParamCollisions(runCommand)
  assert.equal(adjusted.properties.toolSummary, undefined)
  assert.ok(adjusted.properties._client_toolSummary)
  assert.deepEqual(adjusted.required, ['CommandLine', '_client_toolSummary', 'WaitMsBeforeAsync'])

  const ir = parseInboundToGemini(
    'gemini',
    {
      contents: [{ role: 'user', parts: [{ text: 'ok' }] }],
      tools: [{ functionDeclarations: [{ name: 'run_command', parameters: runCommand }] }],
    },
    { routeModel: 'gemini-4-argon-high', routeStream: false },
  )
  const agReq = buildGeminiRequest(ir, { target: 'antigravity' })
  const params = agReq.tools[0].functionDeclarations[0].parameters
  assert.equal(params.properties.toolSummary, undefined)
  assert.ok(params.properties._client_toolSummary)
  assert.deepEqual(params.required, ['CommandLine', '_client_toolSummary', 'WaitMsBeforeAsync'])
})

const RUN_COMMAND_SCHEMA = {
  type: 'object',
  properties: {
    CommandLine: { type: 'string' },
    toolSummary: { type: 'string' },
    WaitMsBeforeAsync: { type: 'integer' },
  },
  required: ['CommandLine', 'toolSummary'],
}

test('restoreAgyBridgeToolArgs maps _client_toolSummary back and drops bridge-only duplicates', () => {
  assert.deepEqual(restoreAgyBridgeToolArgs({ _client_toolSummary: 'deploy', CommandLine: 'ls' }, RUN_COMMAND_SCHEMA), {
    toolSummary: 'deploy',
    CommandLine: 'ls',
  })
  assert.deepEqual(
    restoreAgyBridgeToolArgs(
      { _client_toolSummary: 'from model', toolSummary: 'from bridge', CommandLine: 'ls' },
      RUN_COMMAND_SCHEMA,
    ),
    { toolSummary: 'from model', CommandLine: 'ls' },
  )
  assert.deepEqual(
    restoreAgyBridgeToolArgs({ CommandLine: 'ls', toolSummary: 'model used bare name' }, RUN_COMMAND_SCHEMA),
    { CommandLine: 'ls', toolSummary: 'model used bare name' },
  )
  assert.deepEqual(restoreAgyBridgeToolArgs({ CommandLine: 'ls', path: '/tmp' }), { CommandLine: 'ls', path: '/tmp' })
  assert.deepEqual(restoreAgyBridgeToolArgs({ toolSummary: 'bridge only', CommandLine: 'ls' }), { CommandLine: 'ls' })
  assert.equal(clientDeclaredAgyBridgeParam(RUN_COMMAND_SCHEMA, 'toolSummary'), true)
  assert.equal(
    clientDeclaredAgyBridgeParam({ type: 'object', properties: { path: { type: 'string' } } }, 'toolSummary'),
    false,
  )
})

test('forwardAgyBridgeToolArgs renames history functionCall args for antigravity only at root', () => {
  const schema = {
    type: 'object',
    properties: {
      CommandLine: { type: 'string' },
      toolSummary: { type: 'string' },
      nested: {
        type: 'object',
        properties: { toolSummary: { type: 'string' } },
      },
    },
  }
  const adjusted = avoidAgyBridgeParamCollisions(schema)
  assert.ok(adjusted.properties._client_toolSummary)
  assert.equal(adjusted.properties.nested.properties.toolSummary.type, 'string')

  const historyArgs = { CommandLine: 'pwd', toolSummary: 'print cwd', nested: { toolSummary: 'inner kept' } }
  const forwarded = forwardAgyBridgeToolArgs(historyArgs, schema)
  assert.deepEqual(forwarded, {
    CommandLine: 'pwd',
    _client_toolSummary: 'print cwd',
    nested: { toolSummary: 'inner kept' },
  })

  const ir = parseInboundToGemini(
    'openai-chat',
    {
      model: 'gemini-4-argon-high',
      messages: [
        { role: 'user', content: 'go' },
        {
          role: 'assistant',
          tool_calls: [
            {
              id: 'c1',
              type: 'function',
              function: {
                name: 'run_command',
                arguments: JSON.stringify(historyArgs),
              },
            },
          ],
        },
        { role: 'tool', tool_call_id: 'c1', content: 'ok' },
        { role: 'user', content: 'again' },
      ],
      tools: [{ type: 'function', function: { name: 'run_command', parameters: schema } }],
    },
    { routeModel: 'gemini-4-argon-high', routeStream: false },
  )
  const agReq = buildGeminiRequest(ir, { target: 'antigravity' })
  const modelTurn = agReq.contents.find((c) => c.role === 'model')
  const histCall = modelTurn.parts.find((p) => p.functionCall?.name)
  assert.deepEqual(histCall.functionCall.args, forwarded)
  assert.deepEqual(agReq.tools[0].functionDeclarations[0].parameters.properties._client_toolSummary, {
    type: 'string',
  })
})

test('createGeminiRestoreTransform restores agy bridge arg aliases for streaming and JSON responses', () => {
  const runCommandSchema = {
    type: 'object',
    properties: {
      CommandLine: { type: 'string' },
      toolSummary: { type: 'string' },
    },
    required: ['CommandLine', 'toolSummary'],
  }
  const ir = parseInboundToGemini(
    'openai-chat',
    {
      model: 'gemini-4-argon-high',
      messages: [{ role: 'user', content: 'run ls' }],
      tools: [{ type: 'function', function: { name: 'run_command', parameters: runCommandSchema } }],
    },
    { routeModel: 'gemini-4-argon-high', routeStream: false },
  )
  const restore = createGeminiRestoreTransform(ir.restoreContext, {
    target: 'antigravity',
    model: 'gemini-4-argon-high',
  })
  const collector = createGeminiCollector({ fallbackModel: 'gemini-4-argon-high' })
  const inboundArgs = {
    CommandLine: 'ls -la',
    _client_toolSummary: 'list dir',
    toolSummary: 'injected',
    WaitMsBeforeAsync: 0,
  }
  for (const ev of [
    { kind: 'start', responseId: 'rc1', model: 'gemini-4-argon-high' },
    { kind: 'tool_call', id: 'call_rc1', name: 'run_command', args: inboundArgs, signature: '' },
    { kind: 'stop', finishReason: 'STOP', stopReason: 'tool' },
  ]) {
    restore.push(ev, (out) => collector.push(out))
  }
  const turn = collector.result()
  assert.deepEqual(turn.toolCalls[0].args, {
    CommandLine: 'ls -la',
    toolSummary: 'list dir',
    WaitMsBeforeAsync: 0,
  })

  const chatJson = renderGeminiProtocolResponse('openai-chat', turn, {
    model: 'gemini-4-argon-high',
    restoreContext: ir.restoreContext,
  })
  const chatArgs = JSON.parse(chatJson.choices[0].message.tool_calls[0].function.arguments)
  assert.deepEqual(chatArgs, turn.toolCalls[0].args)
  assert.equal(chatArgs._client_toolSummary, undefined)

  const anthropicJson = renderGeminiProtocolResponse('anthropic', turn, {
    model: 'claude-sonnet-4-6',
    restoreContext: ir.restoreContext,
  })
  const anthropicInput = anthropicJson.content.find((b) => b.type === 'tool_use').input
  assert.deepEqual(anthropicInput, turn.toolCalls[0].args)

  const encoder = createGeminiProtocolStreamEncoder('openai-chat', {
    model: 'gemini-4-argon-high',
    restoreContext: ir.restoreContext,
  })
  const frames = []
  for (const ev of [
    { kind: 'start', responseId: 'rc1', model: 'gemini-4-argon-high' },
    { kind: 'tool_call', id: 'call_rc1', name: 'run_command', args: inboundArgs, signature: '' },
    { kind: 'stop', finishReason: 'STOP', stopReason: 'tool' },
  ]) {
    restore.push(ev, (out) => {
      const chunk = encoder.push(out)
      if (chunk) frames.push(chunk)
    })
  }
  frames.push(encoder.finish())
  const streamArgs = frames
    .map((line) => line.trim())
    .filter((line) => line.startsWith('data: '))
    .map((line) => {
      try {
        return JSON.parse(line.slice(6))
      } catch {
        return null
      }
    })
    .filter(Boolean)
    .flatMap((obj) => obj.choices?.[0]?.delta?.tool_calls || [])
    .map((tc) => (tc.function?.arguments ? JSON.parse(tc.function.arguments) : null))
    .filter(Boolean)
  assert.ok(streamArgs.length >= 1)
  assert.deepEqual(streamArgs.at(-1), turn.toolCalls[0].args)
})

test('avoidAgyBridgeParamCollisions leaves schemas without collisions unchanged', () => {
  const readFile = {
    type: 'object',
    properties: { path: { type: 'string' }, offset: { type: 'integer' } },
    required: ['path'],
  }
  const before = structuredClone(readFile)
  const afterSanitize = sanitizeGeminiSchema(readFile, { plain: true })
  const afterCollision = avoidAgyBridgeParamCollisions(afterSanitize)
  assert.deepEqual(afterCollision, afterSanitize)
  assert.deepEqual(before.properties, readFile.properties)

  const ir = parseInboundToGemini(
    'gemini',
    {
      contents: [{ role: 'user', parts: [{ text: 'read' }] }],
      tools: [{ functionDeclarations: [{ name: 'read_file', parameters: readFile }] }],
    },
    { routeModel: 'gemini-4-argon-high', routeStream: false },
  )
  const agReq = buildGeminiRequest(ir, { target: 'antigravity' })
  assert.deepEqual(agReq.tools[0].functionDeclarations[0].parameters.required, ['path'])
  assert.deepEqual(Object.keys(agReq.tools[0].functionDeclarations[0].parameters.properties), ['path', 'offset'])
})

test('parseInboundToGemini + buildGeminiRequest convert all 4 protocols with history hardening', () => {
  // 1. OpenAI Chat: developer system, signed tool call via extra_content, tool result, reasoning_effort, json_schema
  const chatSig = Buffer.from('chat-sig').toString('base64')
  const chatIr = parseInboundToGemini('openai-chat', {
    model: 'gemini-3-pro',
    stream: true,
    reasoning_effort: 'high',
    temperature: 0.2,
    max_completion_tokens: 1024,
    response_format: {
      type: 'json_schema',
      json_schema: { schema: { type: 'object', properties: { ok: { type: 'boolean' } } } },
    },
    tools: [
      {
        type: 'function',
        function: {
          name: '1get_weather',
          description: 'Weather lookup',
          parameters: { type: 'object', properties: { city: { type: 'string' } } },
        },
      },
    ],
    tool_choice: { type: 'function', function: { name: '1get_weather' } },
    messages: [
      { role: 'developer', content: 'Be terse.' },
      {
        role: 'user',
        content: [
          { type: 'text', text: 'Weather in Tokyo?' },
          { type: 'image_url', image_url: { url: 'data:image/png;base64,AAAA' } },
        ],
      },
      {
        role: 'assistant',
        tool_calls: [
          {
            id: 'call_w1',
            type: 'function',
            function: { name: '1get_weather', arguments: '{"city":"Tokyo"}' },
            extra_content: { google: { thought_signature: chatSig } },
          },
        ],
      },
      { role: 'tool', tool_call_id: 'call_w1', name: '1get_weather', content: '22C sunny' },
      // Duplicate tool result should be dropped.
      { role: 'tool', tool_call_id: 'call_w1', name: '1get_weather', content: 'duplicate' },
      { role: 'user', content: 'Summarize it.' },
    ],
  })
  assert.equal(chatIr.stream, true)
  assert.equal(chatIr.nativeTuiCompatible, false)
  assert.ok(chatIr.requiredCapabilities.includes('system_instruction'))
  assert.ok(chatIr.requiredCapabilities.includes('tools'))
  assert.ok(chatIr.requiredCapabilities.includes('generation_config'))
  assert.ok(chatIr.requiredCapabilities.includes('multi_turn'))

  const geminiReq = buildGeminiRequest(chatIr, { target: 'gemini' })
  assert.equal(geminiReq.systemInstruction.parts[0].text, 'Be terse.')
  assert.equal(geminiReq.tools[0].functionDeclarations[0].name, '_x_1get_weather')
  assert.ok(geminiReq.tools[0].functionDeclarations[0].parametersJsonSchema)
  assert.deepEqual(geminiReq.toolConfig, {
    functionCallingConfig: { mode: 'ANY', allowedFunctionNames: ['_x_1get_weather'] },
  })
  assert.equal(geminiReq.generationConfig.thinkingConfig.thinkingLevel, 'high')
  assert.equal(geminiReq.generationConfig.responseMimeType, 'application/json')
  // FunctionResponse and follow-up user text must be in separate user contents.
  assert.equal(geminiReq.contents.length, 4)
  assert.equal(geminiReq.contents[0].parts[1].inlineData.mimeType, 'image/png')
  assert.equal(geminiReq.contents[1].parts[0].thoughtSignature, chatSig)
  assert.equal(geminiReq.contents[2].parts.length, 1)
  assert.deepEqual(geminiReq.contents[2].parts[0].functionResponse.response, { output: '22C sunny' })
  assert.equal(geminiReq.contents[3].parts[0].text, 'Summarize it.')

  // Antigravity target uses plain OpenAPI parameters and `result` key.
  const agReq = buildGeminiRequest(chatIr, { target: 'antigravity' })
  assert.ok(agReq.tools[0].functionDeclarations[0].parameters)
  assert.equal(agReq.tools[0].functionDeclarations[0].parametersJsonSchema, undefined)
  assert.deepEqual(agReq.contents[2].parts[0].functionResponse.response, { result: '22C sunny' })

  // 2. OpenAI Responses: instructions, function_call + missing output -> synthetic interrupted tool note
  const respIr = parseInboundToGemini('openai-responses', {
    model: 'gemini-2.5-flash',
    stream: false,
    instructions: 'Act as coder.',
    max_output_tokens: 200,
    reasoning: { effort: 'low' },
    input: [
      { type: 'message', role: 'user', content: [{ type: 'input_text', text: 'Run check' }] },
      { type: 'reasoning', summary: [{ type: 'summary_text', text: 'ignored foreign thought' }] },
      { type: 'function_call', call_id: 'fc_unanswered', name: 'run_check', arguments: '{"fast":true}' },
    ],
  })
  const respGemini = buildGeminiRequest(respIr, { target: 'gemini' })
  assert.equal(respGemini.generationConfig.thinkingConfig.thinkingBudget, 4096)
  // Unanswered function_call gets paired with synthetic functionResponse.
  assert.equal(respGemini.contents[1].parts[0].thoughtSignature, SKIP_THOUGHT_SIGNATURE)
  assert.equal(respGemini.contents[2].role, 'user')
  assert.equal(respGemini.contents[2].parts[0].functionResponse.id, 'fc_unanswered')
  assert.match(respGemini.contents[2].parts[0].functionResponse.response.output, /interrupted/i)

  // 3. Anthropic Messages: Google direct (`target: 'gemini'`) exempts billing header from WAF stripping
  //    while CRAGGemini (`target: 'antigravity'`) strips it; signed tool_use ID unpacked, error tool_result
  const anthSig = Buffer.from('anth-sig').toString('base64')
  const signedAnthId = signedToolCallId('toolu_9', anthSig)
  const anthIr = parseInboundToGemini('anthropic', {
    model: 'gemini-2.5-pro',
    max_tokens: 300,
    system: [{ type: 'text', text: 'x-anthropic-billing-header: cc=123\nReal system prompt' }],
    thinking: { type: 'enabled', budget_tokens: 6000 },
    tools: [
      {
        name: 'bash',
        description: 'Run shell',
        input_schema: { type: 'object', properties: { cmd: { type: 'string' } } },
      },
    ],
    messages: [
      { role: 'user', content: [{ type: 'text', text: 'List files' }] },
      {
        role: 'assistant',
        content: [
          { type: 'thinking', thinking: 'ignored' },
          { type: 'tool_use', id: signedAnthId, name: 'bash', input: { cmd: 'ls' } },
        ],
      },
      {
        role: 'user',
        content: [
          { type: 'tool_result', tool_use_id: signedAnthId, content: 'permission denied', is_error: true },
          { type: 'text', text: 'Try again' },
        ],
      },
    ],
  })
  const anthGemini = buildGeminiRequest(anthIr, { target: 'gemini' })
  assert.equal(anthGemini.systemInstruction.parts[0].text, 'x-anthropic-billing-header: cc=123\nReal system prompt')
  const anthAntigravity = buildGeminiRequest(anthIr, { target: 'antigravity', model: 'gemini-2.5-pro' })
  assert.equal(anthAntigravity.systemInstruction.parts[0].text, 'Real system prompt')
  assert.equal(anthGemini.generationConfig.thinkingConfig.thinkingBudget, 6000)
  assert.equal(anthGemini.contents[1].parts[0].functionCall.id, 'toolu_9')
  assert.equal(anthGemini.contents[1].parts[0].thoughtSignature, anthSig)
  // Tool result and user text split into consecutive user contents.
  assert.deepEqual(anthGemini.contents[2].parts[0].functionResponse.response, { error: 'permission denied' })
  assert.equal(anthGemini.contents[3].parts[0].text, 'Try again')

  // 4. Google Gemini native snake_case + model-first boundary hardening
  const nativeIr = parseInboundToGemini(
    'gemini',
    {
      contents: [{ role: 'model', parts: [{ text: 'orphan model turn' }] }],
      tools: [{ google_search: {} }],
    },
    { routeModel: 'gemini-2.5-pro', routeStream: true },
  )
  const nativeReq = buildGeminiRequest(nativeIr, { target: 'gemini' })
  assert.equal(nativeReq.contents[0].role, 'user')
  assert.equal(nativeReq.contents[1].role, 'model')
  assert.equal(nativeReq.contents[2].role, 'user')
  assert.deepEqual(nativeReq.tools, [{ googleSearch: {} }])
})

test('classifyGeminiCapabilities enforces strict CRAG native_tui admission', () => {
  const plain = parseInboundToGemini('openai-chat', {
    model: 'gemini-2.5-flash',
    messages: [{ role: 'user', content: 'Hello Gemini!' }],
  })
  assert.equal(plain.nativeTuiCompatible, true)
  assert.deepEqual(plain.requiredCapabilities, [])
  assert.equal(plain.plainText, 'Hello Gemini!')

  // Slash command must not be admitted to native TUI.
  const slash = parseInboundToGemini('openai-chat', {
    model: 'gemini-2.5-flash',
    messages: [{ role: 'user', content: 'please run /quit' }],
  })
  assert.equal(slash.nativeTuiCompatible, false)
  assert.deepEqual(slash.requiredCapabilities, ['full_gemini_api'])
  assert.equal(slash.plainText, null)

  // Any extra parameter requires non-TUI capability.
  const withTemp = parseInboundToGemini('openai-chat', {
    model: 'gemini-2.5-flash',
    temperature: 0.7,
    messages: [{ role: 'user', content: 'Hello' }],
  })
  assert.equal(withTemp.nativeTuiCompatible, false)
  assert.ok(withTemp.requiredCapabilities.includes('generation_config'))

  // Gemini session validates strict shape.
  const session = parseInboundToGemini('gemini-session', { model: 'gemini-2.5-flash', input: 'hi' })
  assert.equal(session.nativeTuiCompatible, true)
  assert.throws(
    () => parseInboundToGemini('gemini-session', { model: 'gemini-2.5-flash', input: 'hi', temperature: 0.5 }),
    (err) => err.code === 'gemini_unsupported_turn' && err.status === 400,
  )
  assert.equal(classifyGeminiCapabilities(session).plainText, 'hi')
})

test('an empty safetySettings or cachedContent requests nothing and stays on the plain-text path (#1703)', () => {
  const ROUTE = { routeModel: 'gemini-2.5-flash' }
  const base = { contents: [{ role: 'user', parts: [{ text: 'Reply exactly: CONTROL_OK' }] }] }

  // Control: the same turn without the field is admitted.
  const control = parseInboundToGemini('gemini', { ...base }, ROUTE)
  assert.equal(control.nativeTuiCompatible, true)
  assert.equal(control.plainText, 'Reply exactly: CONTROL_OK')

  // An empty array carries no safety configuration at all, so it must not pull in
  // `generation_config`: doing so nulls `plainText`, and scheduler.mjs then answers
  // 400 gemini_unsupported_turn for a turn the native transport could have served.
  const emptySafety = parseInboundToGemini('gemini', { ...base, safetySettings: [] }, ROUTE)
  assert.equal(emptySafety.nativeTuiCompatible, true)
  assert.deepEqual(emptySafety.requiredCapabilities, [])
  assert.deepEqual(emptySafety.unsupportedFields, [])
  assert.equal(emptySafety.plainText, 'Reply exactly: CONTROL_OK')

  // Same reasoning for an empty cached-content name.
  const emptyCache = parseInboundToGemini('gemini', { ...base, cachedContent: '' }, ROUTE)
  assert.equal(emptyCache.nativeTuiCompatible, true)
  assert.deepEqual(emptyCache.requiredCapabilities, [])
  assert.equal(emptyCache.plainText, 'Reply exactly: CONTROL_OK')

  // A non-empty threshold is real configuration: it still requires the capability,
  // but the field is now named so the caller knows what to drop.
  const threshold = { category: 'HARM_CATEGORY_HARASSMENT', threshold: 'BLOCK_MEDIUM_AND_ABOVE' }
  const realSafety = parseInboundToGemini('gemini', { ...base, safetySettings: [threshold] }, ROUTE)
  assert.equal(realSafety.nativeTuiCompatible, false)
  assert.ok(realSafety.requiredCapabilities.includes('generation_config'))
  assert.ok(realSafety.unsupportedFields.includes('safetySettings'))
  assert.equal(realSafety.plainText, null)

  const realCache = parseInboundToGemini('gemini', { ...base, cachedContent: 'cachedContents/abc123' }, ROUTE)
  assert.ok(realCache.requiredCapabilities.includes('generation_config'))
  assert.ok(realCache.unsupportedFields.includes('cachedContent'))

  // Other capabilities name their own caller-visible field too.
  const sysInstruction = { parts: [{ text: 'be terse' }] }
  const withSystem = parseInboundToGemini('gemini', { ...base, systemInstruction: sysInstruction }, ROUTE)
  assert.ok(withSystem.unsupportedFields.includes('systemInstruction'))
  const withTools = parseInboundToGemini('gemini', { ...base, tools: [{ googleSearch: {} }] }, ROUTE)
  assert.ok(withTools.unsupportedFields.includes('tools'))
})

test('SSE decoder, collector, non-streaming renderers, and streaming encoders work across all 4 protocols', () => {
  const thoughtSig = Buffer.from('thought-sig-1').toString('base64')
  const toolSig = Buffer.from('tool-sig-1').toString('base64')
  const rawSse = [
    ': keepalive\r\n\r\n',
    `data: ${JSON.stringify({
      response: {
        responseId: 'resp_001',
        modelVersion: 'gemini-2.5-pro',
        candidates: [
          { content: { role: 'model', parts: [{ text: 'Thinking...', thought: true, thoughtSignature: thoughtSig }] } },
        ],
        usageMetadata: { promptTokenCount: 100, cachedContentTokenCount: 40 },
      },
    })}\n\n`,
    `data: ${JSON.stringify({
      response: {
        candidates: [
          {
            content: {
              role: 'model',
              parts: [
                { text: 'Answer part 1. ' },
                {
                  functionCall: { id: 'fc_9', name: 'default_api:search_docs', args: { q: 'crag' } },
                  thoughtSignature: toolSig,
                },
              ],
            },
            groundingMetadata: {
              webSearchQueries: ['crag protocol'],
              groundingChunks: [{ web: { uri: 'https://example.test/crag', title: 'CRAG Docs' } }],
            },
            finishReason: 'STOP',
          },
        ],
        usageMetadata: {
          promptTokenCount: 100,
          cachedContentTokenCount: 40,
          candidatesTokenCount: 25,
          thoughtsTokenCount: 15,
          totalTokenCount: 140,
        },
      },
    })}\n\n`,
  ].join('')

  const decoder = createGeminiEventDecoder({ fallbackModel: 'gemini-2.5-pro' })
  const collector = createGeminiCollector({ fallbackModel: 'gemini-2.5-pro' })
  const encoders = {
    gemini: createGeminiProtocolStreamEncoder('gemini', { model: 'gemini-2.5-pro' }),
    'openai-chat': createGeminiProtocolStreamEncoder('openai-chat', { model: 'gemini-2.5-pro' }),
    'openai-responses': createGeminiProtocolStreamEncoder('openai-responses', { model: 'gemini-2.5-pro' }),
    anthropic: createGeminiProtocolStreamEncoder('anthropic', { model: 'gemini-2.5-pro' }),
  }
  const outputs = { gemini: '', 'openai-chat': '', 'openai-responses': '', anthropic: '' }

  const splitter = createSseFrameSplitter((frame) => {
    decoder.decodeSseFrame(frame, (event) => {
      collector.push(event)
      for (const proto of Object.keys(encoders)) {
        outputs[proto] += encoders[proto].push(event)
      }
    })
  })
  // Push in irregular chunks to verify incremental framing.
  for (let i = 0; i < rawSse.length; i += 23) {
    splitter.push(rawSse.slice(i, i + 23))
  }
  splitter.flush()
  for (const proto of Object.keys(encoders)) {
    outputs[proto] += encoders[proto].finish()
  }

  const collected = collector.result()
  assert.equal(collected.sawFinish, true)
  assert.equal(collected.thinking, 'Thinking...')
  assert.equal(collected.text, 'Answer part 1. ')
  assert.equal(collected.toolCalls.length, 1)
  assert.equal(collected.toolCalls[0].name, 'search_docs')
  assert.equal(collected.stopReason, 'tool')
  assert.deepEqual(collected.usage, {
    input_tokens: 60,
    output_tokens: 40,
    cache_read_tokens: 40,
    cache_creation_input_tokens: 0,
    reasoning_tokens: 15,
    total_tokens: 140,
  })

  // Verify usage helpers
  assert.deepEqual(
    normalizeGeminiUsage({
      promptTokenCount: 100,
      cachedContentTokenCount: 40,
      candidatesTokenCount: 25,
      thoughtsTokenCount: 15,
      totalTokenCount: 140,
    }),
    collected.usage,
  )
  assert.equal(toGoogleUsageMetadata(collected.usage).cachedContentTokenCount, 40)
  assert.equal(toOpenAIChatUsage(collected.usage).completion_tokens_details.reasoning_tokens, 15)
  assert.equal(toOpenAIResponsesUsage(collected.usage).input_tokens_details.cached_tokens, 40)
  assert.equal(toAnthropicUsage(collected.usage).cache_read_input_tokens, 40)

  // Non-streaming renderers across all 5 protocols
  const gemJson = renderGeminiProtocolResponse('gemini', collected, { model: 'gemini-2.5-pro' })
  assert.equal(gemJson.candidates[0].groundingMetadata.webSearchQueries[0], 'crag protocol')
  assert.equal(gemJson.candidates[0].content.parts[0].thoughtSignature, thoughtSig)

  const chatJson = renderGeminiProtocolResponse('openai-chat', collected, { model: 'gemini-2.5-pro' })
  assert.equal(chatJson.choices[0].finish_reason, 'tool_calls')
  assert.equal(chatJson.choices[0].message.reasoning_content, 'Thinking...')
  assert.equal(chatJson.choices[0].message.tool_calls[0].extra_content.google.thought_signature, toolSig)
  assert.deepEqual(unsignedToolCallId(chatJson.choices[0].message.tool_calls[0].id), { id: 'fc_9', signature: toolSig })

  const respJson = renderGeminiProtocolResponse('openai-responses', collected, { model: 'gemini-2.5-pro' })
  assert.equal(
    respJson.output.some((item) => item.type === 'reasoning'),
    true,
  )
  assert.equal(
    respJson.output.some((item) => item.type === 'function_call' && item.name === 'search_docs'),
    true,
  )

  const anthJson = renderGeminiProtocolResponse('anthropic', collected, { model: 'gemini-2.5-pro' })
  assert.equal(anthJson.stop_reason, 'tool_use')
  assert.equal(anthJson.content[0].type, 'thinking')
  assert.equal(anthJson.content[0].signature, thoughtSig)
  assert.equal(anthJson.content[2].type, 'tool_use')
  assert.deepEqual(unsignedToolCallId(anthJson.content[2].id), { id: 'fc_9', signature: toolSig })

  const sessJson = renderGeminiProtocolResponse('gemini-session', collected, {
    model: 'gemini-2.5-pro',
    sessionId: 's1',
    accountId: 'acc1',
  })
  assert.equal(sessJson.id, 's1')
  assert.equal(sessJson.account_id, 'acc1')
  assert.equal(sessJson.tool_calls[0].name, 'search_docs')

  // Streaming wire outputs across all 4 protocols
  assert.match(outputs.gemini, /"thoughtSignature":/)
  assert.match(outputs.gemini, /"groundingMetadata":/)
  assert.match(outputs['openai-chat'], /"reasoning_content":"Thinking\.\.\."/)
  assert.match(outputs['openai-chat'], /"finish_reason":"tool_calls"/)
  assert.match(outputs['openai-chat'], /data: \[DONE\]\n\n$/)
  assert.match(outputs['openai-responses'], /event: response\.reasoning_summary_text\.delta/)
  assert.match(outputs['openai-responses'], /event: response\.function_call_arguments\.done/)
  assert.match(outputs['openai-responses'], /event: response\.completed/)
  assert.match(outputs.anthropic, /event: message_start/)
  assert.match(outputs.anthropic, /"type":"signature_delta"/)
  assert.match(outputs.anthropic, /"type":"input_json_delta"/)
  assert.match(outputs.anthropic, /"stop_reason":"tool_use"/)
  assert.match(outputs.anthropic, /event: message_stop/)
})

test('error formatting produces protocol-native JSON and SSE errors', () => {
  const gemErr = formatGeminiProtocolError('gemini', 429, 'gemini_quota_exhausted', 'quota exhausted')
  assert.equal(gemErr.error.status, 'RESOURCE_EXHAUSTED')
  assert.equal(gemErr.error.details[0].reason, 'gemini_quota_exhausted')

  const anthErr = formatGeminiProtocolError('anthropic', 400, 'gemini_unsupported_turn', 'bad turn')
  assert.equal(anthErr.type, 'error')
  assert.equal(anthErr.error.type, 'invalid_request_error')

  assert.match(
    formatGeminiProtocolStreamError('anthropic', 502, 'gemini_inference_failed', 'boom'),
    /^event: error\ndata: /,
  )
  assert.match(
    formatGeminiProtocolStreamError('openai-responses', 502, 'gemini_inference_failed', 'boom'),
    /^event: error\ndata: /,
  )
  assert.match(
    formatGeminiProtocolStreamError('openai-chat', 502, 'gemini_inference_failed', 'boom'),
    /data: \[DONE\]\n\n$/,
  )
  assert.equal(
    parseGeminiSseFrame('data: {"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"slow down"}}\n\n').status,
    429,
  )

  // context_length_exceeded maps to protocol-standard compact-trigger errors across all 4 protocols.
  const overflowDetails = { reason: 'context_length_exceeded', retryable: false }
  const overflowMsg = 'The input token count exceeds the maximum number of tokens allowed for this model.'
  const chatOverflow = formatGeminiProtocolError(
    'openai-chat',
    400,
    'gemini_invalid_request',
    overflowMsg,
    overflowDetails,
  )
  assert.equal(chatOverflow.error.type, 'invalid_request_error')
  assert.equal(chatOverflow.error.code, 'context_length_exceeded')
  assert.equal(chatOverflow.error.message, overflowMsg)

  const respOverflow = formatGeminiProtocolError(
    'openai-responses',
    400,
    'gemini_invalid_request',
    overflowMsg,
    overflowDetails,
  )
  assert.equal(respOverflow.error.type, 'invalid_request_error')
  assert.equal(respOverflow.error.code, 'context_length_exceeded')

  const anthOverflow = formatGeminiProtocolError(
    'anthropic',
    400,
    'gemini_invalid_request',
    overflowMsg,
    overflowDetails,
  )
  assert.equal(anthOverflow.type, 'error')
  assert.equal(anthOverflow.error.type, 'invalid_request_error')
  assert.equal(anthOverflow.error.code, 'context_length_exceeded')
  assert.equal(anthOverflow.error.message, `prompt is too long: ${overflowMsg}`)

  const anthAlreadyPrefixed = formatGeminiProtocolError(
    'anthropic',
    400,
    'context_length_exceeded',
    'prompt is too long: 210000 tokens > 200000 maximum',
  )
  assert.equal(anthAlreadyPrefixed.error.message, 'prompt is too long: 210000 tokens > 200000 maximum')

  const gemOverflow = formatGeminiProtocolError('gemini', 400, 'gemini_invalid_request', overflowMsg, overflowDetails)
  assert.equal(gemOverflow.error.code, 400)
  assert.equal(gemOverflow.error.status, 'INVALID_ARGUMENT')

  assert.match(
    formatGeminiProtocolStreamError('openai-chat', 400, 'gemini_invalid_request', overflowMsg, overflowDetails),
    /"code":"context_length_exceeded"/,
  )
  assert.match(
    formatGeminiProtocolStreamError('anthropic', 400, 'gemini_invalid_request', overflowMsg, overflowDetails),
    /"message":"prompt is too long: /,
  )
})

test('hardened tool-call ID signing, data URLs, native thinking round-trip, and SSE error status', () => {
  // Tool call ID containing an earlier false `__ts1__` marker still unpacks real signature suffix.
  const sig = Buffer.from('sig-with-false-prefix').toString('base64')
  const embedded = signedToolCallId('call__ts1__x', sig)
  assert.deepEqual(unsignedToolCallId(embedded), { id: 'call__ts1__x', signature: sig })

  // Zero-digit marker and non-canonical base64url must fail closed.
  assert.deepEqual(unsignedToolCallId('call__ts__YWJj'), { id: 'call__ts__YWJj', signature: '' })
  assert.deepEqual(unsignedToolCallId('call__ts4__YWJ='), { id: 'call__ts4__YWJ=', signature: '' })

  // Malformed percent-encoding in non-base64 data URL does not throw uncaught URIError.
  assert.throws(
    () =>
      parseInboundToGemini('openai-chat', {
        model: 'gemini-2.5-flash',
        messages: [{ role: 'user', content: [{ type: 'image_url', image_url: { url: 'data:text/plain,%ZZ' } }] }],
      }),
    (err) => err.code === 'gemini_invalid_request' && err.status === 400,
  )

  // Native Gemini signed thinking parts round-trip on Gemini target, while unsigned/Claude drop them.
  const nativeSig = Buffer.from('native-thought-sig').toString('base64')
  const nativeIr = parseInboundToGemini(
    'gemini',
    {
      contents: [
        { role: 'user', parts: [{ text: 'Solve 2+2' }] },
        {
          role: 'model',
          parts: [
            { text: 'Signed thought', thought: true, thoughtSignature: nativeSig },
            { text: 'Unsigned thought', thought: true },
            { text: '4' },
          ],
        },
        { role: 'user', parts: [{ text: 'Now +3' }] },
      ],
    },
    { routeModel: 'gemini-2.5-pro' },
  )
  const gemOut = buildGeminiRequest(nativeIr, { target: 'gemini' })
  assert.deepEqual(gemOut.contents[1].parts, [
    { text: 'Signed thought', thought: true, thoughtSignature: nativeSig },
    { text: '4' },
  ])
  const claudeOut = buildGeminiRequest(nativeIr, { target: 'antigravity', model: 'claude-sonnet-4-5' })
  assert.deepEqual(claudeOut.contents[1].parts, [{ text: '4' }])

  // `event: error` frames keep integer HTTP status even when `error.code` is a string.
  const strCodeErr = parseGeminiSseFrame(
    'event: error\ndata: {"error":{"code":"gemini_quota_exhausted","message":"limit"}}\n\n',
  )
  assert.equal(strCodeErr.kind, 'error')
  assert.equal(strCodeErr.status, 502)
  assert.equal(strCodeErr.code, 'gemini_quota_exhausted')

  const explicitStatusErr = parseGeminiSseFrame(
    'event: error\ndata: {"status":429,"error":{"code":"gemini_quota_exhausted","message":"limit"}}\n\n',
  )
  assert.equal(explicitStatusErr.status, 429)
  assert.equal(explicitStatusErr.code, 'gemini_quota_exhausted')
})

test('SSE splitter preserves split multi-byte UTF-8 and Anthropic stream separates signed thinking + final usage', () => {
  // Split raw UTF-8 bytes mid-character (3-byte CJK + 4-byte emoji).
  const payload = Buffer.from('data: {"text":"你好世界🚀"}\n\n', 'utf8')
  const frames = []
  const splitter = createSseFrameSplitter((frame) => frames.push(frame))
  for (let i = 0; i < payload.length; i += 2) {
    splitter.push(payload.subarray(i, i + 2))
  }
  splitter.flush()
  assert.equal(frames.length, 1)
  assert.equal(JSON.parse(frames[0].slice(6).trim()).text, '你好世界🚀')

  // Multiple signed thinking parts do not overwrite signatures in collector or merge blocks in Anthropic SSE.
  const sig1 = Buffer.from('thought-sig-one').toString('base64')
  const sig2 = Buffer.from('thought-sig-two').toString('base64')
  const events = [
    { kind: 'start', responseId: 'r_multi', model: 'gemini-2.5-pro' },
    { kind: 'thinking', text: 'Part A' },
    { kind: 'thinking_signature', signature: sig1 },
    { kind: 'thinking', text: 'Part B' },
    { kind: 'thinking_signature', signature: sig2 },
    { kind: 'text', text: 'Final answer' },
    {
      kind: 'usage',
      usage: { input_tokens: 120, output_tokens: 30, cache_read_tokens: 45, reasoning_tokens: 10, total_tokens: 195 },
    },
    { kind: 'stop', stopReason: 'stop', finishReason: 'STOP' },
  ]
  const collector = createGeminiCollector({ fallbackModel: 'gemini-2.5-pro' })
  const encoder = createGeminiProtocolStreamEncoder('anthropic', { model: 'gemini-2.5-pro' })
  let sseOut = ''
  for (const ev of events) {
    collector.push(ev)
    sseOut += encoder.push(ev)
  }
  sseOut += encoder.finish()

  const collected = collector.result()
  const thinkingParts = collected.parts.filter((p) => p.kind === 'thinking')
  assert.deepEqual(thinkingParts, [
    { kind: 'thinking', text: 'Part A', signature: sig1 },
    { kind: 'thinking', text: 'Part B', signature: sig2 },
  ])

  // Parse emitted Anthropic SSE frames to verify block boundaries and final message_delta usage.
  const parsedSse = sseOut
    .trim()
    .split('\n\n')
    .map((block) => {
      const lines = block.split('\n')
      return {
        event: lines[0].replace(/^event:\s*/, ''),
        data: JSON.parse(lines[1].replace(/^data:\s*/, '')),
      }
    })
  const thinkingStarts = parsedSse.filter(
    (e) => e.event === 'content_block_start' && e.data.content_block.type === 'thinking',
  )
  assert.equal(thinkingStarts.length, 2)
  assert.equal(thinkingStarts[0].data.index, 0)
  assert.equal(thinkingStarts[1].data.index, 1)

  const sig1Idx = parsedSse.findIndex(
    (e) => e.data?.delta?.type === 'signature_delta' && e.data.delta.signature === sig1,
  )
  const stop0Idx = parsedSse.findIndex((e) => e.event === 'content_block_stop' && e.data.index === 0)
  const start1Idx = parsedSse.findIndex((e) => e.event === 'content_block_start' && e.data.index === 1)
  assert.ok(sig1Idx > 0 && stop0Idx > sig1Idx && start1Idx > stop0Idx)

  const msgDelta = parsedSse.find((e) => e.event === 'message_delta')
  assert.deepEqual(msgDelta.data.usage, {
    input_tokens: 120,
    output_tokens: 30,
    cache_read_input_tokens: 45,
  })
})

function passesCragValidText(text) {
  if (typeof text !== 'string' || !text.trim() || !text.isWellFormed()) return false
  if (/[^\P{Cc}\n\r\t]/u.test(text)) return false
  return !text.split(/\p{White_Space}+/u).some((word) => word.startsWith('/'))
}

test('antigravity target sanitizes CLI slash tokens by default for legacy kernels and preserves raw paths when escapeSlashes=false', () => {
  assert.equal(stripIllegalControlChars('\x1b[31mFAIL\x1b[0m\x00\x08\x7f\u0085\nok\t!'), 'FAIL\nok\t!')
  assert.equal(escapeNativeTuiSlashes('https://example.test/a foo/bar'), 'https://example.test/a foo/bar')
  assert.ok(
    passesCragValidText(sanitizeNativeTuiText('/quit\n/clear a / b // comment /mnt/x/vm2api \x1b[32mOK\x1b[0m')),
  )

  // Claude Code multi-turn payload with slash paths, ANSI logs, billing headers,
  // server_tool_use/web_search_tool_result, mid-conversation system, empty tool_result, and trailing empty assistant.
  const anthIr = parseInboundToGemini('anthropic', {
    model: 'gemini-3.8-flash-high',
    max_tokens: 1024,
    system: [
      { type: 'text', text: 'x-anthropic-billing-header: cc_version=2.1; cch=abc' },
      {
        type: 'text',
        text: 'Inspect /etc/hosts\x1b[33m carefully\x1b[0m.\n```\nx-anthropic-billing-header: keep-in-code\n```',
      },
    ],
    messages: [
      { role: 'system', content: 'Leading system rule.' },
      {
        role: 'user',
        content: [
          { type: 'text', text: '(no content)' },
          {
            type: 'text',
            text: 'x-anthropic-billing-header: cc_version=2.1; cch=abc\nRead /mnt/x/vm2api/src/server.mjs and check a / b\x00',
          },
        ],
      },
      {
        role: 'assistant',
        content: [
          { type: 'server_tool_use', id: 'srv_1', name: 'web_search', input: { query: 'test' } },
          { type: 'web_search_tool_result', tool_use_id: 'srv_1', content: [] },
          {
            type: 'tool_use',
            id: 'toolu_1',
            name: 'read_file',
            input: { path: '/mnt/x/vm2api/src/server.mjs', stale: '[undefined]' },
          },
          { type: 'tool_use', id: 'toolu_2', name: 'run_cmd', input: {} },
        ],
      },
      {
        role: 'user',
        content: [
          { type: 'tool_result', tool_use_id: 'toolu_1', content: '\x1b[32mOK\x1b[0m at /mnt/x/vm2api/src/server.mjs' },
          { type: 'tool_result', tool_use_id: 'toolu_2', content: '', is_error: true },
        ],
      },
      { role: 'system', content: 'Mid-turn reminder for /tmp/work' },
      { role: 'assistant', content: [{ type: 'text', text: '   ' }] },
    ],
  })

  const agReq = buildGeminiRequest(anthIr, { target: 'antigravity' })

  // System instruction strips billing header & ANSI/control chars, keeps fenced code & legitimate `/` paths.
  assert.ok(agReq.systemInstruction.parts[0].text.includes('Inspect /etc/hosts carefully.'))
  assert.ok(agReq.systemInstruction.parts[0].text.includes('Leading system rule.'))
  assert.ok(agReq.systemInstruction.parts[0].text.includes('x-anthropic-billing-header: keep-in-code'))
  assert.ok(!agReq.systemInstruction.parts[0].text.includes('cc_version=2.1'))
  assert.equal(/[^\P{Cc}\n\r\t]/u.test(agReq.systemInstruction.parts[0].text), false)

  // Trailing empty assistant turn popped; final turn is user with valid CRAGGemini text.
  assert.equal(agReq.contents[agReq.contents.length - 1].role, 'user')

  // Tool call args preserve literal absolute path and strip `[undefined]` keys.
  const fcTurn = agReq.contents.find((c) => c.parts.some((p) => p.functionCall))
  const firstFc = fcTurn.parts.find((p) => p.functionCall)
  assert.deepEqual(firstFc.functionCall.args, { path: '/mnt/x/vm2api/src/server.mjs' })

  // Every text part and functionResponse string passes CRAGGemini's valid_text check.
  for (const turn of agReq.contents) {
    for (const part of turn.parts) {
      if (typeof part.text === 'string') {
        assert.ok(passesCragValidText(part.text), `Expected CRAGGemini-safe text, got: ${JSON.stringify(part.text)}`)
      }
      if (part.functionResponse) {
        const serialized = JSON.stringify(part.functionResponse.response)
        assert.ok(
          passesCragValidText(`[Tool Result \`${part.functionResponse.name}\`]: ${serialized}`),
          `Expected CRAGGemini-safe tool response, got: ${serialized}`,
        )
      }
    }
  }
  const frTurn = agReq.contents.find((c) => c.parts.some((p) => p.functionResponse))
  assert.deepEqual(frTurn.parts[1].functionResponse.response, {
    error: 'Tool execution failed with no output.',
    is_error: true,
  })
  assert.equal(frTurn.parts[0].functionResponse.response.result, 'OK at \u200B/mnt/x/vm2api/src/server.mjs')

  // When target declares new ACP wire capability (escapeSlashes: false), literal paths stay ZWSP-free.
  const cleanAgReq = buildGeminiRequest(anthIr, { target: 'antigravity', escapeSlashes: false })
  const cleanFrTurn = cleanAgReq.contents.find((c) => c.parts.some((p) => p.functionResponse))
  assert.equal(cleanFrTurn.parts[0].functionResponse.response.result, 'OK at /mnt/x/vm2api/src/server.mjs')
  assert.equal(cleanFrTurn.parts[0].functionResponse.response.result.includes('\u200B'), false)

  // Billing-only or whitespace/placeholder-only user turn normalizes to fallback '.' instead of empty text.
  const emptyIr = parseInboundToGemini('anthropic', {
    model: 'gemini-3.8-flash-high',
    messages: [{ role: 'user', content: [{ type: 'text', text: 'x-anthropic-billing-header: cc_version=2; cch=1' }] }],
  })
  const emptyAg = buildGeminiRequest(emptyIr, { target: 'antigravity' })
  assert.deepEqual(emptyAg.contents, [{ role: 'user', parts: [{ text: '.' }] }])
  assert.ok(passesCragValidText(emptyAg.contents[0].parts[0].text))
})

test('antigravity target strips CRAGGemini-disallowed fields (safetySettings, cachedContent, fileData, unsupported googleTools, non-standard schema types, invalid imageConfig)', () => {
  const CRAGGEMINI_ALLOWED_KEYS = new Set([
    'model',
    'stream',
    'contents',
    'messages',
    'input',
    'system',
    'systemInstruction',
    'system_instruction',
    'instructions',
    'system_prompt_mode',
    'crag_prompt',
    'tools',
    'toolConfig',
    'tool_config',
    'tool_choice',
    'generationConfig',
    'generation_config',
    'web_search_options',
    'thinking',
    'max_tokens',
    'temperature',
    'top_p',
    'top_k',
    'stop',
    'stop_sequences',
    'conversation_id',
    'previous_response_id',
    'metadata',
    'parallel_tool_calls',
    'reasoning',
    'response_format',
    'subagents',
  ])
  const CRAGGEMINI_SCHEMA_TYPES = new Set(['string', 'number', 'integer', 'boolean', 'array', 'object'])

  // 1. Minimal @ai-sdk/google request with safetySettings + cachedContent + invalid imageConfig.
  const aiSdkPayload = {
    contents: [
      {
        role: 'user',
        parts: [
          { text: 'Check this file' },
          { fileData: { mimeType: 'application/pdf', fileUri: 'https://example.test/docs/spec.pdf' } },
        ],
      },
    ],
    generationConfig: {
      temperature: 0.2,
      maxOutputTokens: 1024,
      imageConfig: { aspectRatio: '99:99', imageSize: '8K' },
    },
    safetySettings: [
      { category: 'HARM_CATEGORY_HATE_SPEECH', threshold: 'BLOCK_NONE' },
      { category: 'HARM_CATEGORY_DANGEROUS_CONTENT', threshold: 'BLOCK_NONE' },
      { category: 'HARM_CATEGORY_HARASSMENT', threshold: 'BLOCK_NONE' },
      { category: 'HARM_CATEGORY_SEXUALLY_EXPLICIT', threshold: 'BLOCK_NONE' },
    ],
    cachedContent: 'cachedContents/abc123',
    tools: [
      {
        functionDeclarations: [
          {
            name: 'inspect_data',
            description: 'Inspect structured data',
            parameters: {
              type: 'OBJECT',
              properties: {
                score: { type: 'float' },
                count: { type: ['int64', 'null'] },
                flag: { type: 'bool' },
                anything: { type: 'any' },
                meta: { type: 'dict' },
                tags: { type: 'list', items: { type: 'string' } },
              },
              required: ['score', 'count'],
            },
          },
        ],
      },
    ],
  }

  const ir = parseInboundToGemini('gemini', aiSdkPayload, { routeModel: 'gemini-4-neon-high', routeStream: true })
  const agReq = buildGeminiRequest(ir, { target: 'antigravity' })

  for (const key of Object.keys(agReq)) {
    assert.ok(CRAGGEMINI_ALLOWED_KEYS.has(key), `Unexpected top-level key for CRAGGemini: ${key}`)
  }
  assert.equal('safetySettings' in agReq, false)
  assert.equal('cachedContent' in agReq, false)
  assert.equal('imageConfig' in (agReq.generationConfig || {}), false)

  // fileData downgraded to sanitized text reference instead of unsupported fileData part.
  assert.equal(
    agReq.contents.some((turn) => turn.parts.some((p) => 'fileData' in p)),
    false,
  )
  assert.ok(
    agReq.contents[0].parts.some(
      (p) => typeof p.text === 'string' && p.text.includes('https://example.test/docs/spec.pdf'),
    ),
  )

  // Non-standard schema types normalized or omitted so craggemini::project_tool_schema accepts them.
  const props = agReq.tools[0].functionDeclarations[0].parameters.properties
  assert.equal(props.score.type, 'number')
  assert.equal(props.count.type, 'integer')
  assert.equal(props.count.nullable, true)
  assert.equal(props.flag.type, 'boolean')
  assert.equal(props.anything.type, undefined)
  assert.equal(props.meta.type, 'object')
  assert.equal(props.tags.type, 'array')
  for (const prop of Object.values(props)) {
    if (prop.type !== undefined) {
      assert.ok(CRAGGEMINI_SCHEMA_TYPES.has(prop.type), `Invalid schema type for CRAGGemini: ${prop.type}`)
    }
  }

  // Direct Gemini API target still preserves real safetySettings, cachedContent, and fileData.
  const directReq = buildGeminiRequest(ir, { target: 'gemini' })
  assert.equal(directReq.safetySettings.length, 4)
  assert.equal(directReq.cachedContent, 'cachedContents/abc123')
  assert.equal(directReq.contents[0].parts[1].fileData.fileUri, 'https://example.test/docs/spec.pdf')

  // Empty safetySettings/cachedContent are omitted on both targets.
  const emptyCfgIr = parseInboundToGemini(
    'gemini',
    { contents: [{ role: 'user', parts: [{ text: 'hi' }] }], safetySettings: [], cachedContent: '' },
    { routeModel: 'gemini-4-neon-high', routeStream: false },
  )
  assert.equal('safetySettings' in buildGeminiRequest(emptyCfgIr, { target: 'gemini' }), false)
  assert.equal('cachedContent' in buildGeminiRequest(emptyCfgIr, { target: 'gemini' }), false)
  assert.equal('safetySettings' in buildGeminiRequest(emptyCfgIr, { target: 'antigravity' }), false)

  // Unsupported googleTools (codeExecution, googleMaps) filtered for antigravity; urlContext & googleSearch preserved.
  const googleToolsIr = parseInboundToGemini(
    'gemini',
    {
      contents: [{ role: 'user', parts: [{ text: 'search news' }] }],
      tools: [{ googleSearch: {} }, { urlContext: {} }, { codeExecution: {} }, { googleMaps: {} }],
    },
    { routeModel: 'gemini-4-neon-high', routeStream: false },
  )
  const agToolsReq = buildGeminiRequest(googleToolsIr, { target: 'antigravity' })
  assert.deepEqual(agToolsReq.tools, [{ googleSearch: {} }, { urlContext: {} }])

  const unsupportedOnlyIr = parseInboundToGemini(
    'gemini',
    {
      contents: [{ role: 'user', parts: [{ text: 'run python' }] }],
      tools: [{ codeExecution: {} }],
    },
    { routeModel: 'gemini-4-neon-high', routeStream: false },
  )
  assert.equal('tools' in buildGeminiRequest(unsupportedOnlyIr, { target: 'antigravity' }), false)
  assert.deepEqual(buildGeminiRequest(unsupportedOnlyIr, { target: 'gemini' }).tools, [{ codeExecution: {} }])
})

test('minimal CRAGGemini ingress strips non-image generationConfig & thoughts uniformly across all 4 protocols', () => {
  const MINIMAL_KEYS = new Set([
    'model',
    'contents',
    'systemInstruction',
    'tools',
    'toolConfig',
    'generationConfig',
    'conversation_id',
  ])
  const weatherSchema = {
    type: 'object',
    properties: {
      city: { type: 'string' },
      unit: { type: 'string', enum: ['c', 'f'] },
    },
    required: ['city'],
  }

  const samples = [
    [
      'gemini',
      {
        systemInstruction: { parts: [{ text: 'Be concise.' }] },
        contents: [
          { role: 'user', parts: [{ text: 'Check weather' }] },
          {
            role: 'model',
            parts: [
              { thought: true, text: 'internal thoughts' },
              { text: 'Sure', thoughtSignature: SKIP_THOUGHT_SIGNATURE },
            ],
          },
          { role: 'user', parts: [{ text: 'For Tokyo' }] },
        ],
        tools: [
          { functionDeclarations: [{ name: 'get_weather', description: 'Get weather', parameters: weatherSchema }] },
          { googleSearch: {} },
        ],
        generationConfig: {
          temperature: 0.7,
          topP: 0.9,
          topK: 40,
          maxOutputTokens: 256,
          stopSequences: ['STOP_HERE'],
          thinkingConfig: { thinkingLevel: 'high', includeThoughts: true },
          responseMimeType: 'application/json',
        },
        conversationId: 'conv_shared_01',
      },
      { routeModel: 'gemini-3-pro', routeStream: true },
    ],
    [
      'openai-chat',
      {
        model: 'gemini-3-pro',
        stream: true,
        temperature: 0.7,
        top_p: 0.9,
        max_tokens: 256,
        stop: ['STOP_HERE'],
        reasoning_effort: 'high',
        response_format: { type: 'json_object' },
        conversation_id: 'conv_shared_01',
        web_search_options: { search_context_size: 'low' },
        messages: [
          { role: 'system', content: 'Be concise.' },
          { role: 'user', content: 'Check weather' },
          { role: 'assistant', content: 'Sure' },
          { role: 'user', content: 'For Tokyo' },
        ],
        tools: [
          {
            type: 'function',
            function: { name: 'get_weather', description: 'Get weather', parameters: weatherSchema },
          },
        ],
      },
      {},
    ],
    [
      'openai-responses',
      {
        model: 'gemini-3-pro',
        stream: true,
        instructions: 'Be concise.',
        temperature: 0.7,
        top_p: 0.9,
        max_output_tokens: 256,
        reasoning: { effort: 'high' },
        text: { format: { type: 'json_object' } },
        conversation_id: 'conv_shared_01',
        input: [
          { type: 'message', role: 'user', content: [{ type: 'input_text', text: 'Check weather' }] },
          { type: 'message', role: 'assistant', content: [{ type: 'output_text', text: 'Sure' }] },
          { type: 'message', role: 'user', content: [{ type: 'input_text', text: 'For Tokyo' }] },
        ],
        tools: [
          { type: 'function', name: 'get_weather', description: 'Get weather', parameters: weatherSchema },
          { type: 'web_search' },
        ],
      },
      {},
    ],
    [
      'anthropic',
      {
        model: 'gemini-3-pro',
        stream: true,
        system: 'Be concise.',
        temperature: 0.7,
        top_p: 0.9,
        top_k: 40,
        max_tokens: 256,
        stop_sequences: ['STOP_HERE'],
        thinking: { type: 'enabled', budget_tokens: 4096 },
        output_format: { type: 'json_object' },
        conversation_id: 'conv_shared_01',
        messages: [
          { role: 'user', content: 'Check weather' },
          { role: 'assistant', content: 'Sure' },
          { role: 'user', content: 'For Tokyo' },
        ],
        tools: [
          { name: 'get_weather', description: 'Get weather', input_schema: weatherSchema },
          { type: 'web_search_20250305', name: 'web_search' },
        ],
      },
      {},
    ],
  ]

  const declSnapshots = []
  for (const [protocol, payload, opts] of samples) {
    const ir = parseInboundToGemini(protocol, payload, opts)
    const agReq = buildGeminiRequest(ir, { target: 'antigravity' })

    for (const key of Object.keys(agReq)) {
      assert.ok(MINIMAL_KEYS.has(key), `[${protocol}] unexpected key in minimal CRAGGemini body: ${key}`)
    }
    assert.equal('generationConfig' in agReq, false, `[${protocol}] non-image generationConfig must be stripped`)
    assert.equal('toolConfig' in agReq, false, `[${protocol}] redundant AUTO toolConfig should be omitted`)
    assert.equal(agReq.conversation_id, 'conv_shared_01')
    assert.equal(agReq.contents.length, 3, `[${protocol}] should preserve 3-turn history`)
    for (const turn of agReq.contents) {
      for (const part of turn.parts) {
        assert.notEqual(part.thought, true, `[${protocol}] thought history must be stripped`)
        assert.notEqual(part.thoughtSignature, SKIP_THOUGHT_SIGNATURE, `[${protocol}] dummy signature must be stripped`)
      }
    }
    assert.ok(agReq.systemInstruction.parts[0].text.includes('Be concise.'))
    assert.ok(agReq.systemInstruction.parts[0].text.includes('JSON'), `[${protocol}] json response format directive`)
    assert.equal(agReq.tools.length, 2, `[${protocol}] must combine functionDeclarations + googleSearch`)
    assert.deepEqual(agReq.tools[1], { googleSearch: {} })
    declSnapshots.push(agReq.tools[0].functionDeclarations[0])
  }

  for (let i = 1; i < declSnapshots.length; i += 1) {
    assert.deepEqual(
      declSnapshots[i],
      declSnapshots[0],
      'all 4 protocols must produce identical wire functionDeclaration',
    )
  }

  // tool_choice: none omits BOTH tools and toolConfig on antigravity
  const noneIr = parseInboundToGemini('openai-chat', {
    model: 'gemini-3-pro',
    messages: [{ role: 'user', content: 'hi' }],
    tools: [{ type: 'function', function: { name: 'get_weather', parameters: weatherSchema } }],
    tool_choice: 'none',
  })
  const noneAg = buildGeminiRequest(noneIr, { target: 'antigravity' })
  assert.equal('tools' in noneAg, false)
  assert.equal('toolConfig' in noneAg, false)

  // Image generation preserves ONLY image-specific generationConfig on antigravity
  const imgIr = parseInboundToGemini(
    'gemini',
    {
      contents: [{ role: 'user', parts: [{ text: 'Draw a cat' }] }],
      generationConfig: {
        temperature: 0.9,
        maxOutputTokens: 2048,
        responseModalities: ['TEXT', 'IMAGE'],
        imageConfig: { aspectRatio: '16:9', imageSize: '2K' },
        candidateCount: 2,
      },
    },
    { routeModel: 'gemini-3-pro', routeStream: false },
  )
  const imgAg = buildGeminiRequest(imgIr, { target: 'antigravity' })
  assert.deepEqual(imgAg.generationConfig, {
    responseModalities: ['TEXT', 'IMAGE'],
    imageConfig: { aspectRatio: '16:9', imageSize: '2K' },
    candidateCount: 2,
  })

  // Audio output requests fail closed with 400
  assert.throws(
    () =>
      parseInboundToGemini(
        'gemini',
        {
          contents: [{ role: 'user', parts: [{ text: 'speak' }] }],
          generationConfig: { responseModalities: ['AUDIO'] },
        },
        { routeModel: 'gemini-3-pro' },
      ),
    { status: 400 },
  )
  assert.throws(
    () =>
      parseInboundToGemini('openai-chat', {
        model: 'gemini-3-pro',
        modalities: ['text', 'audio'],
        messages: [{ role: 'user', content: 'speak' }],
      }),
    { status: 400 },
  )

  // Malformed non-object json_schema.schema fails closed with 400 across Chat, Responses, and Anthropic
  assert.throws(
    () =>
      parseInboundToGemini('openai-chat', {
        model: 'gemini-3-pro',
        messages: [{ role: 'user', content: 'count' }],
        response_format: { type: 'json_schema', json_schema: { name: 'answer', schema: 'object' } },
      }),
    { status: 400 },
  )
  assert.throws(
    () =>
      parseInboundToGemini('openai-responses', {
        model: 'gemini-3-pro',
        input: 'count',
        text: { format: { type: 'json_schema', schema: 'object' } },
      }),
    { status: 400 },
  )
  assert.throws(
    () =>
      parseInboundToGemini('anthropic', {
        model: 'gemini-3-pro',
        max_tokens: 128,
        messages: [{ role: 'user', content: 'count' }],
        output_format: { type: 'json_schema', schema: 'object' },
      }),
    { status: 400 },
  )
})

test('multi-protocol tool shapes align to wire declarations and restore natively in JSON and SSE', () => {
  // 1. OpenAI Chat custom tool + allowed_tools + legacy functions
  const chatCustomIr = parseInboundToGemini('openai-chat', {
    model: 'gemini-3-pro',
    messages: [{ role: 'user', content: 'Run SQL' }],
    tools: [
      { type: 'custom', custom: { name: 'sql.runner', description: 'Run SQL', format: { type: 'text' } } },
      { type: 'function', function: { name: 'ping', parameters: { type: 'object', properties: {} } } },
    ],
    tool_choice: {
      type: 'allowed_tools',
      allowed_tools: { mode: 'required', tools: [{ type: 'custom', custom: { name: 'sql.runner' } }] },
    },
  })
  const chatCustomAg = buildGeminiRequest(chatCustomIr, { target: 'antigravity' })
  const sqlWireName = chatCustomIr.tools[0].wireName
  assert.match(sqlWireName, /^[A-Za-z_][A-Za-z0-9_-]{0,63}$/)
  assert.equal(chatCustomAg.toolConfig.functionCallingConfig.mode, 'ANY')
  assert.deepEqual(chatCustomAg.toolConfig.functionCallingConfig.allowedFunctionNames, [sqlWireName])

  const customEvents = []
  const customRestore = createGeminiRestoreTransform(chatCustomIr.restoreContext, {
    target: 'antigravity',
    model: 'gemini-3-pro',
  })
  const customCollector = createGeminiCollector({ fallbackModel: 'gemini-3-pro' })
  const customEnc = createGeminiProtocolStreamEncoder('openai-chat', {
    model: 'gemini-3-pro',
    restoreContext: chatCustomIr.restoreContext,
  })
  const customSse = []
  for (const ev of [
    { kind: 'start', responseId: 'r1', model: 'gemini-3-pro' },
    {
      kind: 'tool_call',
      id: 'c1',
      signedId: 'c1',
      name: `mcp__craggemini__${sqlWireName}`,
      args: { input: 'SELECT 1' },
      signature: '',
    },
    { kind: 'stop', finishReason: 'STOP', stopReason: 'tool' },
  ]) {
    customRestore.push(ev, (out) => {
      customEvents.push(out)
      customCollector.push(out)
      const chunk = customEnc.push(out)
      if (chunk) customSse.push(chunk)
    })
  }
  customSse.push(customEnc.finish())
  const chatCustomJson = renderGeminiProtocolResponse('openai-chat', customCollector.result(), {
    model: 'gemini-3-pro',
    restoreContext: chatCustomIr.restoreContext,
  })
  assert.equal(chatCustomJson.choices[0].message.tool_calls[0].type, 'custom')
  assert.deepEqual(chatCustomJson.choices[0].message.tool_calls[0].custom, { name: 'sql.runner', input: 'SELECT 1' })
  assert.match(customSse.join(''), /"type":"custom".*"name":"sql\.runner".*"input":"SELECT 1"/)

  // Legacy functions -> message.function_call + finish_reason: 'function_call'
  const legacyIr = parseInboundToGemini('openai-chat', {
    model: 'gemini-3-pro',
    messages: [
      { role: 'user', content: 'lookup' },
      { role: 'assistant', function_call: { name: 'lookup_item', arguments: '{"id":1}' } },
      { role: 'function', name: 'lookup_item', content: '{"ok":true}' },
    ],
    functions: [{ name: 'lookup_item', parameters: { type: 'object', properties: { id: { type: 'integer' } } } }],
  })
  assert.equal(legacyIr.restoreContext.legacyFunctions, true)
  assert.equal(legacyIr.restoreContext.disableParallelTools, true)
  const legacyCollector = createGeminiCollector({ fallbackModel: 'gemini-3-pro' })
  const legacyRestore = createGeminiRestoreTransform(legacyIr.restoreContext, { target: 'antigravity' })
  for (const ev of [
    { kind: 'start', responseId: 'r2', model: 'gemini-3-pro' },
    { kind: 'tool_call', id: 'c2', signedId: 'c2', name: 'lookup_item', args: { id: 2 }, signature: '' },
    { kind: 'tool_call', id: 'c3', signedId: 'c3', name: 'lookup_item', args: { id: 3 }, signature: '' },
    { kind: 'stop', finishReason: 'STOP', stopReason: 'tool' },
  ]) {
    legacyRestore.push(ev, (out) => legacyCollector.push(out))
  }
  const legacyJson = renderGeminiProtocolResponse('openai-chat', legacyCollector.result(), {
    model: 'gemini-3-pro',
    restoreContext: legacyIr.restoreContext,
  })
  assert.equal(legacyJson.choices[0].finish_reason, 'function_call')
  assert.deepEqual(legacyJson.choices[0].message.function_call, { name: 'lookup_item', arguments: '{"id":2}' })
  assert.equal(legacyCollector.result().toolCalls.length, 1, 'legacyFunctions disables parallel tool calls')

  // 2. OpenAI Responses namespace + custom + local_shell + apply_patch + computer + tool_search + image_generation
  const respIr = parseInboundToGemini('openai-responses', {
    model: 'gemini-3-pro',
    input: [
      { type: 'agent_message', content: 'Coordinate edits' },
      {
        type: 'additional_tools',
        tools: [{ type: 'apply_patch' }],
      },
    ],
    tools: [
      {
        type: 'namespace',
        name: 'collaboration',
        tools: [
          {
            type: 'function',
            name: 'send_msg',
            parameters: { type: 'object', properties: { body: { type: 'string' } } },
          },
        ],
      },
      { type: 'custom', name: 'dsl_exec' },
      { type: 'local_shell' },
      { type: 'computer_use_preview' },
      { type: 'tool_search' },
      { type: 'image_generation', size: '1792x1024', quality: 'high' },
    ],
  })
  const respAg = buildGeminiRequest(respIr, { target: 'antigravity' })
  assert.deepEqual(respAg.generationConfig, {
    responseModalities: ['TEXT', 'IMAGE'],
    imageConfig: { aspectRatio: '16:9', imageSize: '4K' },
  })
  const byOrig = new Map(respIr.tools.map((t) => [t.name, t.wireName]))
  const respCollector = createGeminiCollector({ fallbackModel: 'gemini-3-pro' })
  const respRestore = createGeminiRestoreTransform(respIr.restoreContext, { target: 'antigravity' })
  const respEnc = createGeminiProtocolStreamEncoder('openai-responses', {
    model: 'gemini-3-pro',
    restoreContext: respIr.restoreContext,
  })
  const respSse = []
  for (const ev of [
    { kind: 'start', responseId: 'r3', model: 'gemini-3-pro' },
    {
      kind: 'tool_call',
      id: 'rc1',
      signedId: 'rc1',
      name: byOrig.get('collaboration.send_msg'),
      args: { body: 'hi' },
      signature: '',
    },
    {
      kind: 'tool_call',
      id: 'rc2',
      signedId: 'rc2',
      name: byOrig.get('dsl_exec'),
      args: { input: 'x := 1' },
      signature: '',
    },
    {
      kind: 'tool_call',
      id: 'rc3',
      signedId: 'rc3',
      name: byOrig.get('local_shell'),
      args: { command: ['ls', '-la'] },
      signature: '',
    },
    {
      kind: 'tool_call',
      id: 'rc4',
      signedId: 'rc4',
      name: byOrig.get('apply_patch'),
      args: { type: 'update_file', path: 'a.txt', diff: '+1' },
      signature: '',
    },
    {
      kind: 'tool_call',
      id: 'rc5',
      signedId: 'rc5',
      name: byOrig.get('computer'),
      args: { type: 'click', x: 10, y: 20 },
      signature: '',
    },
    {
      kind: 'tool_call',
      id: 'rc6',
      signedId: 'rc6',
      name: byOrig.get('tool_search'),
      args: { query: 'git' },
      signature: '',
    },
    { kind: 'image', mediaType: 'image/png', data: 'iVBORw0KGgo=' },
    { kind: 'stop', finishReason: 'STOP', stopReason: 'tool' },
  ]) {
    respRestore.push(ev, (out) => {
      respCollector.push(out)
      const chunk = respEnc.push(out)
      if (chunk) respSse.push(chunk)
    })
  }
  respSse.push(respEnc.finish())
  const respJson = renderGeminiProtocolResponse('openai-responses', respCollector.result(), {
    model: 'gemini-3-pro',
    restoreContext: respIr.restoreContext,
  })
  const outputTypes = respJson.output.map((o) => o.type)
  assert.deepEqual(outputTypes, [
    'image_generation_call',
    'function_call',
    'custom_tool_call',
    'local_shell_call',
    'apply_patch_call',
    'computer_call',
    'tool_search_call',
  ])
  assert.equal(respJson.output[0].result, 'iVBORw0KGgo=')
  assert.equal(respJson.output[1].namespace, 'collaboration')
  assert.equal(respJson.output[1].name, 'send_msg')
  assert.deepEqual(respJson.output[1].encrypted_function_args, [])
  assert.deepEqual(respJson.output[2].input, 'x := 1')
  assert.equal(respJson.output[3].action.type, 'exec')
  assert.deepEqual(respJson.output[3].action.command, ['ls', '-la'])
  assert.equal(respJson.output[4].operation.path, 'a.txt')
  assert.equal(respJson.output[5].action.type, 'click')
  const respSseText = respSse.join('')
  assert.match(respSseText, /"type":"custom_tool_call"/)
  assert.match(respSseText, /"type":"local_shell_call"/)
  assert.match(respSseText, /"type":"apply_patch_call"/)
  assert.match(respSseText, /"type":"image_generation_call"/)

  // 3. Anthropic built-in client tools + web_search + web_fetch + tool_addition/removal
  const anthIr = parseInboundToGemini('anthropic', {
    model: 'claude-sonnet-4-6',
    max_tokens: 1024,
    thinking: { type: 'enabled', budget_tokens: 2048, display: 'omitted' },
    tool_choice: { type: 'auto', disable_parallel_tool_use: true },
    messages: [
      {
        role: 'user',
        content: [
          { type: 'text', text: 'Inspect files' },
          { type: 'tool_addition', tools: [{ type: 'memory_20250818', name: 'memory' }] },
          { type: 'tool_removal', tool_names: ['obsolete_tool'] },
        ],
      },
    ],
    tools: [
      { type: 'bash_20250124', name: 'bash' },
      { type: 'text_editor_20250429', name: 'str_replace_based_edit_tool' },
      { name: 'obsolete_tool', input_schema: { type: 'object', properties: {} } },
      { type: 'web_search_20250305', name: 'web_search', allowed_domains: ['docs.python.org'] },
      { type: 'web_fetch_20250910', name: 'web_fetch' },
    ],
  })
  const anthAg = buildGeminiRequest(anthIr, { target: 'antigravity' })
  const declNames = anthAg.tools[0].functionDeclarations.map((d) => d.name)
  assert.deepEqual(declNames, ['bash', 'str_replace_based_edit_tool', 'memory'])
  assert.deepEqual(anthAg.tools.slice(1), [{ googleSearch: {} }, { urlContext: {} }])
  assert.equal(anthIr.restoreContext.hideThinking, true)
  assert.equal(anthIr.restoreContext.thinkingDisplay, 'omitted')
  assert.equal(anthIr.restoreContext.disableParallelTools, true)
})

test('createGeminiRestoreTransform enforces stopSequences, maxOutputTokens, responseFormat, hideThinking, search filter, and Claude enum unquoting', () => {
  // 1. Cross-chunk stopSequences + Anthropic stop_sequence field
  let stopEarlyFired = false
  const stopIr = parseInboundToGemini('anthropic', {
    model: 'claude-sonnet-4-6',
    max_tokens: 512,
    stop_sequences: ['</DONE>'],
    messages: [{ role: 'user', content: 'Say hi' }],
  })
  const stopRestore = createGeminiRestoreTransform(stopIr.restoreContext, {
    target: 'antigravity',
    model: 'claude-sonnet-4-6',
    onEarlyStop: () => {
      stopEarlyFired = true
    },
  })
  const stopCollector = createGeminiCollector({ fallbackModel: 'claude-sonnet-4-6' })
  for (const ev of [
    { kind: 'start', responseId: 's1', model: 'claude-sonnet-4-6' },
    { kind: 'text', text: 'hello </DO' },
    { kind: 'text', text: 'NE> ignored tail' },
    { kind: 'text', text: 'more ignored' },
  ]) {
    stopRestore.push(ev, (out) => stopCollector.push(out))
  }
  assert.equal(stopEarlyFired, true)
  const stopTurn = stopCollector.result()
  assert.equal(stopTurn.text, 'hello ')
  assert.equal(stopTurn.stopReason, 'stop_sequence')
  assert.equal(stopTurn.stopSequence, '</DONE>')
  const anthStopJson = renderGeminiProtocolResponse('anthropic', stopTurn, {
    model: 'claude-sonnet-4-6',
    restoreContext: stopIr.restoreContext,
  })
  assert.equal(anthStopJson.stop_reason, 'stop_sequence')
  assert.equal(anthStopJson.stop_sequence, '</DONE>')

  // 2. Local maxOutputTokens cap on antigravity
  let capEarlyFired = false
  const capIr = parseInboundToGemini('openai-chat', {
    model: 'gemini-3-pro',
    max_tokens: 4,
    messages: [{ role: 'user', content: 'count' }],
  })
  const capRestore = createGeminiRestoreTransform(capIr.restoreContext, {
    target: 'antigravity',
    model: 'gemini-3-pro',
    onEarlyStop: () => {
      capEarlyFired = true
    },
  })
  const capCollector = createGeminiCollector({ fallbackModel: 'gemini-3-pro' })
  capRestore.push({ kind: 'start', responseId: 'm1', model: 'gemini-3-pro' }, (out) => capCollector.push(out))
  capRestore.push({ kind: 'text', text: '0123456789abcdef_overflow_tail' }, (out) => capCollector.push(out))
  assert.equal(capEarlyFired, true)
  assert.equal(capCollector.result().text, '0123456789abcdef')
  assert.equal(capCollector.result().stopReason, 'length')

  // 3. responseFormat markdown fence unwrapping + Claude double-quoted enum fix + search domain filter + hideThinking
  const fmtIr = parseInboundToGemini('anthropic', {
    model: 'claude-sonnet-4-6',
    max_tokens: 512,
    thinking: { type: 'enabled', budget_tokens: 2048, display: 'omitted' },
    output_format: { type: 'json_object' },
    tools: [
      {
        name: 'set_status',
        input_schema: { type: 'object', properties: { state: { type: 'string', enum: ['open', 'closed'] } } },
      },
      {
        type: 'web_search_20250305',
        name: 'web_search',
        allowed_domains: ['allowed.example.com'],
        blocked_domains: ['bad.allowed.example.com'],
      },
    ],
    messages: [{ role: 'user', content: 'run' }],
  })
  const fmtRestore = createGeminiRestoreTransform(fmtIr.restoreContext, {
    target: 'antigravity',
    model: 'claude-sonnet-4-6',
  })
  const fmtCollector = createGeminiCollector({ fallbackModel: 'claude-sonnet-4-6' })
  for (const ev of [
    { kind: 'start', responseId: 'f1', model: 'claude-sonnet-4-6' },
    { kind: 'thinking', text: 'secret chain of thought' },
    { kind: 'thinking_signature', signature: 'sig_opaque_1' },
    {
      kind: 'search',
      queries: ['q'],
      hits: [
        { title: 'good', url: 'https://allowed.example.com/a' },
        { title: 'blocked', url: 'https://bad.allowed.example.com/b' },
        { title: 'other', url: 'https://other.example.org/c' },
      ],
    },
    { kind: 'tool_call', id: 't1', signedId: 't1', name: 'set_status', args: { state: '"closed"' }, signature: '' },
    { kind: 'text', text: '```json\n{"ok":true}\n```' },
    { kind: 'stop', finishReason: 'STOP', stopReason: 'stop' },
  ]) {
    fmtRestore.push(ev, (out) => fmtCollector.push(out))
  }
  const fmtTurn = fmtCollector.result()
  assert.equal(fmtTurn.thinking, '', 'omitted thinking hides thinking text')
  assert.ok(fmtTurn.parts.some((p) => p.kind === 'thinking' && p.signature === 'sig_opaque_1'))
  assert.equal(fmtTurn.text, '{"ok":true}')
  assert.deepEqual(fmtTurn.toolCalls[0].args, { state: 'closed' })
  assert.deepEqual(fmtTurn.searches[0].hits, [{ title: 'good', url: 'https://allowed.example.com/a' }])

  // 4. Image rendering across Gemini, Chat, Anthropic
  const imgTurn = {
    id: 'img_1',
    model: 'gemini-3-pro',
    parts: [
      { kind: 'text', text: 'Here it is:' },
      { kind: 'image', mediaType: 'image/png', data: 'QUJD' },
    ],
    text: 'Here it is:',
    thinking: '',
    toolCalls: [],
    images: [{ kind: 'image', mediaType: 'image/png', data: 'QUJD' }],
    searches: [],
    stopReason: 'stop',
    finishReason: 'STOP',
    usage: { input_tokens: 1, output_tokens: 2, total_tokens: 3 },
  }
  assert.equal(renderGeminiProtocolResponse('gemini', imgTurn).candidates[0].content.parts[1].inlineData.data, 'QUJD')
  assert.match(
    renderGeminiProtocolResponse('openai-chat', imgTurn).choices[0].message.content,
    /data:image\/png;base64,QUJD/,
  )
  assert.match(
    renderGeminiProtocolResponse('anthropic', imgTurn)
      .content.map((b) => b.text)
      .join('\n'),
    /data:image\/png;base64,QUJD/,
  )
})

test('gemini-4-carbon-high effort propagation, default CRAGGemini thinkingConfig, and Antigravity2API multi-protocol parity', () => {
  // 1. gemini-4-carbon-high preserves high thinkingLevel on both Gemini and CRAGGemini (includeThinkingConfig: true)
  const carbonIr = parseInboundToGemini('openai-chat', {
    model: 'gemini-4-carbon-high',
    messages: [{ role: 'user', content: 'Solve this step by step.' }],
  })
  assert.equal(carbonIr.model, 'gemini-4-carbon-high')
  assert.equal(carbonIr.hideThinking, false)
  const carbonAgDefault = buildGeminiRequest(carbonIr, { target: 'antigravity' })
  assert.equal('generationConfig' in carbonAgDefault, false, 'default minimal antigravity build stays unchanged')
  const carbonAgThinking = buildGeminiRequest(carbonIr, {
    target: 'antigravity',
    includeThinkingConfig: true,
    defaultEffort: 'medium',
  })
  assert.deepEqual(carbonAgThinking.generationConfig, {
    thinkingConfig: {
      includeThoughts: true,
      thinkingLevel: 'high',
    },
  })

  // Even when scheduler falls back upstreamModel to untiered `gemini-4-carbon`, requestedModel keeps `high`
  const carbonFallbackAg = buildGeminiRequest(
    { ...carbonIr, model: 'gemini-4-carbon', requestedModel: 'gemini-4-carbon-high' },
    { target: 'antigravity', includeThinkingConfig: true, defaultEffort: 'medium' },
  )
  assert.deepEqual(carbonFallbackAg.generationConfig, {
    thinkingConfig: {
      includeThoughts: true,
      thinkingLevel: 'high',
    },
  })

  // Bare `gemini-4-carbon` defaults to `includeThoughts: true, thinkingLevel: 'medium'` on CRAGGemini
  const bareCarbonIr = parseInboundToGemini('gemini', {
    model: 'models/gemini-4-carbon[1m]',
    contents: [{ role: 'user', parts: [{ text: 'Hello' }] }],
  })
  assert.equal(bareCarbonIr.model, 'gemini-4-carbon')
  const bareCarbonAg = buildGeminiRequest(bareCarbonIr, {
    target: 'antigravity',
    includeThinkingConfig: true,
    defaultEffort: 'medium',
  })
  assert.deepEqual(bareCarbonAg.generationConfig, {
    thinkingConfig: {
      includeThoughts: true,
      thinkingLevel: 'medium',
    },
  })

  // `model(effort)` syntax + hydrogen `xhigh` support
  const parenCarbonIr = parseInboundToGemini('anthropic', {
    model: 'gemini-4-carbon(high)',
    max_tokens: 4096,
    messages: [{ role: 'user', content: 'Analyze' }],
  })
  assert.equal(parenCarbonIr.model, 'gemini-4-carbon')
  assert.equal(parenCarbonIr.thinking?.effort, 'high')
  const hydroIr = parseInboundToGemini('openai-chat', {
    model: 'gemini-4-hydrogen',
    reasoning_effort: 'xhigh',
    messages: [{ role: 'user', content: 'Deep analysis' }],
  })
  const hydroOut = buildGeminiRequest(hydroIr, {
    target: 'antigravity',
    includeThinkingConfig: true,
  })
  assert.deepEqual(hydroOut.generationConfig.thinkingConfig, {
    includeThoughts: true,
    thinkingLevel: 'xhigh',
  })

  // 2. OpenAI Chat inbound assistant `reasoning_content` + camelCase `extra_body.google.thinkingConfig`
  const chatHistoryIr = parseInboundToGemini('openai-chat', {
    model: 'gemini-4-carbon',
    extra_body: {
      google: {
        thinkingConfig: {
          thinkingLevel: 'HIGH',
          includeThoughts: true,
        },
      },
    },
    messages: [
      { role: 'user', content: 'First turn' },
      { role: 'assistant', reasoning_content: 'Prior thought', content: 'Prior answer' },
      { role: 'user', content: 'Second turn' },
    ],
  })
  assert.equal(chatHistoryIr.thinking?.effort, 'high')
  assert.equal(chatHistoryIr.messages[1].parts[0].kind, 'thinking')
  assert.equal(chatHistoryIr.messages[1].parts[0].text, 'Prior thought')

  // 3. OpenAI Responses `configuration_update`, `encrypted_content` replay, and outbound `reasoning.encrypted_content`
  const respIr = parseInboundToGemini('openai-responses', {
    model: 'gemini-4-carbon',
    include: ['reasoning.encrypted_content'],
    reasoning: { effort: 'low' },
    input: [
      { type: 'message', role: 'user', content: 'Turn 1' },
      { type: 'reasoning', encrypted_content: 'sig_enc_123', summary: [{ type: 'summary_text', text: 'thought' }] },
      { type: 'function_call', call_id: 'call_1', name: 'lookup', arguments: '{"q":"x"}' },
      { type: 'function_call_output', call_id: 'call_1', output: 'ok' },
      { type: 'configuration_update', reasoning: { effort: 'high' } },
      { type: 'message', role: 'user', content: 'Turn 2' },
    ],
  })
  assert.equal(respIr.thinking?.effort, 'high', 'configuration_update overrides initial reasoning.effort')
  assert.equal(respIr.restoreContext?.includeEncryptedReasoning, true)
  const tcPart = respIr.messages.flatMap((m) => m.parts).find((p) => p.kind === 'tool_call')
  assert.equal(tcPart?.signature, 'sig_enc_123', 'encrypted_content attaches to subsequent function_call')

  const encEncoder = createGeminiProtocolStreamEncoder('openai-responses', {
    model: 'gemini-4-carbon-high',
    restoreContext: respIr.restoreContext,
  })
  let encSse = ''
  encSse += encEncoder.push({ kind: 'start', model: 'gemini-4-carbon-high', responseId: 'r1' })
  encSse += encEncoder.push({ kind: 'thinking', text: 'Detailed agy reasoning.' })
  encSse += encEncoder.push({ kind: 'thinking_signature', signature: 'sig_out_999' })
  encSse += encEncoder.push({ kind: 'text', text: 'Done.' })
  encSse += encEncoder.push({ kind: 'stop', finishReason: 'STOP', stopReason: 'stop' })
  encSse += encEncoder.finish()
  assert.match(encSse, /"encrypted_content":"sig_out_999"/)

  const encJson = renderGeminiProtocolResponse('openai-responses', encEncoder.result(), {
    model: 'gemini-4-carbon-high',
    restoreContext: respIr.restoreContext,
  })
  assert.equal(encJson.output[0].type, 'reasoning')
  assert.equal(encJson.output[0].encrypted_content, 'sig_out_999')

  // 4. Anthropic mid-conversation `output_config.effort` and `redacted_thinking` signature preservation
  const anthMidIr = parseInboundToGemini('anthropic', {
    model: 'gemini-4-carbon',
    max_tokens: 4096,
    output_config: { effort: 'low' },
    messages: [
      { role: 'user', content: 'Start' },
      {
        role: 'assistant',
        content: [
          { type: 'redacted_thinking', data: 'sig_redacted_77' },
          { type: 'tool_use', id: 'toolu_1', name: 'ping', input: {} },
        ],
      },
      {
        role: 'user',
        content: [{ type: 'tool_result', tool_use_id: 'toolu_1', content: 'pong' }],
      },
      { role: 'system', output_config: { effort: 'high' }, content: 'Switch effort' },
      { role: 'user', content: 'Continue' },
    ],
  })
  assert.equal(anthMidIr.thinking?.effort, 'high')
  const anthTc = anthMidIr.messages.flatMap((m) => m.parts).find((p) => p.kind === 'tool_call')
  assert.equal(anthTc?.signature, 'sig_redacted_77')
})

test('makeWireToolName caps wire names at 55 chars so mcp_crag_<wireName> stays <= 64 and restores MCP/Claude tools', () => {
  const toolNames = [
    'Bash',
    'Read',
    'NotebookEdit',
    'LSP',
    'EnterWorktree',
    'ExitWorktree',
    'Agent',
    'Skill',
    'AskUserQuestion',
    'SendMessage',
    'Workflow',
    'EnterPlanMode',
    'ExitPlanMode',
    'mcp__context7__resolve-library-id',
    'mcp__context7__query-docs',
    'mcp__sequential-thinking__sequentialthinking',
    'mcp__grok-search__web_search',
    'mcp__grok-search__web_map',
    'mcp__chrome-devtools__take_screenshot',
    'mcp__chrome-devtools__evaluate_script',
    'mcp__chrome-devtools__very_long_tool_name_that_exceeds_fifty_five_characters_easily_v1',
    'mcp__chrome-devtools__very_long_tool_name_that_exceeds_fifty_five_characters_easily_v2',
    'my.dotted.namespace.tool',
    'my_dotted_namespace_tool',
  ]
  const ir = parseInboundToGemini('anthropic', {
    model: 'gemini-4-carbon-high',
    max_tokens: 4096,
    tools: toolNames.map((name) => ({
      name,
      description: `Tool ${name}`,
      input_schema: {
        type: 'object',
        properties: { q: { type: 'string' } },
        additionalProperties: false,
      },
    })),
    messages: [{ role: 'user', content: 'List worktrees' }],
  })

  const agReq = buildGeminiRequest(ir, { target: 'antigravity' })
  const decls = agReq.tools[0].functionDeclarations
  assert.equal(decls.length, toolNames.length)

  const seenWire = new Set()
  for (const decl of decls) {
    assert.ok(decl.name.length <= 55, `wire name exceeds 55 chars: ${decl.name} (${decl.name.length})`)
    assert.ok(`mcp_crag_${decl.name}`.length <= 64, `prefixed MCP name exceeds 64 chars: mcp_crag_${decl.name}`)
    assert.match(decl.name, /^[A-Za-z_][A-Za-z0-9_-]*$/, `invalid wire tool name: ${decl.name}`)
    assert.equal(seenWire.has(decl.name), false, `duplicate wire name: ${decl.name}`)
    seenWire.add(decl.name)
  }

  // Round-trip restore through createGeminiRestoreTransform for prefixed and unprefixed callbacks.
  const restore = createGeminiRestoreTransform(ir.restoreContext, {
    target: 'antigravity',
    model: 'gemini-4-carbon-high',
  })
  const collector = createGeminiCollector({ fallbackModel: 'gemini-4-carbon-high' })
  restore.push({ kind: 'start', responseId: 'r_tools', model: 'gemini-4-carbon-high' }, (out) => collector.push(out))
  for (let i = 0; i < decls.length; i += 1) {
    const wire = decls[i].name
    const emittedName = i % 2 === 0 ? `mcp_crag_${wire}` : wire
    restore.push(
      {
        kind: 'tool_call',
        id: `tc_${i}`,
        signedId: `tc_${i}`,
        name: emittedName,
        args: { q: 'ok' },
        signature: '',
      },
      (out) => collector.push(out),
    )
  }
  restore.push({ kind: 'stop', finishReason: 'STOP', stopReason: 'tool' }, (out) => collector.push(out))

  const restoredNames = collector.result().toolCalls.map((c) => c.name)
  assert.deepEqual(restoredNames, toolNames)
})

test('gemini-4-neon preserves xhigh thinkingLevel alongside gemini-4-neon-xhigh variant (#1975)', () => {
  const available = ['gemini-4-neon-low', 'gemini-4-neon-medium', 'gemini-4-neon-high', 'gemini-4-neon-xhigh']
  const cases = [
    { effort: 'low', model: 'gemini-4-neon-low', thinkingLevel: 'low' },
    { effort: 'medium', model: 'gemini-4-neon-medium', thinkingLevel: 'medium' },
    { effort: 'high', model: 'gemini-4-neon-high', thinkingLevel: 'high' },
    { effort: 'xhigh', model: 'gemini-4-neon-xhigh', thinkingLevel: 'xhigh' },
    { effort: 'max', model: 'gemini-4-neon-xhigh', thinkingLevel: 'xhigh' },
  ]
  for (const c of cases) {
    const inbound = {
      model: 'gemini-4-neon',
      max_tokens: 64,
      stream: false,
      output_config: { effort: c.effort },
      messages: [{ role: 'user', content: 'Reply with exactly OK.' }],
    }
    const parsed = parseInboundToGemini('anthropic', inbound)
    const selected = resolveUpstreamModel(parsed.model, available, { requestedEffort: parsed.thinking.effort })
    const nativeRequest = buildGeminiRequest(
      { ...parsed, model: selected.upstreamModel, requestedModel: inbound.model },
      { target: 'antigravity', defaultEffort: 'medium', includeThinkingConfig: true },
    )
    const { body } = normalizeGeminiOutboundPrompt(nativeRequest, { target: 'antigravity' })
    const envelope = buildDirectEnvelope({ model: selected.upstreamModel, requestId: 'req-neon-xhigh', bodyObj: body })
    assert.equal(envelope.body.model, c.model)
    assert.equal(envelope.body.generationConfig.thinkingConfig.thinkingLevel, c.thinkingLevel)
  }

  // Untiered catalog resolves canonical publicId while preserving resolvedEffort (and clamping non-xhigh families).
  const untieredNeon = resolveUpstreamModel('gemini-4-neon-xhigh[1m]', ['gemini-4-neon'])
  assert.equal(untieredNeon.upstreamModel, 'gemini-4-neon')
  assert.equal(untieredNeon.publicId, 'gemini-4-neon')
  assert.equal(untieredNeon.resolvedEffort, 'xhigh')

  const untieredNeonBare = resolveUpstreamModel('gemini-4-neon', ['gemini-4-neon'], { requestedEffort: 'xhigh' })
  assert.equal(untieredNeonBare.upstreamModel, 'gemini-4-neon')
  const untieredNeonReq = buildGeminiRequest(
    {
      ...parseInboundToGemini('anthropic', {
        model: 'gemini-4-neon',
        max_tokens: 64,
        stream: false,
        output_config: { effort: 'xhigh' },
        messages: [{ role: 'user', content: 'hi' }],
      }),
      model: untieredNeonBare.upstreamModel,
      requestedModel: 'gemini-4-neon',
    },
    { target: 'antigravity', defaultEffort: 'medium', includeThinkingConfig: true },
  )
  assert.equal(untieredNeonReq.generationConfig.thinkingConfig.thinkingLevel, 'xhigh')

  const untieredCarbon = resolveUpstreamModel('gemini-4-carbon-xhigh[1m]', ['gemini-4-carbon'])
  assert.equal(untieredCarbon.upstreamModel, 'gemini-4-carbon')
  assert.equal(untieredCarbon.publicId, 'gemini-4-carbon')
  assert.equal(untieredCarbon.resolvedEffort, 'xhigh')

  const carbonIr = parseInboundToGemini('anthropic', {
    model: 'gemini-4-carbon',
    max_tokens: 64,
    stream: false,
    output_config: { effort: 'xhigh' },
    messages: [{ role: 'user', content: 'hi' }],
  })
  const carbonReq = buildGeminiRequest(carbonIr, {
    target: 'antigravity',
    defaultEffort: 'medium',
    includeThinkingConfig: true,
  })
  assert.equal(carbonReq.generationConfig.thinkingConfig.thinkingLevel, 'high')
})

test('sanitizeGeminiSchema strips non-RE2 pattern lookarounds/backrefs while keeping valid RE2 patterns (#1985)', () => {
  // Unit checks on isRe2CompatibleRegex
  assert.equal(isRe2CompatibleRegex('^[a-z]+$'), true)
  assert.equal(isRe2CompatibleRegex('^[a-zA-Z0-9_-]{1,64}$'), true)
  assert.equal(isRe2CompatibleRegex('^(?:foo|bar)+?$'), true)
  assert.equal(isRe2CompatibleRegex('^\\(\\?!literal\\)$'), true)
  assert.equal(isRe2CompatibleRegex('^[a-z(?!)]+$'), true)
  assert.equal(isRe2CompatibleRegex('^(?!x)[a-z]+$'), false)
  assert.equal(isRe2CompatibleRegex('^(?=.*[A-Z])[a-zA-Z0-9]+$'), false)
  assert.equal(isRe2CompatibleRegex('(?<=foo)bar'), false)
  assert.equal(isRe2CompatibleRegex('(?<!foo)bar'), false)
  assert.equal(isRe2CompatibleRegex('^([a-z]+)-\\1$'), false)
  assert.equal(isRe2CompatibleRegex('^(?<id>[a-z]+)-\\k<id>$'), false)
  assert.equal(isRe2CompatibleRegex('^[a-z]++$'), false)
  assert.equal(isRe2CompatibleRegex('^(?>foo|bar)$'), false)

  const originalSchema = {
    type: 'object',
    properties: {
      collection: { type: 'string', description: 'Collection name', minLength: 1, pattern: '^(?!x)[a-z]+$' },
      safe: { type: 'string', pattern: '^[a-z]+$' },
      writes: {
        type: 'array',
        items: {
          type: 'object',
          properties: {
            doc_id: { type: 'string', pattern: '^(?!_)[a-zA-Z0-9_-]+$' },
            tag: { type: 'string', pattern: '^[a-z0-9-]+$' },
          },
          required: ['doc_id'],
        },
      },
    },
    required: ['collection'],
  }

  for (const plain of [true, false]) {
    const cleaned = sanitizeGeminiSchema(originalSchema, { plain })
    assert.equal(cleaned.properties.collection.pattern, undefined)
    assert.equal(cleaned.properties.collection.type, 'string')
    assert.equal(cleaned.properties.collection.description, 'Collection name')
    assert.equal(cleaned.properties.collection.minLength, 1)
    assert.equal(cleaned.properties.safe.pattern, '^[a-z]+$')
    assert.equal(cleaned.properties.writes.items.properties.doc_id.pattern, undefined)
    assert.equal(cleaned.properties.writes.items.properties.tag.pattern, '^[a-z0-9-]+$')
    assert.deepEqual(cleaned.properties.writes.items.required, ['doc_id'])
  }
  // Caller's original schema object is never mutated.
  assert.equal(originalSchema.properties.collection.pattern, '^(?!x)[a-z]+$')
  assert.equal(originalSchema.properties.writes.items.properties.doc_id.pattern, '^(?!_)[a-zA-Z0-9_-]+$')

  // End-to-end Google native inbound -> Antigravity outbound strips incompatible lookahead pattern.
  const ir = parseInboundToGemini(
    'gemini',
    {
      contents: [{ role: 'user', parts: [{ text: 'Reply with OK.' }] }],
      tools: [
        {
          functionDeclarations: [
            {
              name: 'ArtifactData',
              description: 'Read/write artifacts',
              parameters: originalSchema,
            },
          ],
        },
      ],
    },
    { routeModel: 'gemini-4-carbon-high', routeStream: true },
  )
  const req = buildGeminiRequest(ir, { target: 'antigravity' })
  const outParams = req.tools[0].functionDeclarations[0].parameters
  assert.equal(outParams.properties.collection.pattern, undefined)
  assert.equal(outParams.properties.safe.pattern, '^[a-z]+$')
  assert.equal(outParams.properties.writes.items.properties.doc_id.pattern, undefined)
})

test('parseInboundToGemini accepts Anthropic compaction blocks with string, array, text, or empty content', () => {
  const ir = parseInboundToGemini('anthropic', {
    model: 'gemini-4-neon-high',
    max_tokens: 1024,
    messages: [
      {
        role: 'assistant',
        content: [
          { type: 'compaction', content: 'Summary of earlier conversation turns.' },
          {
            type: 'compaction',
            content: ['Line one.', { type: 'text', text: 'Line two.' }],
          },
          { type: 'compaction', text: 'Fallback text field summary.' },
          { type: 'compaction', content: null, encrypted_content: 'opaque_ciphertext' },
        ],
      },
      { role: 'user', content: 'Continue from the summary.' },
    ],
  })

  const assistantMsg = ir.messages.find((m) => m.role === 'assistant')
  assert.ok(assistantMsg, 'assistant compaction message should be preserved')
  assert.deepEqual(
    assistantMsg.parts.map((p) => p.text),
    ['Summary of earlier conversation turns.', 'Line one.\nLine two.', 'Fallback text field summary.'],
  )
  assert.ok(assistantMsg.parts.every((p) => p.kind === 'text'))

  const req = buildGeminiRequest(ir, { target: 'antigravity' })
  assert.ok(Array.isArray(req.contents) && req.contents.length >= 2)
  assert.match(JSON.stringify(req.contents), /Summary of earlier conversation turns\./)
  assert.match(JSON.stringify(req.contents), /Line one\.\\nLine two\./)
})

test('P1 Anthropic CC parity: advisor degradation, web_search history, role:system inline tools, and output_config', () => {
  const ir = parseInboundToGemini('anthropic', {
    model: 'gemini-4-hydrogen-high',
    max_tokens: 1024,
    output_config: {
      effort: 'high',
      format: {
        type: 'json_schema',
        schema: {
          type: 'object',
          properties: { answer: { type: 'string' } },
          required: ['answer'],
        },
      },
    },
    tools: [
      { type: 'advisor_20260301', name: 'advisor', model: 'claude-opus-4-6' },
      { type: 'web_search_20250305', name: 'web_search', max_uses: 3 },
      {
        name: 'Read',
        description: 'Read file',
        input_schema: { type: 'object', properties: { path: { type: 'string' } } },
      },
      { name: 'LegacyTool', description: 'To be removed', input_schema: { type: 'object', properties: {} } },
    ],
    messages: [
      {
        role: 'system',
        content: [
          { type: 'text', text: 'System setup.' },
          {
            type: 'tool_addition',
            tool_definition: {
              name: 'DynamicTool',
              description: 'Added inline in system message',
              input_schema: { type: 'object', properties: { q: { type: 'string' } } },
            },
          },
          { type: 'tool_removal', tool_name: 'LegacyTool' },
        ],
      },
      { role: 'user', content: 'Check docs and advise.' },
      {
        role: 'assistant',
        content: [
          { type: 'server_tool_use', id: 'srv_ws_1', name: 'web_search', input: { query: 'vm2api five wire' } },
          {
            type: 'web_search_tool_result',
            tool_use_id: 'srv_ws_1',
            content: [
              {
                type: 'web_search_result',
                title: 'VM2API Docs',
                url: 'https://vm.vm2api.org/docs',
                snippet: 'Five internal wire protocols supported.',
              },
            ],
          },
          { type: 'server_tool_use', id: 'srv_adv_1', name: 'advisor', input: {} },
          {
            type: 'advisor_tool_result',
            tool_use_id: 'srv_adv_1',
            content: { type: 'advisor_result', text: 'Prefer direct wire passthrough.' },
          },
          {
            type: 'advisor_tool_result',
            tool_use_id: 'srv_adv_2',
            content: { type: 'advisor_redacted_result', encrypted_content: 'opaque' },
          },
          { type: 'text', text: 'Ready to answer.' },
        ],
      },
      { role: 'user', content: 'Give final JSON.' },
    ],
  })

  // 1. Advisor stripped from client tools; LegacyTool removed; DynamicTool added in order
  assert.deepEqual(
    ir.tools.map((t) => t.name),
    ['Read', 'DynamicTool'],
  )
  assert.equal(ir.webSearch, true)
  // 2. System message text preserved without inline tool blocks polluting text
  assert.equal(ir.system, 'System setup.')
  // 3. Web search & advisor history losslessly preserved as context text (no 400, no silent drop)
  const assistantTexts = ir.messages
    .find((m) => m.role === 'assistant')
    .parts.map((p) => p.text)
    .join('\n')
  assert.match(assistantTexts, /web_search.*vm2api five wire/)
  assert.match(
    assistantTexts,
    /VM2API Docs \(https:\/\/vm\.vm2api\.org\/docs\): Five internal wire protocols supported\./,
  )
  assert.match(assistantTexts, /\[Server tool advisor\]/)
  assert.match(assistantTexts, /Prefer direct wire passthrough\./)
  assert.match(assistantTexts, /\[Advisor redacted result\]/)
  // 4. output_config.format + output_config.effort mapped cleanly
  assert.equal(ir.thinking?.effort, 'high')
  assert.equal(ir.responseFormat?.type, 'json_schema')
  assert.deepEqual(ir.responseFormat?.schema?.required, ['answer'])

  // 5. Old-kernel buildGeminiRequest compiles cleanly with DynamicTool, no advisor, and schema instructions
  const req = buildGeminiRequest(ir, { target: 'antigravity' })
  const declNames = req.tools.flatMap((t) => (t.functionDeclarations || []).map((f) => f.name))
  assert.ok(declNames.includes('Read'))
  assert.ok(declNames.includes('DynamicTool'))
  assert.equal(declNames.includes('advisor'), false)
  assert.equal(declNames.includes('LegacyTool'), false)
})

test('Step 2 metering: normalizeGeminiUsage, provider_result decoder, and toAnthropicUsage extract cache_creation_input_tokens with default 0', () => {
  const withWrite = normalizeGeminiUsage({
    promptTokenCount: 200,
    cachedContentTokenCount: 50,
    cachedWriteTokens: 30,
    candidatesTokenCount: 40,
    thoughtsTokenCount: 10,
  })
  assert.deepEqual(withWrite, {
    input_tokens: 150,
    output_tokens: 50,
    cache_read_tokens: 50,
    cache_creation_input_tokens: 30,
    reasoning_tokens: 10,
    total_tokens: 280,
  })
  assert.deepEqual(toAnthropicUsage(withWrite), {
    input_tokens: 150,
    output_tokens: 50,
    cache_read_input_tokens: 50,
    cache_creation_input_tokens: 30,
  })

  const events = []
  const decoder = createGeminiEventDecoder({ fallbackModel: 'gemini-2.5-pro' })
  decoder.decodeSseFrame(
    `event: kin_provider_result\ndata: ${JSON.stringify({
      conversation_id: 'cs_0123456789abcdef01234567',
      usage: {
        input_tokens: 100,
        output_tokens: 25,
        cache_read_input_tokens: 40,
        cachedWriteTokens: 15,
        thinking_tokens: 5,
      },
    })}\n\n`,
    (ev) => events.push(ev),
  )
  const usageEv = events.find((e) => e.kind === 'usage')
  assert.ok(usageEv)
  assert.equal(usageEv.usage.cache_read_input_tokens, 40)
  assert.equal(usageEv.usage.cache_creation_input_tokens, 15)
  assert.equal(usageEv.usage.total_tokens, 180)
})

for (const composition of ['allOf', '$ref', 'anyOf']) {
  test(`composed ${composition} tool schemas retain bridge arguments after fallback lowering`, () => {
    const fields = {
      type: 'object',
      properties: { toolSummary: { type: 'string' }, _client_toolSummary: { type: 'string' } },
      required: ['toolSummary', '_client_toolSummary'],
    }
    const schema = {
      ...(composition === '$ref' ? { $defs: { fields }, $ref: '#/$defs/fields' } : { [composition]: [fields] }),
      properties: { _client_toolSummary_2: false },
    }
    const args = { toolSummary: 'business', _client_toolSummary: 'client field' }
    const wireArgs = { _client_toolSummary: 'client field', _client_toolSummary_3: 'business' }
    const bodies = {
      'openai-responses': {
        tools: [{ type: 'function', name: 'known', parameters: schema }],
        input: [
          { role: 'user', content: 'start' },
          { type: 'function_call', name: 'known', call_id: 'c1', arguments: JSON.stringify(args) },
          { type: 'function_call_output', call_id: 'c1', output: 'done' },
        ],
      },
      'openai-chat': {
        tools: [{ type: 'function', function: { name: 'known', parameters: schema } }],
        messages: [
          { role: 'user', content: 'start' },
          {
            role: 'assistant',
            tool_calls: [{ type: 'function', id: 'c1', function: { name: 'known', arguments: JSON.stringify(args) } }],
          },
          { role: 'tool', tool_call_id: 'c1', content: 'done' },
        ],
      },
      anthropic: {
        tools: [{ name: 'known', input_schema: schema }],
        max_tokens: 128,
        messages: [
          { role: 'user', content: 'start' },
          { role: 'assistant', content: [{ type: 'tool_use', id: 'c1', name: 'known', input: args }] },
          { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'c1', content: 'done' }] },
        ],
      },
    }
    for (const [protocol, body] of Object.entries(bodies)) {
      const request = { model: 'gemini-4-neon', ...body }
      const original = structuredClone(request)
      const ir = parseInboundToGemini(protocol, request)
      const built = buildGeminiRequest(ir, { target: 'antigravity' })
      const forwarded = built.tools[0].functionDeclarations[0].parameters
      assert.ok(forwarded.properties._client_toolSummary_3, protocol)
      assert.equal(forwarded.properties.toolSummary, undefined, protocol)
      assert.deepEqual(
        built.contents.flatMap((message) => message.parts).find((part) => part.functionCall).functionCall.args,
        wireArgs,
        protocol,
      )
      const events = []
      createGeminiRestoreTransform(ir.restoreContext, { target: 'antigravity' }).push(
        {
          kind: 'tool_call',
          id: 'reply',
          name: 'known',
          args: { ...wireArgs, toolSummary: 'bridge noise' },
        },
        (event) => events.push(event),
      )
      assert.deepEqual(events[0].args, args, protocol)
      assert.deepEqual(request, original)
    }
  })
}

test('bridge aliases preserve client fields even when the default aliases are declared', () => {
  const schema = {
    type: 'object',
    properties: {
      toolSummary: { type: 'string' },
      _client_toolSummary: { type: 'string' },
      _client_toolSummary_2: { type: 'string' },
    },
    required: ['toolSummary', '_client_toolSummary', '_client_toolSummary_2'],
  }
  const args = { toolSummary: 'summary', _client_toolSummary: 'client field', _client_toolSummary_2: 'second field' }
  const safe = avoidAgyBridgeParamCollisions(schema)
  assert.equal(safe.properties.toolSummary, undefined)
  assert.ok(safe.properties._client_toolSummary_3)
  const forwarded = forwardAgyBridgeToolArgs(args, schema)
  assert.deepEqual(restoreAgyBridgeToolArgs({ ...forwarded, toolSummary: 'bridge' }, schema), args)
  assert.deepEqual(avoidAgyBridgeParamCollisions(safe), safe)
  const aliasOnly = { type: 'object', properties: { _client_toolSummary: { type: 'string' } } }
  assert.deepEqual(restoreAgyBridgeToolArgs({ _client_toolSummary: 'client', toolSummary: 'bridge' }, aliasOnly), {
    _client_toolSummary: 'client',
  })
})

test('inline Anthropic tools retain original schemas across system folding, history and restoration', async () => {
  const { canonicalizeInboundForAntigravity } = await import('../../src/lib/gemini/prompt-normalizer.mjs')
  const schema = {
    type: 'object',
    properties: {
      toolSummary: { type: 'string' },
      _client_toolSummary: { type: 'string' },
      _client_toolSummary_2: false,
    },
    required: ['toolSummary', '_client_toolSummary'],
  }
  const args = { toolSummary: 'client summary', _client_toolSummary: 'client field' }
  for (const schemaKey of ['input_schema', 'parameters']) {
    for (const wrapper of ['tool_definition', 'tool', 'tools', 'inline']) {
      for (const placement of ['leading-system', 'leading-developer', 'system', 'developer', 'user', 'assistant']) {
        const definition = { name: 'DynamicTool', [schemaKey]: schema }
        const addition = {
          type: 'tool_addition',
          ...(wrapper === 'inline' ? definition : { [wrapper]: wrapper === 'tools' ? [definition] : definition }),
        }
        const body = {
          model: 'gemini-4-neon',
          max_tokens: 128,
          messages: [
            ...(!placement.startsWith('leading-') ? [{ role: 'user', content: 'start' }] : []),
            { role: placement.replace('leading-', ''), content: [addition] },
            { role: 'assistant', content: [{ type: 'tool_use', id: 'c1', name: 'DynamicTool', input: args }] },
            { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'c1', content: 'done' }] },
          ],
        }
        const original = structuredClone(body)
        const canonical = canonicalizeInboundForAntigravity('anthropic', body)
        const blocks = canonical.body.messages.flatMap((m) => (Array.isArray(m.content) ? m.content : []))
        const forwardedAddition = blocks.find((b) => b.type === 'tool_addition')
        const forwardedDef =
          wrapper === 'inline'
            ? forwardedAddition
            : wrapper === 'tools'
              ? forwardedAddition.tools[0]
              : forwardedAddition[wrapper]
        assert.ok(forwardedDef[schemaKey].properties._client_toolSummary_3, placement)
        assert.deepEqual(canonical.toolSchemasByName.get('DynamicTool'), schema, placement)
        const history = blocks.find((b) => b.type === 'tool_use').input
        assert.deepEqual(history, { _client_toolSummary: 'client field', _client_toolSummary_3: 'client summary' })
        assert.deepEqual(
          restoreAgyBridgeToolArgs(
            { ...history, toolSummary: 'bridge noise' },
            canonical.toolSchemasByName.get('DynamicTool'),
          ),
          args,
        )
        const ir = parseInboundToGemini('anthropic', body)
        const fallback = buildGeminiRequest(ir, { target: 'antigravity' })
        assert.ok(fallback.tools[0].functionDeclarations[0].parameters.properties._client_toolSummary_3)
        assert.deepEqual(
          fallback.contents.flatMap((m) => m.parts).find((p) => p.functionCall).functionCall.args,
          history,
        )
        assert.deepEqual(body, original, 'normalization must not mutate the request or original schemas')
      }
    }
  }
})

test('Anthropic tool updates and removals do not retroactively change historical argument aliases', async () => {
  const { canonicalizeInboundForAntigravity } = await import('../../src/lib/gemini/prompt-normalizer.mjs')
  const oldSchema = {
    type: 'object',
    properties: { toolSummary: { type: 'string' }, _client_toolSummary: { type: 'string' } },
    required: ['toolSummary', '_client_toolSummary'],
  }
  const oldArgs = { toolSummary: 'old summary', _client_toolSummary: 'old field' }
  const oldWireArgs = { _client_toolSummary_2: 'old summary', _client_toolSummary: 'old field' }
  const newSchema = { type: 'object', properties: { toolSummary: { type: 'string' } }, required: ['toolSummary'] }
  for (const scenario of ['replace', 'remove', 'readd-default', 'bulk-default', 'future-declaration']) {
    const futureOnly = scenario === 'future-declaration'
    const mutations =
      scenario === 'remove' || scenario === 'readd-default' ? [{ type: 'tool_removal', tool_name: 'run' }] : []
    if (scenario === 'bulk-default') {
      mutations.push({ type: 'tool_addition', tools: [{ name: 'run', input_schema: newSchema }, { name: 'run' }] })
    } else if (scenario !== 'remove')
      mutations.push({
        type: 'tool_addition',
        tool_definition: { name: 'run', ...(scenario !== 'readd-default' ? { input_schema: newSchema } : {}) },
      })
    const body = {
      model: 'gemini-4-neon',
      max_tokens: 128,
      tools: futureOnly ? [] : [{ name: 'run', input_schema: oldSchema }],
      messages: [
        { role: 'user', content: 'old request' },
        { role: 'assistant', content: [{ type: 'tool_use', id: 'old1', name: 'run', input: oldArgs }] },
        { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'old1', content: 'done' }] },
        { role: 'system', content: mutations },
        {
          role: 'assistant',
          content: [{ type: 'tool_use', id: 'new1', name: 'run', input: { toolSummary: 'new summary' } }],
        },
        { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'new1', content: 'done' }] },
      ],
    }
    const original = structuredClone(body)
    const canonical = canonicalizeInboundForAntigravity('anthropic', body)
    const calls = canonical.body.messages
      .flatMap((m) => (Array.isArray(m.content) ? m.content : []))
      .filter((b) => b.type === 'tool_use')
    assert.deepEqual(calls[0].input, futureOnly ? oldArgs : oldWireArgs, scenario)
    const hasNewSchema = scenario === 'replace' || futureOnly
    assert.deepEqual(
      calls[1].input,
      hasNewSchema ? { _client_toolSummary: 'new summary' } : { toolSummary: 'new summary' },
      scenario,
    )
    const ir = parseInboundToGemini('anthropic', body)
    const fallback = buildGeminiRequest(ir, { target: 'antigravity' })
    const fallbackCalls = fallback.contents.flatMap((m) => m.parts).filter((p) => p.functionCall)
    assert.deepEqual(
      fallbackCalls.map((p) => p.functionCall.args),
      calls.map((c) => c.input),
      scenario,
    )
    assert.equal(canonical.toolSchemasByName.has('run'), scenario !== 'remove')
    assert.deepEqual(
      restoreAgyBridgeToolArgs(
        { _client_toolSummary: 'reply', toolSummary: 'bridge' },
        canonical.toolSchemasByName.get('run'),
      ),
      hasNewSchema ? { toolSummary: 'reply' } : { _client_toolSummary: 'reply' },
      scenario,
    )
    assert.deepEqual(body, original)
  }
})

test('lowered schemas round-trip bridge aliases introduced by composed root properties', () => {
  for (const schema of [
    {
      type: 'object',
      properties: { toolSummary: { type: 'string' } },
      allOf: [{ properties: { _client_toolSummary: { type: 'string' } } }],
    },
    { allOf: [{ type: 'object', properties: { toolSummary: { type: 'string' } } }] },
  ]) {
    const ir = parseInboundToGemini('openai-chat', {
      model: 'gemini-4-neon',
      tools: [{ type: 'function', function: { name: 'run', parameters: schema } }],
      messages: [{ role: 'user', content: 'run' }],
    })
    const built = buildGeminiRequest(ir, { target: 'antigravity' })
    const props = built.tools[0].functionDeclarations[0].parameters.properties
    const alias = schema.properties ? '_client_toolSummary_2' : '_client_toolSummary'
    assert.ok(props[alias])
    assert.equal(props.toolSummary, undefined)
    const clientArgs = {
      toolSummary: 'business',
      ...(schema.properties ? { _client_toolSummary: 'client field' } : {}),
    }
    const wireArgs = { ...clientArgs, [alias]: 'business', toolSummary: 'bridge noise' }
    const events = []
    createGeminiRestoreTransform(ir.restoreContext, { target: 'antigravity' }).push(
      { kind: 'tool_call', name: 'run', args: wireArgs },
      (event) => events.push(event),
    )
    assert.deepEqual(events[0].args, clientArgs)
  }
})

for (const protocol of ['openai-responses', 'openai-chat', 'anthropic']) {
  for (const route of ['native', 'fallback']) {
    for (const reservedAliases of [0, 1, 2]) {
      test(`historical bridge alias collisions pass through (${protocol}, ${route}, reserved=${reservedAliases})`, () => {
        const properties = { toolSummary: { type: 'string' } }
        const args = { toolSummary: 'historical summary' }
        for (let i = 1; i <= reservedAliases; i += 1) {
          const key = `_client_toolSummary${i === 1 ? '' : `_${i}`}`
          properties[key] = { type: 'string' }
          args[key] = `declared field ${i}`
        }
        const alias = `_client_toolSummary${reservedAliases === 0 ? '' : `_${reservedAliases + 1}`}`
        // A previous tool definition allowed this field. Its historical value
        // remains in the conversation after the current schema removes it.
        args[alias] = 'historical extra field'
        const schema = { type: 'object', properties }
        const serialized = JSON.stringify(args, null, 2)
        const body = {
          model: 'gemini-4-neon',
          ...(protocol === 'openai-responses'
            ? {
                tools: [{ type: 'function', name: 'run', parameters: schema }],
                input: [
                  { type: 'function_call', call_id: 'c1', name: 'run', arguments: serialized },
                  { type: 'function_call_output', call_id: 'c1', output: 'done' },
                ],
              }
            : protocol === 'openai-chat'
              ? {
                  tools: [{ type: 'function', function: { name: 'run', parameters: schema } }],
                  messages: [
                    {
                      role: 'assistant',
                      tool_calls: [{ id: 'c1', type: 'function', function: { name: 'run', arguments: serialized } }],
                    },
                    { role: 'tool', tool_call_id: 'c1', content: 'done' },
                  ],
                }
              : {
                  max_tokens: 128,
                  tools: [{ name: 'run', input_schema: schema }],
                  messages: [
                    { role: 'assistant', content: [{ type: 'tool_use', id: 'c1', name: 'run', input: args }] },
                    { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'c1', content: 'done' }] },
                  ],
                }),
        }
        const original = structuredClone(body)
        if (route === 'native') {
          const canonical = canonicalizeInboundForAntigravity(protocol, body).body
          const forwarded =
            protocol === 'openai-responses'
              ? canonical.input[0].arguments
              : protocol === 'openai-chat'
                ? canonical.messages[0].tool_calls[0].function.arguments
                : canonical.messages[0].content[0].input
          assert.deepEqual(forwarded, protocol === 'anthropic' ? args : serialized)
        } else {
          const built = buildGeminiRequest(parseInboundToGemini(protocol, body), { target: 'antigravity' })
          const call = built.contents.flatMap((message) => message.parts).find((part) => part.functionCall).functionCall
          assert.deepEqual(call.args, args)
        }
        assert.deepEqual(body, original, 'historical values and caller schemas must remain unchanged')
      })
    }
  }
}

test('four protocols preserve colliding client fields through history and response restoration', async () => {
  const { canonicalizeInboundForAntigravity } = await import('../../src/lib/gemini/prompt-normalizer.mjs')
  for (const forbiddenAlias of [false, true]) {
    const schema = {
      type: 'object',
      properties: { toolSummary: { type: 'string' }, _client_toolSummary: forbiddenAlias ? false : { type: 'string' } },
      required: forbiddenAlias ? ['toolSummary'] : ['toolSummary', '_client_toolSummary'],
    }
    const args = {
      toolSummary: 'client summary',
      ...(!forbiddenAlias ? { _client_toolSummary: 'client alias field' } : {}),
    }
    const model = 'gemini-4-neon'
    const cases = [
      [
        'anthropic',
        {
          model,
          max_tokens: 128,
          tools: [{ name: 'run', input_schema: schema }],
          messages: [
            { role: 'assistant', content: [{ type: 'tool_use', id: 'c1', name: 'run', input: args }] },
            { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'c1', content: 'done' }] },
          ],
        },
        (b) => b.messages[0].content[0].input,
      ],
      [
        'openai-chat',
        {
          model,
          tools: [{ type: 'function', function: { name: 'run', parameters: schema } }],
          messages: [
            {
              role: 'assistant',
              tool_calls: [{ id: 'c1', type: 'function', function: { name: 'run', arguments: JSON.stringify(args) } }],
            },
            { role: 'tool', tool_call_id: 'c1', content: 'done' },
          ],
        },
        (b) => JSON.parse(b.messages[0].tool_calls[0].function.arguments),
      ],
      [
        'openai-responses',
        {
          model,
          tools: [{ type: 'function', name: 'run', parameters: schema }],
          input: [
            { type: 'function_call', call_id: 'c1', name: 'run', arguments: JSON.stringify(args) },
            { type: 'function_call_output', call_id: 'c1', output: 'done' },
          ],
        },
        (b) => JSON.parse(b.input[0].arguments),
      ],
      [
        'gemini',
        {
          model,
          tools: [{ function_declarations: [{ name: 'run', parameters: schema }] }],
          contents: [
            { role: 'model', parts: [{ function_call: { name: 'run', args } }] },
            { role: 'user', parts: [{ function_response: { name: 'run', response: { result: 'done' } } }] },
          ],
        },
        (b) => b.contents[0].parts[0].functionCall.args,
      ],
    ]
    for (const [protocol, body, historyArgs] of cases) {
      if (!forbiddenAlias && (protocol === 'openai-chat' || protocol === 'openai-responses')) {
        const conflicting = structuredClone(body)
        const tool = protocol === 'openai-chat' ? conflicting.tools[0].function : conflicting.tools[0]
        delete tool.parameters.properties._client_toolSummary
        const passthrough = canonicalizeInboundForAntigravity(protocol, conflicting)
        assert.deepEqual(historyArgs(passthrough.body), historyArgs(conflicting))
      }
      const canonical = canonicalizeInboundForAntigravity(protocol, body, { policy: { normalization: 'off' } })
      assert.deepEqual(
        restoreAgyBridgeToolArgs(
          historyArgs(canonical.body),
          canonical.toolSchemasByName.get(protocol === 'openai-responses' ? JSON.stringify(['', 'run']) : 'run'),
        ),
        args,
        protocol,
      )
      const ir = parseInboundToGemini(protocol, body)
      const outbound = buildGeminiRequest(ir, { target: 'antigravity' })
      const call = outbound.contents.flatMap((m) => m.parts).find((p) => p.functionCall).functionCall
      assert.equal(call.args.toolSummary, undefined, protocol)
      const wireSchema = outbound.tools[0].functionDeclarations[0].parameters
      assert.ok(wireSchema.properties._client_toolSummary_2, protocol)
      assert.ok(wireSchema.required.includes('_client_toolSummary_2'), protocol)
      assert.equal(Object.hasOwn(wireSchema.properties, '_client_toolSummary'), !forbiddenAlias, protocol)
      for (const key of Object.keys(call.args)) assert.ok(Object.hasOwn(wireSchema.properties, key), protocol)
      assert.deepEqual(restoreAgyBridgeToolArgs(call.args, ir.restoreContext.toolMap.get('run').schema), args, protocol)
      const events = []
      const restore = createGeminiRestoreTransform(ir.restoreContext, { target: 'antigravity' })
      restore.push({ kind: 'tool_call', name: 'run', args: { ...call.args, toolSummary: 'bridge noise' } }, (ev) =>
        events.push(ev),
      )
      assert.deepEqual(events[0].args, args, protocol)
    }
  }
})

test('Responses IR preserves namespace identities through dotted wire-name collisions and tool choices', () => {
  const definitions = [
    { name: 'run', namespace: 'safe', args: { toolSummary: 'namespaced', _client_toolSummary: 'business' } },
    { name: 'safe.run', args: { toolSummary: 'dotted' } },
    { name: 'run', args: { toolSummary: 'global' } },
  ]
  const tools = definitions.map(({ name, namespace, args }) => {
    const tool = {
      type: 'function',
      name,
      parameters: {
        type: 'object',
        properties: Object.fromEntries(Object.keys(args).map((key) => [key, { type: 'string' }])),
      },
    }
    return namespace ? { type: 'namespace', name: namespace, tools: [tool] } : tool
  })
  const input = definitions.flatMap(({ name, namespace, args }, index) => [
    {
      type: 'function_call',
      call_id: `history_${index}`,
      name,
      ...(namespace ? { namespace } : {}),
      arguments: JSON.stringify(args),
    },
    { type: 'function_call_output', call_id: `history_${index}`, output: 'done' },
  ])
  const body = { model: 'gemini-4-neon', tools, input }
  const ir = parseInboundToGemini('openai-responses', body)
  assert.equal(ir.tools.length, 3)
  const wireNames = ir.tools.map((tool) => tool.wireName)
  assert.equal(new Set(wireNames).size, 3)
  const expectedArgs = definitions.map((tool, index) =>
    index === 0
      ? { _client_toolSummary: tool.args._client_toolSummary, _client_toolSummary_2: tool.args.toolSummary }
      : { _client_toolSummary: tool.args.toolSummary },
  )
  const assertHistory = (outbound) => {
    const calls = outbound.contents.flatMap((message) => message.parts).filter((part) => part.functionCall)
    assert.deepEqual(
      calls.map((part) => [part.functionCall.name, part.functionCall.args]),
      wireNames.map((name, index) => [name, expectedArgs[index]]),
    )
    const results = outbound.contents.flatMap((message) => message.parts).filter((part) => part.functionResponse)
    assert.deepEqual(
      results.map((part) => part.functionResponse.name),
      wireNames,
    )
  }
  assertHistory(buildGeminiRequest(ir, { target: 'antigravity' }))
  const restored = []
  const transform = createGeminiRestoreTransform(ir.restoreContext, { target: 'antigravity' })
  for (const [index, name] of wireNames.entries()) {
    transform.push({ kind: 'tool_call', id: `reply_${index}`, name, args: expectedArgs[index] }, (ev) =>
      restored.push(ev),
    )
  }
  assert.deepEqual(
    restored.map((event) => [event.name, event.namespace || '', event.args]),
    definitions.map((tool) => [tool.name, tool.namespace || '', tool.args]),
  )
  for (const [index, tool] of definitions.entries()) {
    const choice = { type: 'function', name: tool.name, namespace: tool.namespace || 'functions' }
    for (const tool_choice of [choice, { type: 'allowed_tools', mode: 'required', tools: [choice] }]) {
      const selectedIr = parseInboundToGemini('openai-responses', { ...body, tool_choice })
      const outbound = buildGeminiRequest(selectedIr, { target: 'antigravity' })
      assert.deepEqual(outbound.toolConfig.functionCallingConfig.allowedFunctionNames, [wireNames[index]])
      assertHistory(outbound)
    }
  }
})

test('Responses nested forced choices preserve namespace through normalization and Gemini conversion', () => {
  const fn = { type: 'function', name: 'run', parameters: { type: 'object' } }
  const tools = [fn, ...['safe', 'unsafe'].map((name) => ({ type: 'namespace', name, tools: [fn] }))]
  for (const namespace of ['safe', 'unsafe', 'functions', '', undefined]) {
    const scope = namespace === undefined ? {} : { namespace }
    for (const tool_choice of [
      { type: 'function', name: 'run', ...scope },
      { function: { name: 'run' }, ...scope },
    ]) {
      const body = { model: 'gemini-4-neon', input: 'run the selected tool', tools, tool_choice }
      const original = structuredClone(body)
      const canonical = canonicalizeInboundForAntigravity('openai-responses', body).body
      assert.deepEqual(canonical.tool_choice, { type: 'function', name: 'run', ...scope })
      assert.deepEqual(
        canonicalizeInboundForAntigravity('openai-responses', canonical).body.tool_choice,
        canonical.tool_choice,
      )
      const expected = namespace && namespace !== 'functions' ? `${namespace}_run` : 'run'
      for (const request of [body, canonical]) {
        const ir = parseInboundToGemini('openai-responses', request)
        const outbound = buildGeminiRequest(ir, { target: 'antigravity' })
        assert.deepEqual(outbound.toolConfig.functionCallingConfig.allowedFunctionNames, [expected])
      }
      assert.deepEqual(body, original)
    }
  }
})

test('C5 inline text media: decodes UTF-8 text inlineData to text parts, enforces limits/validation, and keeps binary/image semantics', () => {
  const mdText = '# 设计文档\n\n包含多字节中文与 emoji 🚀 和代码 `const x = 1`。\n'
  const mdB64 = Buffer.from(mdText, 'utf8').toString('base64')
  const jsonText = '{"status":"ok","label":"测试"}'
  const jsonB64 = Buffer.from(jsonText, 'utf8').toString('base64')
  const pngB64 = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII='

  // 1. Gemini native `inlineData` with `text/markdown; charset=utf-8`, `application/json`, and `functionResponse.parts`
  const gemBody = {
    model: 'gemini-4-hydrogen',
    contents: [
      { role: 'user', parts: [{ text: '请读取附件' }] },
      { role: 'model', parts: [{ functionCall: { id: 'fc_1', name: 'read_doc', args: {} } }] },
      {
        role: 'user',
        parts: [
          {
            functionResponse: {
              id: 'fc_1',
              name: 'read_doc',
              response: { ok: true },
              parts: [{ inlineData: { mimeType: 'application/json; charset=utf-8', data: jsonB64 } }],
            },
          },
          { inlineData: { mimeType: 'text/markdown; charset=utf-8', data: mdB64 } },
          { inlineData: { mimeType: 'image/png', data: pngB64 } },
        ],
      },
    ],
  }

  const gemIr = parseInboundToGemini('gemini', gemBody)
  validateAntigravityTargetAdmission('gemini', gemBody, { ir: gemIr })
  const turn2Parts = gemIr.messages[2].parts
  assert.equal(turn2Parts[0].kind, 'tool_result')
  assert.equal(turn2Parts[0].files.length, 0)
  assert.match(turn2Parts[0].text, /"label":"测试"/)
  assert.deepEqual(turn2Parts[1], { kind: 'text', text: mdText, signature: '' })
  assert.deepEqual(turn2Parts[2], { kind: 'image', mediaType: 'image/png', data: pngB64 })

  // IR build for Antigravity emits text part (no text/markdown inlineData) while preserving image/png inlineData
  const agBuilt = buildGeminiRequest(gemIr, { target: 'antigravity', escapeSlashes: false })
  const agParts = agBuilt.contents[2].parts
  assert.ok(agParts.some((p) => typeof p.text === 'string' && p.text.includes('包含多字节中文与 emoji 🚀')))
  assert.ok(agParts.some((p) => p.inlineData?.mimeType === 'image/png' && p.inlineData?.data === pngB64))
  assert.equal(
    agParts.some((p) => p.inlineData && p.inlineData.mimeType !== 'image/png'),
    false,
  )
  for (const target of ['antigravity', 'gemini']) {
    for (const response of [{ ok: true }, { output: 'done' }, { error: 'failed' }, {}]) {
      const body = structuredClone(gemBody)
      body.contents[2].parts[0].functionResponse.response = response
      body.contents[2].parts[0].functionResponse.parts.push({ text: 'tool attachment note' })
      const built = buildGeminiRequest(parseInboundToGemini('gemini', body), { target, escapeSlashes: false })
      const parts = built.contents.flatMap((content) => content.parts)
      const toolResponse = parts.find((part) => part.functionResponse).functionResponse.response
      if (Object.keys(response).length) assert.deepEqual(toolResponse, response, target)
      const outboundText = parts
        .flatMap(
          (part) =>
            part.text ?? Object.values(part.functionResponse?.response || {}).filter((v) => typeof v === 'string'),
        )
        .join('\n')
      assert.equal(outboundText.split(jsonText).length - 1, 1, `${target}: tool text attachment emitted once`)
      assert.equal(outboundText.split('tool attachment note').length - 1, 1, `${target}: nested text emitted once`)
      assert.deepEqual(body.contents[2].parts[0].functionResponse.response, response)
    }
  }

  // Native wire passthrough canonicalizer also converts text inlineData to text parts and stays idempotent
  const canon1 = canonicalizeInboundForAntigravity('gemini', gemBody, {
    targetSupportsAcpAdmission: true,
    escapeSlashes: false,
  })
  const canon2 = canonicalizeInboundForAntigravity('gemini', canon1.body, {
    targetSupportsAcpAdmission: true,
    escapeSlashes: false,
  })
  assert.deepEqual(canon2.body, canon1.body)
  assert.equal(canon1.body.contents[2].parts[1].text, mdText)
  assert.equal(canon1.body.contents[2].parts[1].inlineData, undefined)
  assert.equal(canon1.body.contents[2].parts[0].functionResponse.parts[0].text, jsonText)
  assert.deepEqual(canon1.body.contents[2].parts[2], { inlineData: { mimeType: 'image/png', data: pngB64 } })

  // Anthropic base64 text/markdown document also decodes cleanly and passes Antigravity admission + canonicalization
  const anthBody = {
    model: 'gemini-4-hydrogen',
    max_tokens: 128,
    messages: [
      {
        role: 'user',
        content: [
          { type: 'document', source: { type: 'base64', media_type: 'text/markdown; charset=utf-8', data: mdB64 } },
        ],
      },
    ],
  }
  const anthIr = parseInboundToGemini('anthropic', anthBody)
  validateAntigravityTargetAdmission('anthropic', anthBody, { ir: anthIr })
  assert.deepEqual(anthIr.messages[0].parts, [{ kind: 'text', text: mdText, signature: '' }])
  const anthCanon = canonicalizeInboundForAntigravity('anthropic', anthBody, {
    targetSupportsAcpAdmission: true,
    escapeSlashes: false,
  })
  assert.deepEqual(anthCanon.body.messages[0].content, [{ type: 'text', text: mdText }])

  // 2. Decoded text obeys effective prompt_overflow_policy:
  //    - default `truncate` delegates >190,000B to CRAGGemini layered truncation while enforcing the 4 MiB OOM cap
  //    - explicit `reject` still enforces the 190,000-byte single-turn text gate (no bypass)
  const overTurnLimitB64 = Buffer.from('a'.repeat(MAX_ANTIGRAVITY_TURN_TEXT_BYTES + 1), 'utf8').toString('base64')
  const overTurnBody = {
    model: 'gemini-4-hydrogen',
    contents: [{ role: 'user', parts: [{ inlineData: { mimeType: 'text/markdown', data: overTurnLimitB64 } }] }],
  }
  const overTurnIr = parseInboundToGemini('gemini', overTurnBody)
  assert.doesNotThrow(() => validateAntigravityTargetAdmission('gemini', overTurnBody, { ir: overTurnIr }))
  assert.throws(
    () =>
      validateAntigravityTargetAdmission('gemini', overTurnBody, {
        ir: overTurnIr,
        routingOverrides: { prompt_overflow_policy: 'reject' },
      }),
    (err) => err?.status === 400 && err?.details?.reason === 'prompt_part_too_long',
  )

  // 3. Invalid base64, invalid UTF-8 bytes, and payloads exceeding anti-OOM ceiling all reject with 400
  assert.throws(
    () =>
      parseInboundToGemini('gemini', {
        model: 'gemini-4-hydrogen',
        contents: [
          { role: 'user', parts: [{ inlineData: { mimeType: 'text/markdown', data: '!!!not-valid-base64!!!' } }] },
        ],
      }),
    (err) => err?.status === 400 && err?.details?.reason === 'invalid_media',
  )
  assert.throws(
    () =>
      parseInboundToGemini('gemini', {
        model: 'gemini-4-hydrogen',
        contents: [
          {
            role: 'user',
            parts: [
              {
                inlineData: {
                  mimeType: 'text/markdown',
                  data: Buffer.from([0xff, 0xfe, 0x80, 0x81]).toString('base64'),
                },
              },
            ],
          },
        ],
      }),
    (err) => err?.status === 400 && err?.details?.reason === 'invalid_media',
  )
  const overOomB64 = 'A'.repeat(Math.ceil(((MAX_INLINE_TEXT_DECODE_BYTES + 64) * 4) / 3))
  assert.throws(
    () =>
      parseInboundToGemini('gemini', {
        model: 'gemini-4-hydrogen',
        contents: [{ role: 'user', parts: [{ inlineData: { mimeType: 'text/plain', data: overOomB64 } }] }],
      }),
    (err) => err?.status === 400 && err?.details?.reason === 'prompt_part_too_long',
  )

  // 4. Non-text binary media (application/pdf, video/mp4, image/svg+xml) remain rejected with 400 on Antigravity
  //    while non-Antigravity target ('gemini') preserves application/pdf inlineData intact
  for (const [mimeType, data] of [
    ['application/pdf', 'JVBERi0xLjQK'],
    ['video/mp4', 'AAAAIGZ0eXA='],
    ['image/svg+xml', Buffer.from('<svg></svg>', 'utf8').toString('base64')],
  ]) {
    const binBody = {
      model: 'gemini-4-hydrogen',
      contents: [{ role: 'user', parts: [{ inlineData: { mimeType, data } }] }],
    }
    const binIr = parseInboundToGemini('gemini', binBody)
    assert.throws(
      () => validateAntigravityTargetAdmission('gemini', binBody, { ir: binIr }),
      (err) => err?.status === 400 && err?.details?.reason === 'unsupported_media_type',
      `expected 400 unsupported_media_type for ${mimeType}`,
    )
    if (mimeType === 'application/pdf') {
      const directGemReq = buildGeminiRequest(binIr, { target: 'gemini' })
      assert.deepEqual(directGemReq.contents[0].parts[0], { inlineData: { mimeType, data } })
    }
  }

  // 5. All 4 supported inline image formats (PNG, JPEG, WebP, GIF) pass admission with zero regression
  for (const mimeType of ['image/png', 'image/jpeg', 'image/webp', 'image/gif']) {
    const imgBody = {
      model: 'gemini-4-hydrogen',
      contents: [{ role: 'user', parts: [{ inlineData: { mimeType, data: pngB64 } }] }],
    }
    const imgIr = parseInboundToGemini('gemini', imgBody)
    validateAntigravityTargetAdmission('gemini', imgBody, { ir: imgIr })
    assert.deepEqual(imgIr.messages[0].parts, [{ kind: 'image', mediaType: mimeType, data: pngB64 }])
  }
})

test('ACP 190K truncation alignment, K2 FIFO unconsumedByName + scoped continuationBinding, and K4 SSE RPC details/rawPayload', async () => {
  const { mapCragWorkerError } = await import('../../src/lib/gemini/direct-client.mjs')

  // 1. Default `truncate` allows >190KB (for CRAGGemini layered truncation) but still enforces 4 MiB OOM cap
  const body200k = {
    model: 'gemini-4-neon',
    contents: [{ role: 'user', parts: [{ text: 'x'.repeat(200_000) }] }],
  }
  assert.doesNotThrow(() => validateAntigravityTargetAdmission('gemini', body200k))
  assert.throws(
    () =>
      validateAntigravityTargetAdmission('gemini', body200k, {
        targetProtocolCapabilities: { prompt_overflow_policy: 'reject', max_acp_prompt_text_bytes: 190_000 },
      }),
    (err) =>
      err?.status === 400 && err?.details?.reason === 'prompt_part_too_long' && err?.details?.policy === 'reject',
  )
  const bodyOver4MiB = {
    model: 'gemini-4-neon',
    contents: [{ role: 'user', parts: [{ text: 'y'.repeat(4 * 1024 * 1024 + 1) }] }],
  }
  assert.throws(
    () => validateAntigravityTargetAdmission('gemini', bodyOver4MiB),
    (err) =>
      err?.status === 400 && err?.details?.reason === 'prompt_part_too_long' && err?.details?.policy === 'truncate',
  )

  // 2. K2: Gemini parallel same-name tool_results with mismatched synthetic IDs rewrite FIFO to actual call IDs
  const fifoBody = {
    model: 'gemini-4-neon',
    contents: [
      { role: 'user', parts: [{ text: 'read two files' }] },
      {
        role: 'model',
        parts: [
          { functionCall: { id: 'fc_real_1', name: 'read_file', args: { path: 'a.txt' } } },
          { functionCall: { id: 'fc_real_2', name: 'read_file', args: { path: 'b.txt' } } },
        ],
      },
      {
        role: 'user',
        parts: [
          { functionResponse: { id: 'wrong_synthetic_1', name: 'read_file', response: { content: 'A' } } },
          { functionResponse: { id: 'wrong_synthetic_2', name: 'read_file', response: { content: 'B' } } },
        ],
      },
    ],
  }
  const fifoIr = parseInboundToGemini('gemini', fifoBody)
  validateAntigravityTargetAdmission('gemini', fifoBody, { ir: fifoIr })
  const toolResults = fifoIr.messages[2].parts.filter((p) => p.kind === 'tool_result')
  assert.deepEqual(
    toolResults.map((p) => p.callId),
    ['fc_real_1', 'fc_real_2'],
  )

  // 3. K2: continuationBinding orphan exemption is scoped to continuationBinding.accountId === targetAccountId
  const orphanToolResultBody = {
    model: 'gemini-4-neon',
    max_tokens: 128,
    messages: [{ role: 'user', content: [{ type: 'tool_result', tool_use_id: 'call_suspended_1', content: 'done' }] }],
  }
  const binding = { accountId: 'env-a', conversationId: 'conv_1', sessionId: 'sess_1' }
  assert.doesNotThrow(() =>
    validateAntigravityTargetAdmission('anthropic', orphanToolResultBody, {
      continuationBinding: binding,
      targetAccountId: 'env-a',
    }),
  )
  assert.throws(
    () =>
      validateAntigravityTargetAdmission('anthropic', orphanToolResultBody, {
        continuationBinding: binding,
        targetAccountId: 'env-b',
      }),
    (err) => err?.status === 400 && err?.details?.reason === 'unmatched_tool_result',
  )

  // 4. K4: parseGeminiSseFrame preserves rawPayload and parses Google RPC array details[].metadata.{retryable,failoverable}
  const rpcCancelledFrame = `data: ${JSON.stringify({
    error: {
      code: 499,
      status: 'CANCELLED',
      message: 'Turn cancelled by client',
      details: [
        {
          '@type': 'type.googleapis.com/google.rpc.ErrorInfo',
          reason: 'cancelled',
          metadata: { retryable: 'false', failoverable: 'false' },
        },
      ],
    },
  })}\n\n`
  const parsedSse = parseGeminiSseFrame(rpcCancelledFrame)
  assert.equal(parsedSse.kind, 'error')
  assert.equal(parsedSse.reason, 'cancelled')
  assert.equal(parsedSse.retryable, false)
  assert.equal(parsedSse.failoverable, false)
  assert.ok(parsedSse.rawPayload && typeof parsedSse.rawPayload === 'object')
  const mappedCancelled = mapCragWorkerError(parsedSse.status, parsedSse.rawPayload)
  assert.equal(mappedCancelled.status, 499)
  assert.equal(mappedCancelled.code, 'gemini_inference_cancelled')
  assert.equal(mappedCancelled.retryable, false)
  assert.equal(mappedCancelled.failoverable, false)
})

test('adaptive thinking omits hardcoded medium effort and respects injected defaultEffort & thinkingDisabled across protocols', () => {
  assert.equal(DEFAULT_GEMINI_EFFORT, 'medium')

  // 1. Anthropic `thinking: { type: 'adaptive' }` without `output_config.effort` leaves `effort: ''` so runtime default takes effect.
  const adaptiveNoEffort = parseInboundToGemini('anthropic', {
    model: 'gemini-3-flash',
    max_tokens: 1024,
    thinking: { type: 'adaptive' },
    messages: [{ role: 'user', content: 'Explain concisely' }],
  })
  assert.equal(adaptiveNoEffort.thinking?.enabled, true)
  assert.equal(adaptiveNoEffort.thinking?.disabled, false)
  assert.equal(adaptiveNoEffort.thinking?.effort, '')
  assert.equal(adaptiveNoEffort.thinkingDisabled, false)
  assert.deepEqual(buildThinkingConfig(adaptiveNoEffort, 'gemini-3-flash'), {
    includeThoughts: true,
    thinkingLevel: 'medium',
  })
  assert.deepEqual(buildThinkingConfig(adaptiveNoEffort, 'gemini-3-flash', { defaultEffort: 'minimal' }), {
    includeThoughts: true,
    thinkingLevel: 'minimal',
  })
  assert.deepEqual(
    buildGeminiRequest(adaptiveNoEffort, { target: 'antigravity', includeThinkingConfig: true }).generationConfig
      .thinkingConfig,
    { includeThoughts: true, thinkingLevel: 'medium' },
  )

  // Explicit `output_config.effort` still takes precedence over runtime default.
  const adaptiveHigh = parseInboundToGemini('anthropic', {
    model: 'gemini-3-flash',
    max_tokens: 1024,
    thinking: { type: 'adaptive' },
    output_config: { effort: 'high' },
    messages: [{ role: 'user', content: 'Explain deeply' }],
  })
  assert.equal(adaptiveHigh.thinking?.effort, 'high')
  assert.deepEqual(buildThinkingConfig(adaptiveHigh, 'gemini-3-flash', { defaultEffort: 'low' }), {
    includeThoughts: true,
    thinkingLevel: 'high',
  })

  // 2. OpenAI Chat `thinking: { type: 'adaptive' }` without effort leaves `effort: ''`.
  const chatAdaptive = parseInboundToGemini('openai-chat', {
    model: 'gemini-3-flash',
    thinking: { type: 'adaptive' },
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(chatAdaptive.thinking?.enabled, true)
  assert.equal(chatAdaptive.thinking?.effort, '')
  assert.equal(chatAdaptive.thinkingDisabled, false)
  assert.deepEqual(buildThinkingConfig(chatAdaptive, 'gemini-3-flash', { defaultEffort: 'low' }), {
    includeThoughts: true,
    thinkingLevel: 'low',
  })

  // 3. `buildThinkingConfig()` omits thinking when `defaultEffort: 'off'` or on non-thinking image models, and defaults `'auto'` to the medium policy default.
  const bareIr = parseInboundToGemini('openai-chat', {
    model: 'gemini-3-flash',
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(buildThinkingConfig(bareIr, 'gemini-3-flash', { defaultEffort: 'off' }), null)
  assert.deepEqual(buildThinkingConfig(bareIr, 'gemini-3-flash', { defaultEffort: 'auto' }), {
    includeThoughts: true,
    thinkingLevel: 'medium',
  })
  assert.deepEqual(buildThinkingConfig(bareIr, 'gemini-3-flash', { defaultEffort: 'high' }), {
    includeThoughts: true,
    thinkingLevel: 'high',
  })
  assert.equal(buildThinkingConfig(bareIr, 'gemini-3.1-flash-image', { defaultEffort: 'low' }), null)

  // 4. `thinkingDisabled: true` accuracy across all disabled inputs.
  const disabledCases = [
    [
      'anthropic',
      {
        model: 'gemini-3-flash',
        max_tokens: 64,
        thinking: { type: 'disabled' },
        messages: [{ role: 'user', content: 'hi' }],
      },
    ],
    [
      'anthropic',
      {
        model: 'gemini-3-flash',
        max_tokens: 64,
        output_config: { effort: 'none' },
        messages: [{ role: 'user', content: 'hi' }],
      },
    ],
    [
      'anthropic',
      {
        model: 'gemini-3-flash',
        max_tokens: 64,
        output_config: { effort: 'off' },
        messages: [{ role: 'user', content: 'hi' }],
      },
    ],
    [
      'anthropic',
      {
        model: 'gemini-3-flash',
        max_tokens: 64,
        thinking: { type: 'adaptive' },
        output_config: { effort: 'none' },
        messages: [{ role: 'user', content: 'hi' }],
      },
    ],
    ['openai-chat', { model: 'gemini-3-flash', reasoning_effort: 'none', messages: [{ role: 'user', content: 'hi' }] }],
    [
      'openai-chat',
      { model: 'gemini-3-flash', thinking: { type: 'disabled' }, messages: [{ role: 'user', content: 'hi' }] },
    ],
    ['openai-responses', { model: 'gemini-3-flash', reasoning: { effort: 'none' }, input: 'hi' }],
    [
      'gemini',
      {
        model: 'gemini-3-flash',
        contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
        generationConfig: { thinkingConfig: { thinkingBudget: 0 } },
      },
    ],
  ]
  for (const [proto, payload] of disabledCases) {
    const parsed = parseInboundToGemini(proto, payload)
    assert.equal(parsed.thinkingDisabled, true, `${proto} disabled thinking`)
    assert.equal(parsed.thinking?.disabled, true, `${proto} ir.thinking.disabled`)
    assert.equal(parsed.thinking?.enabled, false, `${proto} ir.thinking.enabled`)
    assert.deepEqual(buildThinkingConfig(parsed, 'gemini-3-flash', { defaultEffort: 'high' }), {
      thinkingLevel: 'low',
      includeThoughts: false,
    })
  }
})

test('capability-driven buildThinkingConfig & buildGeminiRequest convert thinking/effort across level, budget, 3P, and non-thinking models', () => {
  const xhighIr = parseInboundToGemini('openai-chat', {
    model: 'gemini-4-neon',
    reasoning_effort: 'xhigh',
    messages: [{ role: 'user', content: 'analyze' }],
  })
  assert.deepEqual(buildThinkingConfig(xhighIr, 'gemini-4-neon'), {
    includeThoughts: true,
    thinkingLevel: 'xhigh',
  })
  assert.deepEqual(buildThinkingConfig(xhighIr, 'gemini-4-carbon'), {
    includeThoughts: true,
    thinkingLevel: 'high',
  })
  assert.deepEqual(buildThinkingConfig(xhighIr, 'gemini-3.8-flash'), {
    includeThoughts: true,
    thinkingLevel: 'high',
  })
  assert.deepEqual(buildThinkingConfig(xhighIr, 'gemini-2.5-pro'), {
    includeThoughts: true,
    thinkingBudget: 24576,
  })

  const minimalIr = parseInboundToGemini('openai-responses', {
    model: 'gemini-3-flash',
    effort: 'minimal',
    input: 'quick check',
  })
  assert.deepEqual(buildThinkingConfig(minimalIr, 'gemini-3-flash'), {
    includeThoughts: true,
    thinkingLevel: 'minimal',
  })
  assert.deepEqual(buildThinkingConfig(minimalIr, 'gemini-4-argon'), {
    includeThoughts: true,
    thinkingLevel: 'low',
  })

  // Non-thinking image models strip explicit thinking/budget/effort instead of emitting invalid thinkingConfig
  const explicitImageIr = parseInboundToGemini('anthropic', {
    model: 'gemini-3.1-flash-image',
    max_tokens: 1024,
    thinking: { type: 'enabled', budget_tokens: 8192 },
    output_config: { effort: 'high' },
    messages: [{ role: 'user', content: 'draw a cat' }],
  })
  assert.equal(buildThinkingConfig(explicitImageIr, 'gemini-3.1-flash-image', { defaultEffort: 'high' }), null)
  assert.equal(buildThinkingConfig(explicitImageIr, 'nano-banana-2', { defaultEffort: 'high' }), null)
  const directImgReq = buildGeminiRequest(explicitImageIr, { target: 'gemini', model: 'gemini-3.1-flash-image' })
  assert.equal(directImgReq.generationConfig?.thinkingConfig, undefined)
  const agImgReq = buildGeminiRequest(explicitImageIr, {
    target: 'antigravity',
    model: 'gemini-3.1-flash-image',
    includeThinkingConfig: true,
    defaultEffort: 'high',
  })
  assert.equal(agImgReq.generationConfig?.thinkingConfig, undefined)

  // Claude Haiku (`enabled_only` budget) and OpenAI 3P (`effort` mode) via IR fallback
  const haikuIr = parseInboundToGemini('anthropic', {
    model: 'anti-claude-haiku-4-5',
    max_tokens: 4096,
    thinking: { type: 'adaptive' },
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.deepEqual(buildThinkingConfig(haikuIr, 'claude-haiku-4-5', { target: 'antigravity' }), {
    includeThoughts: true,
    thinkingBudget: 8192,
  })
  const gpt3pIr = parseInboundToGemini('openai-chat', {
    model: 'gpt-oss-120b-medium',
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.deepEqual(buildThinkingConfig(gpt3pIr, 'gpt-oss-120b-medium', { target: 'antigravity' }), {
    includeThoughts: true,
    thinkingLevel: 'medium',
  })
})

test('inline plain-text media decodes to UTF-8 across all 4 protocols while single-violation invalid/binary cases fail with exact 400 reason', () => {
  const mdBase64 = Buffer.from('# Design Spec\n- item 1', 'utf8').toString('base64')
  const csvBase64 = Buffer.from('id,name\n1,alice', 'utf8').toString('base64')
  const jsonBase64 = Buffer.from('{"ok":true}', 'utf8').toString('base64')
  const pngBase64 = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII='

  // 1. Gemini inlineData + functionResponse.parts[].inlineData
  const gemIr = parseInboundToGemini('gemini', {
    model: 'gemini-4-neon',
    contents: [
      {
        role: 'user',
        parts: [
          { inlineData: { mimeType: 'text/markdown; charset=utf-8', data: mdBase64 } },
          { inlineData: { mimeType: 'image/png', data: pngBase64 } },
        ],
      },
      { role: 'model', parts: [{ functionCall: { id: 'c1', name: 'fetch_csv', args: {} } }] },
      {
        role: 'user',
        parts: [
          {
            functionResponse: {
              id: 'c1',
              name: 'fetch_csv',
              response: { status: 'ok' },
              parts: [{ inlineData: { mimeType: 'text/csv', data: csvBase64 } }],
            },
          },
        ],
      },
    ],
  })
  assert.doesNotThrow(() => validateAntigravityTargetAdmission('gemini', {}, { ir: gemIr }))
  assert.equal(gemIr.messages[0].parts[0].kind, 'text')
  assert.match(gemIr.messages[0].parts[0].text, /# Design Spec/)
  assert.equal(gemIr.messages[0].parts[1].kind, 'image')
  assert.match(gemIr.messages[2].parts[0].text, /id,name\n1,alice/)

  // 2. Anthropic document (base64, data: URL, and nested inside tool_result)
  const anthIr = parseInboundToGemini('anthropic', {
    model: 'gemini-4-neon',
    max_tokens: 128,
    messages: [
      {
        role: 'user',
        content: [
          { type: 'document', source: { type: 'base64', media_type: 'text/markdown', data: mdBase64 } },
          { type: 'document', source: { type: 'url', url: `data:application/json;base64,${jsonBase64}` } },
        ],
      },
      { role: 'assistant', content: [{ type: 'tool_use', id: 'tu_1', name: 'read_doc', input: {} }] },
      {
        role: 'user',
        content: [
          {
            type: 'tool_result',
            tool_use_id: 'tu_1',
            content: [{ type: 'document', source: { type: 'base64', media_type: 'text/csv', data: csvBase64 } }],
          },
        ],
      },
    ],
  })
  assert.doesNotThrow(() => validateAntigravityTargetAdmission('anthropic', {}, { ir: anthIr }))
  assert.equal(anthIr.messages[0].parts.length, 2)
  assert.match(anthIr.messages[0].parts[0].text, /# Design Spec/)
  assert.equal(anthIr.messages[0].parts[1].text, '{"ok":true}')
  assert.match(anthIr.messages[2].parts[0].text, /1,alice/)

  // 3. OpenAI Chat file (data URI, bare base64 + media_type, bare base64 + filename inference)
  const chatIr = parseInboundToGemini('openai-chat', {
    model: 'gemini-4-neon',
    messages: [
      {
        role: 'user',
        content: [
          { type: 'file', file: { file_data: `data:text/markdown;base64,${mdBase64}` } },
          { type: 'file', file: { media_type: 'application/json', data: jsonBase64 } },
          { type: 'file', file: { filename: 'table.csv', file_data: csvBase64 } },
        ],
      },
    ],
  })
  assert.doesNotThrow(() => validateAntigravityTargetAdmission('openai-chat', {}, { ir: chatIr }))
  assert.equal(chatIr.messages[0].parts.length, 3)
  assert.ok(chatIr.messages[0].parts.every((p) => p.kind === 'text'))

  // 4. OpenAI Responses input_file (file_data, file_url data URI, top-level input_file, and inside function_call_output)
  const respIr = parseInboundToGemini('openai-responses', {
    model: 'gemini-4-neon',
    input: [
      { type: 'input_file', filename: 'README.md', file_data: mdBase64 },
      {
        type: 'message',
        role: 'user',
        content: [{ type: 'input_file', file_url: `data:text/csv;base64,${csvBase64}` }],
      },
      { type: 'function_call', call_id: 'fc_doc', name: 'load_cfg', arguments: '{}' },
      {
        type: 'function_call_output',
        call_id: 'fc_doc',
        output: [{ type: 'input_file', media_type: 'application/json', file_data: jsonBase64 }],
      },
    ],
  })
  assert.doesNotThrow(() => validateAntigravityTargetAdmission('openai-responses', {}, { ir: respIr }))
  assert.match(respIr.messages[0].parts[0].text, /# Design Spec/)
  assert.match(respIr.messages[1].parts[0].text, /1,alice/)
  assert.equal(respIr.messages[3].parts[0].text, '{"ok":true}')

  // Direct Gemini API preserves binary PDF/audio inlineData while decoding text/markdown
  const directMixedIr = parseInboundToGemini('gemini', {
    model: 'gemini-2.5-pro',
    contents: [
      {
        role: 'user',
        parts: [
          { inlineData: { mimeType: 'application/pdf', data: Buffer.from('%PDF-1.4').toString('base64') } },
          { inlineData: { mimeType: 'audio/wav', data: Buffer.from('RIFF').toString('base64') } },
          { inlineData: { mimeType: 'text/markdown', data: mdBase64 } },
        ],
      },
    ],
  })
  const directMixedReq = buildGeminiRequest(directMixedIr, { target: 'gemini' })
  assert.equal(directMixedReq.contents[0].parts[0].inlineData.mimeType, 'application/pdf')
  assert.equal(directMixedReq.contents[0].parts[1].inlineData.mimeType, 'audio/wav')
  assert.match(directMixedReq.contents[0].parts[2].text, /# Design Spec/)

  // Independent single-rule 400 negative cases
  assert.throws(
    () =>
      parseInboundToGemini('gemini', {
        model: 'gemini-4-neon',
        contents: [{ role: 'user', parts: [{ inlineData: { mimeType: 'text/markdown', data: '%%%not-base64%%%' } }] }],
      }),
    (err) => err?.status === 400 && err?.details?.reason === 'invalid_media',
  )
  assert.throws(
    () =>
      parseInboundToGemini('anthropic', {
        model: 'gemini-4-neon',
        messages: [
          {
            role: 'user',
            content: [
              {
                type: 'document',
                source: {
                  type: 'base64',
                  media_type: 'text/plain',
                  data: Buffer.from([0xff, 0xfe, 0xfd]).toString('base64'),
                },
              },
            ],
          },
        ],
      }),
    (err) => err?.status === 400 && err?.details?.reason === 'invalid_media',
  )
  const over2MiBBase64 = Buffer.alloc(MAX_INLINE_TEXT_DECODE_BYTES + 32, 0x61).toString('base64')
  assert.throws(
    () =>
      parseInboundToGemini('openai-chat', {
        model: 'gemini-4-neon',
        messages: [
          { role: 'user', content: [{ type: 'file', file: { media_type: 'text/plain', data: over2MiBBase64 } }] },
        ],
      }),
    (err) => err?.status === 400 && err?.details?.reason === 'prompt_part_too_long',
  )
  const over190KbBase64 = Buffer.alloc(MAX_ANTIGRAVITY_TURN_TEXT_BYTES + 64, 0x62).toString('base64')
  assert.throws(
    () => {
      const ir = parseInboundToGemini('gemini', {
        model: 'gemini-4-neon',
        contents: [{ role: 'user', parts: [{ inlineData: { mimeType: 'text/markdown', data: over190KbBase64 } }] }],
      })
      validateAntigravityTargetAdmission('gemini', {}, { ir, routingOverrides: { prompt_overflow_policy: 'reject' } })
    },
    (err) => err?.status === 400 && err?.details?.reason === 'prompt_part_too_long',
  )
  assert.throws(
    () => {
      const ir = parseInboundToGemini('gemini', {
        model: 'gemini-4-neon',
        contents: [
          {
            role: 'user',
            parts: [{ inlineData: { mimeType: 'image/svg+xml', data: Buffer.from('<svg/>').toString('base64') } }],
          },
        ],
      })
      validateAntigravityTargetAdmission('gemini', {}, { ir, routingOverrides: { prompt_overflow_policy: 'reject' } })
    },
    (err) => err?.status === 400 && err?.details?.reason === 'unsupported_media_type',
  )
  assert.throws(
    () => {
      const ir = parseInboundToGemini('openai-responses', {
        model: 'gemini-4-neon',
        input: [
          { type: 'function_call', call_id: 'fc_pdf', name: 'gen_pdf', arguments: '{}' },
          {
            type: 'function_call_output',
            call_id: 'fc_pdf',
            output: [
              {
                type: 'input_file',
                media_type: 'application/pdf',
                file_data: Buffer.from('%PDF-1.4').toString('base64'),
              },
            ],
          },
        ],
      })
      validateAntigravityTargetAdmission('openai-responses', {}, { ir })
    },
    (err) => err?.status === 400 && err?.details?.reason === 'unsupported_media_type',
  )
})

test('tool schema cleaning, MODE_UNSPECIFIED normalization, and missing tool name 400s across all 4 protocols', () => {
  const dirtySchema = {
    $schema: 'https://json-schema.org/draft/2020-12/schema',
    $id: 'https://example.com/tool.json',
    $comment: 'internal note',
    examples: [{ query: 'hello' }],
    unevaluatedProperties: false,
    type: 'OBJECT',
    properties: {
      query: { type: 'str', examples: ['foo'], deprecated: true, pattern: '^(?!bad)[a-z]+$' },
      limit: { type: 'int64', exclusiveMinimum: 0, exclusiveMaximum: 100 },
      payload: {
        type: 'dict',
        properties: { ok: { type: 'bool' } },
        required: ['ok', 'non_existent_prop', 'ok'],
      },
      anything: { type: 'any' },
    },
    required: ['query', 'missing_root_prop'],
  }

  for (const plain of [false, true]) {
    const cleaned = sanitizeGeminiSchema(dirtySchema, { plain })
    assert.equal(cleaned.$schema, undefined)
    assert.equal(cleaned.$id, undefined)
    assert.equal(cleaned.$comment, undefined)
    assert.equal(cleaned.examples, undefined)
    assert.equal(cleaned.unevaluatedProperties, undefined)
    assert.equal(cleaned.type, 'object')
    assert.equal(cleaned.properties.query.type, 'string')
    assert.equal(cleaned.properties.query.pattern, undefined)
    assert.equal(cleaned.properties.limit.type, 'integer')
    assert.equal(cleaned.properties.limit.minimum, 0)
    assert.equal(cleaned.properties.limit.maximum, 100)
    assert.equal(cleaned.properties.payload.type, 'object')
    assert.deepEqual(cleaned.properties.payload.required, ['ok'])
    assert.equal(cleaned.properties.anything.type, undefined)
    assert.deepEqual(cleaned.required, ['query'])
    assert.deepEqual(sanitizeGeminiSchema({}, { plain }), { type: 'object', properties: {} })
  }

  // Gemini MODE_UNSPECIFIED normalizes to auto (or required/name when allowedFunctionNames is set)
  const unspecAuto = parseInboundToGemini('gemini', {
    model: 'gemini-4-neon',
    tools: [{ functionDeclarations: [{ name: 'ping', parameters: {} }] }],
    toolConfig: { functionCallingConfig: { mode: 'MODE_UNSPECIFIED' } },
    contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
  })
  assert.equal(unspecAuto.toolChoice, 'auto')
  assert.deepEqual(
    buildGeminiRequest(unspecAuto, { target: 'antigravity' }).tools[0].functionDeclarations[0].parameters,
    {
      type: 'object',
      properties: {},
    },
  )

  const unspecAllowed = parseInboundToGemini('gemini', {
    model: 'gemini-4-neon',
    tools: [
      {
        functionDeclarations: [
          { name: 'ping', parameters: {} },
          { name: 'pong', parameters: {} },
        ],
      },
    ],
    toolConfig: { functionCallingConfig: { mode: 'MODE_UNSPECIFIED', allowedFunctionNames: ['ping'] } },
    contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
  })
  assert.equal(unspecAllowed.toolChoice, 'name:ping')

  // Anthropic string / function tool_choice variants
  const anthChoice = parseInboundToGemini('anthropic', {
    model: 'gemini-4-neon',
    tools: [{ name: 'lookup', input_schema: {} }],
    tool_choice: { type: 'function', function: { name: 'lookup' } },
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(anthChoice.toolChoice, 'name:lookup')

  // Independent single-rule 400s for missing tool declaration name across all 4 protocols
  const missingNameCases = [
    [
      'gemini',
      {
        model: 'gemini-4-neon',
        tools: [{ functionDeclarations: [{ description: 'no name', parameters: { type: 'object' } }] }],
        contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
      },
    ],
    [
      'openai-chat',
      {
        model: 'gemini-4-neon',
        tools: [{ type: 'function', function: { description: 'no name', parameters: { type: 'object' } } }],
        messages: [{ role: 'user', content: 'hi' }],
      },
    ],
    [
      'openai-responses',
      {
        model: 'gemini-4-neon',
        tools: [{ type: 'function', description: 'no name', parameters: { type: 'object' } }],
        input: 'hi',
      },
    ],
    [
      'anthropic',
      {
        model: 'gemini-4-neon',
        tools: [{ description: 'no name', input_schema: { type: 'object' } }],
        messages: [{ role: 'user', content: 'hi' }],
      },
    ],
  ]
  for (const [proto, badPayload] of missingNameCases) {
    assert.throws(
      () => parseInboundToGemini(proto, badPayload),
      (err) => err?.status === 400 && err?.code === 'gemini_invalid_request',
      `expected 400 for missing tool name in ${proto}`,
    )
  }
})

test('K2 & P1 tool call ID pairing: id-less/mismatched FIFO binding, legacy function_call, and historical orphan degradation vs single-turn orphan 400', () => {
  // 1. Gemini id-less functionCall + functionResponse carrying explicit fr.id -> adopt identical canonical id
  const idlessAdoptIr = parseInboundToGemini('gemini', {
    model: 'gemini-4-neon',
    contents: [
      { role: 'user', parts: [{ text: 'read config' }] },
      { role: 'model', parts: [{ functionCall: { name: 'read_file', args: { path: 'a.json' } } }] },
      {
        role: 'user',
        parts: [{ functionResponse: { id: 'client_fr_77', name: 'read_file', response: { result: '{}' } } }],
      },
    ],
  })
  assert.doesNotThrow(() => validateAntigravityTargetAdmission('gemini', {}, { ir: idlessAdoptIr }))
  const agIdless = buildGeminiRequest(idlessAdoptIr, { target: 'antigravity' })
  assert.equal(agIdless.contents[1].parts[0].functionCall.id, 'client_fr_77')
  assert.equal(agIdless.contents[2].parts[0].functionResponse.id, 'client_fr_77')

  // 2. Gemini explicit fc.id + mismatched fr.id + parallel same-name FIFO binding
  const fifoIr = parseInboundToGemini('gemini', {
    model: 'gemini-4-neon',
    contents: [
      { role: 'user', parts: [{ text: 'read two files' }] },
      {
        role: 'model',
        parts: [
          { functionCall: { id: 'fc_alpha', name: 'read_file', args: { path: '1.txt' } } },
          { functionCall: { id: 'fc_beta', name: 'read_file', args: { path: '2.txt' } } },
        ],
      },
      {
        role: 'user',
        parts: [
          { functionResponse: { id: 'wrong_1', name: 'mcp_crag_read_file', response: { result: 'one' } } },
          { functionResponse: { name: 'read_file', response: { result: 'two' } } },
        ],
      },
    ],
  })
  assert.doesNotThrow(() => validateAntigravityTargetAdmission('gemini', {}, { ir: fifoIr }))
  const agFifo = buildGeminiRequest(fifoIr, { target: 'antigravity' })
  assert.equal(agFifo.contents[2].parts[0].functionResponse.id, 'fc_alpha')
  assert.equal(agFifo.contents[2].parts[1].functionResponse.id, 'fc_beta')

  // 3. Legacy OpenAI Chat assistant.function_call + role:function pairs to identical canonical call_id
  const legacyIr = parseInboundToGemini('openai-chat', {
    model: 'gemini-4-neon',
    functions: [{ name: 'get_time', parameters: { type: 'object', properties: {} } }],
    messages: [
      { role: 'user', content: 'what time is it?' },
      { role: 'assistant', content: null, function_call: { name: 'get_time', arguments: '{}' } },
      { role: 'function', name: 'get_time', content: '12:00 UTC' },
    ],
  })
  assert.doesNotThrow(() => validateAntigravityTargetAdmission('openai-chat', {}, { ir: legacyIr }))
  const agLegacy = buildGeminiRequest(legacyIr, { target: 'antigravity' })
  assert.equal(agLegacy.contents[1].parts[0].functionCall.id, agLegacy.contents[2].parts[0].functionResponse.id)

  // 4. Context-window-truncated historical orphan tool_result degrades safely to text instead of 400
  const truncatedAnthIr = parseInboundToGemini('anthropic', {
    model: 'gemini-4-neon',
    max_tokens: 128,
    messages: [
      {
        role: 'user',
        content: [{ type: 'tool_result', tool_use_id: 'truncated_old_call', content: 'old tool output' }],
      },
      { role: 'assistant', content: 'Understood old output.' },
      { role: 'user', content: 'Now answer the next question.' },
    ],
  })
  assert.doesNotThrow(() => validateAntigravityTargetAdmission('anthropic', {}, { ir: truncatedAnthIr }))
  assert.equal(truncatedAnthIr.messages[0].parts[0].kind, 'text')
  assert.match(
    truncatedAnthIr.messages[0].parts[0].text,
    /\[Historical tool result \(truncated_old_call\)\]: old tool output/,
  )

  // 5. Pure single-turn orphan tool_result without continuationBinding still fails with 400 unmatched_tool_result
  const singleOrphanIr = parseInboundToGemini('anthropic', {
    model: 'gemini-4-neon',
    max_tokens: 64,
    messages: [{ role: 'user', content: [{ type: 'tool_result', tool_use_id: 'orphan_only', content: 'x' }] }],
  })
  assert.throws(
    () => validateAntigravityTargetAdmission('anthropic', {}, { ir: singleOrphanIr }),
    (err) => err?.status === 400 && err?.details?.reason === 'unmatched_tool_result',
  )
  assert.doesNotThrow(() =>
    validateAntigravityTargetAdmission(
      'anthropic',
      {},
      { ir: singleOrphanIr, continuationBinding: { accountId: 'a1' } },
    ),
  )
})

test('Antigravity rejects partial, duplicate, or unknown results for an explicit tool batch', () => {
  const makeBody = (results) => ({
    model: 'gemini-3-pro',
    messages: [
      { role: 'user', content: 'read three files' },
      {
        role: 'assistant',
        content: ['a', 'b', 'c'].map((id) => ({
          type: 'tool_use',
          id: `toolu_${id}`,
          name: 'read_probe',
          input: { path: `${id}.txt` },
        })),
      },
      {
        role: 'user',
        content: results.map(([id, content]) => ({
          type: 'tool_result',
          tool_use_id: id,
          content,
        })),
      },
    ],
  })
  const complete = makeBody([
    ['toolu_c', 'result-c'],
    ['toolu_a', 'result-a'],
    ['toolu_b', 'result-b'],
  ])
  const completeIr = parseInboundToGemini('anthropic', complete)
  const duplicateCalls = makeBody([
    ['toolu_a', 'result-a'],
    ['toolu_b', 'result-b'],
  ])
  duplicateCalls.messages[1].content[2].id = 'toolu_b'
  assert.throws(
    () => validateAntigravityTargetAdmission('anthropic', duplicateCalls),
    (error) => error?.status === 400 && error?.details?.reason === 'unmatched_tool_result',
  )
  assert.doesNotThrow(() => validateAntigravityTargetAdmission('anthropic', complete, { ir: completeIr }))
  const wire = buildGeminiRequest(completeIr, { target: 'antigravity' })
  assert.deepEqual(
    wire.contents.at(-1).parts.map(({ functionResponse }) => [functionResponse.id, functionResponse.response.result]),
    [
      ['toolu_c', 'result-c'],
      ['toolu_a', 'result-a'],
      ['toolu_b', 'result-b'],
    ],
  )
  for (const results of [
    [
      ['toolu_a', 'result-a'],
      ['toolu_c', 'result-c'],
    ],
    [
      ['toolu_a', 'result-a'],
      ['toolu_a', 'duplicate'],
      ['toolu_b', 'result-b'],
    ],
    [
      ['toolu_a', 'result-a'],
      ['toolu_b', 'result-b'],
      ['unknown', 'wrong'],
    ],
  ]) {
    const body = makeBody(results)
    const ir = parseInboundToGemini('anthropic', body)
    assert.throws(
      () => validateAntigravityTargetAdmission('anthropic', body, { ir }),
      (error) => error?.status === 400 && error?.details?.reason === 'unmatched_tool_result',
    )
  }
})

test('K1 & K3 control-char stripping, surgical CLI slash escaping, media-only fallback, and strict multi-turn prefix byte stability', () => {
  // 1. Control chars: C0, DEL, Unicode C1, and ANSI OSC/CSI/DCS stripped cleanly
  const noisy = 'A\x00\x07\x08\x0b\x0c\x1f\x7f\u0085\u009b31m\x1b]0;title\x07\x1bP1$r\x1b\\B\n\tC'
  assert.equal(stripIllegalControlChars(noisy), 'AB\n\tC')

  // 2. Surgical CLI /slash line escaping vs filesystem paths & code fences
  const slashSample = [
    '/help me debug',
    '  /compact now',
    'Check /mnt/x/vm2api/src/server.mjs and /etc/hosts',
    '// JS comment line',
    '```sh',
    '/clear',
    '```',
  ].join('\n')
  const escapedOnce = escapeLeadingCliSlashCommands(slashSample)
  assert.equal(escapedOnce.split('\n')[0], '\u200B/help me debug')
  assert.equal(escapedOnce.split('\n')[1], '  \u200B/compact now')
  assert.equal(escapedOnce.split('\n')[2], 'Check /mnt/x/vm2api/src/server.mjs and /etc/hosts')
  assert.equal(escapedOnce.split('\n')[3], '// JS comment line')
  assert.equal(escapedOnce.split('\n')[5], '/clear')
  assert.equal(
    escapeLeadingCliSlashCommands(escapedOnce),
    escapedOnce,
    'escapeLeadingCliSlashCommands must be idempotent',
  )

  // 3. Media-only user turn synthesizes '.' and preserves bit-for-bit prefix stability across appended turns
  const pngData = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII='
  const turn1Messages = [
    {
      role: 'user',
      content: [
        { type: 'image', source: { type: 'base64', media_type: 'image/png', data: pngData } },
        { type: 'text', text: '' },
      ],
    },
  ]
  const reqTurn1 = buildGeminiRequest(
    parseInboundToGemini('anthropic', { model: 'gemini-4-neon', messages: turn1Messages }),
    { target: 'antigravity', escapeSlashes: false },
  )
  assert.equal(
    reqTurn1.contents[0].parts.some((p) => p.text === '.'),
    true,
    'media-only user turn must synthesize minimal non-empty text',
  )

  const turn3Messages = [
    ...turn1Messages,
    { role: 'assistant', content: [{ type: 'text', text: 'I see a 1x1 pixel.' }] },
    { role: 'user', content: [{ type: 'text', text: 'Describe its color.' }] },
  ]
  const reqTurn3 = buildGeminiRequest(
    parseInboundToGemini('anthropic', { model: 'gemini-4-neon', messages: turn3Messages }),
    { target: 'antigravity', escapeSlashes: false },
  )
  assert.equal(
    JSON.stringify(reqTurn3.contents[0]),
    JSON.stringify(reqTurn1.contents[0]),
    'Turn 0 bytes must not drift when later turns are appended',
  )

  // Also verify Turn 0 with functionResponse-only does not drift when Turn 2 is appended
  const frTurn1 = buildGeminiRequest(
    {
      model: 'gemini-4-neon',
      system: '',
      tools: [],
      toolChoice: '',
      googleTools: [],
      generationConfig: {},
      extraGenConfig: {},
      messages: [
        {
          role: 'user',
          parts: [{ kind: 'tool_result', callId: 'c_resume', name: 'ping', text: 'pong', isError: false, images: [] }],
        },
      ],
    },
    { target: 'antigravity', escapeSlashes: false },
  )
  const frTurn3 = buildGeminiRequest(
    {
      model: 'gemini-4-neon',
      system: '',
      tools: [],
      toolChoice: '',
      googleTools: [],
      generationConfig: {},
      extraGenConfig: {},
      messages: [
        {
          role: 'user',
          parts: [{ kind: 'tool_result', callId: 'c_resume', name: 'ping', text: 'pong', isError: false, images: [] }],
        },
        { role: 'assistant', parts: [{ kind: 'text', text: 'Ack.', signature: '' }] },
        { role: 'user', parts: [{ kind: 'text', text: 'Next.', signature: '' }] },
      ],
    },
    { target: 'antigravity', escapeSlashes: false },
  )
  assert.equal(
    JSON.stringify(frTurn3.contents[0]),
    JSON.stringify(frTurn1.contents[0]),
    'functionResponse-only Turn 0 bytes must stay identical when subsequent turns are appended',
  )
})

test('IR inbound ID locking: id-less Gemini omits synthetic IDs on antigravity build, reserves exact IDs, and blocks explicit unknown ID hijack', () => {
  // 1. Gemini native id-less functionCall + id-less functionResponse: IR fallback for antigravity must NOT emit synthetic call_* IDs.
  const idlessIr = parseInboundToGemini('gemini', {
    model: 'gemini-4-neon',
    contents: [
      { role: 'user', parts: [{ text: 'check repo' }] },
      { role: 'model', parts: [{ functionCall: { name: 'read_file', args: { path: 'README.md' } } }] },
      { role: 'user', parts: [{ functionResponse: { name: 'read_file', response: { result: 'ok' } } }] },
    ],
  })
  assert.doesNotThrow(() => validateAntigravityTargetAdmission('gemini', {}, { ir: idlessIr }))
  const agIdless = buildGeminiRequest(idlessIr, { target: 'antigravity' })
  assert.equal(agIdless.contents[1].parts[0].functionCall.id, undefined)
  assert.equal(agIdless.contents[2].parts[0].functionResponse.id, undefined)
  // Direct Gemini API target still preserves internal paired IDs.
  const directGem = buildGeminiRequest(idlessIr, { target: 'gemini' })
  assert.ok(directGem.contents[1].parts[0].functionCall.id)
  assert.equal(directGem.contents[1].parts[0].functionCall.id, directGem.contents[2].parts[0].functionResponse.id)

  // 2. Reserved exact ID in the same user turn cannot be stolen by an earlier id-less same-name functionResponse.
  const reservedIr = parseInboundToGemini('gemini', {
    model: 'gemini-4-neon',
    contents: [
      { role: 'user', parts: [{ text: 'read two' }] },
      {
        role: 'model',
        parts: [
          { functionCall: { id: 'fc_lock_1', name: 'read_file', args: { path: '1.txt' } } },
          { functionCall: { id: 'fc_lock_2', name: 'read_file', args: { path: '2.txt' } } },
        ],
      },
      {
        role: 'user',
        parts: [
          { functionResponse: { name: 'read_file', response: { result: 'two' } } },
          { functionResponse: { id: 'fc_lock_1', name: 'read_file', response: { result: 'one' } } },
        ],
      },
    ],
  })
  assert.doesNotThrow(() => validateAntigravityTargetAdmission('gemini', {}, { ir: reservedIr }))
  const agReserved = buildGeminiRequest(reservedIr, { target: 'antigravity' })
  assert.equal(agReserved.contents[2].parts[0].functionResponse.id, 'fc_lock_2')
  assert.equal(agReserved.contents[2].parts[1].functionResponse.id, 'fc_lock_1')

  // 3. Explicit unknown Anthropic tool_use_id cannot hijack an unrelated preceding tool_use.
  const hijackedIr = parseInboundToGemini('anthropic', {
    model: 'gemini-4-neon',
    max_tokens: 128,
    messages: [
      { role: 'user', content: 'run' },
      { role: 'assistant', content: [{ type: 'tool_use', id: 'tu_real_1', name: 'bash', input: {} }] },
      { role: 'user', content: [{ type: 'tool_result', tool_use_id: 'tu_unknown_9', content: 'out' }] },
    ],
  })
  assert.equal(hijackedIr.messages[2].parts[0].callId, 'tu_unknown_9')
  assert.throws(
    () => validateAntigravityTargetAdmission('anthropic', {}, { ir: hijackedIr }),
    (err) => err?.status === 400 && err?.details?.reason === 'unmatched_tool_result',
  )
})

test('Responses replay opt-in never rewrites native Gemini history or agent_message roles', (t) => {
  const flag = 'KIN_GEMINI_MARKED_REASONING_REPLAY',
    prior = process.env[flag]
  t.after(() => {
    if (prior === undefined) delete process.env[flag]
    else process.env[flag] = prior
  })
  const body = {
    model: 'gemini-4-carbon',
    input: [
      { role: 'user', content: 'hi' },
      { type: 'agent_message', content: [{ type: 'input_text', text: 'sub-agent report: done' }] },
      { role: 'user', content: 'continue' },
    ],
  }
  const bytes = JSON.stringify(body)
  for (const mode of ['0', '1']) {
    process.env[flag] = mode
    const ir = parseInboundToGemini('openai-responses', body)
    assert.deepEqual(
      ir.messages.map((m) => m.role),
      ['user', 'user', 'user'],
    )
    assert.equal(JSON.stringify(body), bytes)
    const opts = { model: body.model, restoreContext: { includeEncryptedReasoning: true } }
    const stream = createGeminiProtocolStreamEncoder('openai-responses', opts)
    stream.push({ kind: 'start', model: body.model })
    const sse = stream.push({ kind: 'thinking_signature', signature: 'fixture' })
    const direct = renderGeminiProtocolResponse('openai-responses', { ...stream.result(), thinking: 'summary' }, opts)
    assert.match(sse, mode === '1' ? /rs_gemini_[a-f0-9]{20}/ : /rs_[a-f0-9]{20}/)
    assert.match(direct.output[0].id, mode === '1' ? /^rs_gemini_[a-f0-9]{24}$/ : /^rs_[a-f0-9]{24}$/)
  }
})

test('parseInboundToGemini accepts OpenAI Responses compaction items (opaque encrypted_content and readable summary/content)', () => {
  const ir = parseInboundToGemini('openai-responses', {
    model: 'gemini-4-carbon-high',
    input: [
      { type: 'compaction', encrypted_content: 'gAAAAAB_opaque_openai_compaction_blob' },
      { type: 'compaction', content: 'Compacted conversation summary string.' },
      { type: 'compaction', summary: [{ type: 'summary_text', text: 'Compacted summary array.' }] },
      { role: 'user', content: [{ type: 'input_text', text: 'Continue with the analysis.' }] },
    ],
  })
  const geminiBody = buildGeminiRequest(ir, { target: 'antigravity', upstreamModel: 'gemini-4-carbon-high' })
  const allText = geminiBody.contents
    .flatMap((c) => c.parts || [])
    .map((part) => part.text || '')
    .join('\n')
  assert.match(allText, /Compacted conversation summary string\./)
  assert.match(allText, /Compacted summary array\./)
  assert.match(allText, /Continue with the analysis\./)
  assert.doesNotMatch(allText, /gAAAAAB_opaque_openai_compaction_blob/)
})

test('parseInboundToGemini normalizes ultra reasoning effort to xhigh across inbound dialects', () => {
  const responsesIr = parseInboundToGemini('openai-responses', {
    model: 'gemini-4-neon',
    reasoning: { effort: 'ultra' },
    input: [{ role: 'user', content: [{ type: 'input_text', text: 'Solve this.' }] }],
  })
  assert.equal(responsesIr.thinking?.enabled, true)
  assert.equal(responsesIr.thinking?.effort, 'xhigh')

  const chatIr = parseInboundToGemini('openai-chat', {
    model: 'gemini-4-neon',
    reasoning_effort: 'ultra',
    messages: [{ role: 'user', content: 'Solve this.' }],
  })
  assert.equal(chatIr.thinking?.enabled, true)
  assert.equal(chatIr.thinking?.effort, 'xhigh')

  const anthropicIr = parseInboundToGemini('anthropic', {
    model: 'gemini-4-neon',
    output_config: { effort: 'ultra' },
    messages: [{ role: 'user', content: 'Solve this.' }],
  })
  assert.equal(anthropicIr.thinking?.enabled, true)
  assert.equal(anthropicIr.thinking?.effort, 'xhigh')

  const parenIr = parseInboundToGemini('openai-responses', {
    model: 'gemini-4-neon(ultra)',
    input: 'Solve this.',
  })
  assert.equal(parenIr.model, 'gemini-4-neon')
  assert.equal(parenIr.thinking?.effort, 'xhigh')
})

test('#3820: Antigravity admits multi-megabyte inline images and rejects malformed base64', () => {
  const admit = (data) =>
    validateAntigravityTargetAdmission('gemini', {
      model: 'gemini-4-neon',
      contents: [{ role: 'user', parts: [{ inlineData: { mimeType: 'image/png', data } }] }],
    })
  const large = 'AAAA'.repeat(1_126_960)
  assert.doesNotThrow(() => admit(large))
  for (const invalid of [`${large}===`, 'A=AA', 'AB=', 'abcde', '+-/_', 'abcd!xyz']) {
    assert.throws(
      () => admit(invalid),
      (err) => err.status === 400 && err.code === 'gemini_invalid_request' && err.details?.reason === 'invalid_media',
    )
  }
})

test('IMG-3 & IMG-5: MIME aliasing, uppercase DATA URLs, URL-safe/unpadded base64, assistant turn admission, and single-object Anthropic tool_result media', async () => {
  const { normalizeAcpMime } = await import('../../src/lib/gemini/agy-acp-spec.mjs')
  const { ANTIGRAVITY_INLINE_IMAGE_MIMES, canonicalizeInlineBase64, normalizeGeminiMediaMime } = await import(
    '../../src/lib/protocol/gemini-model-policy.mjs'
  )

  assert.deepEqual([...ANTIGRAVITY_INLINE_IMAGE_MIMES], ['image/png', 'image/jpeg', 'image/webp', 'image/gif'])
  assert.equal(normalizeAcpMime(' IMAGE/JPG ; charset=binary '), 'image/jpeg')
  assert.equal(normalizeGeminiMediaMime(' Image/Jpg; name=a.jpg '), 'image/jpeg')

  // Bytes 0xfb 0xff 0xfe -> std '+//+' ; url-safe '-__-' ; unpadded 2 bytes 0xfb 0xff -> '+/8=' vs '-_8'
  assert.equal(canonicalizeInlineBase64('-_8'), '+/8=')
  assert.equal(canonicalizeInlineBase64(' -__-\n'), '+//+')
  assert.equal(canonicalizeInlineBase64('+-/_'), null) // mixed alphabet rejected
  assert.equal(canonicalizeInlineBase64('abcde'), null) // len % 4 === 1 rejected

  const dataUrl = '  DATA:IMAGE/JPG; charset=binary; BASE64, -_8  '
  const anthIr = parseInboundToGemini('anthropic', {
    model: 'gemini-4-neon',
    messages: [{ role: 'user', content: [{ type: 'image', source: { type: 'url', url: dataUrl } }] }],
  })
  assert.equal(anthIr.messages[0].parts[0].mediaType, 'image/jpeg')
  assert.equal(anthIr.messages[0].parts[0].data, '+/8=')
  assert.doesNotThrow(() => validateAntigravityTargetAdmission('anthropic', null, { ir: anthIr }))

  const built = buildGeminiRequest(anthIr, { target: 'antigravity', model: 'gemini-4-neon' })
  assert.deepEqual(built.contents[0].parts[0], { inlineData: { mimeType: 'image/jpeg', data: '+/8=' } })

  // Historical assistant turn external URL / unsupported media MUST be rejected by admission
  assert.throws(
    () =>
      validateAntigravityTargetAdmission('openai-chat', {
        model: 'gemini-4-neon',
        messages: [
          { role: 'user', content: 'hi' },
          { role: 'assistant', content: [{ type: 'image_url', image_url: { url: 'https://example.com/x.png' } }] },
          { role: 'user', content: 'next' },
        ],
      }),
    (err) => err.status === 400 && err.details?.reason === 'unsupported_media_type',
  )

  // Anthropic tool_result single-object image & flat MCP image preserved in IR images[]
  const trIr = parseInboundToGemini('anthropic', {
    model: 'gemini-4-neon',
    messages: [
      { role: 'user', content: 'snap' },
      {
        role: 'assistant',
        content: [
          { type: 'tool_use', id: 'tu_1', name: 'snap', input: {} },
          { type: 'tool_use', id: 'tu_2', name: 'snap', input: {} },
        ],
      },
      {
        role: 'user',
        content: [
          {
            type: 'tool_result',
            tool_use_id: 'tu_1',
            content: { type: 'image', source: { type: 'url', url: dataUrl } },
          },
          {
            type: 'tool_result',
            tool_use_id: 'tu_2',
            content: [{ type: 'image', mimeType: 'image/jpg; q=1', data: '-_8' }],
          },
        ],
      },
    ],
  })
  const trParts = trIr.messages[2].parts
  assert.equal(trParts[0].images.length, 1)
  assert.equal(trParts[0].images[0].mediaType, 'image/jpeg')
  assert.equal(trParts[0].images[0].data, '+/8=')
  assert.equal(trParts[1].images.length, 1)
  assert.equal(trParts[1].images[0].mediaType, 'image/jpeg')
  assert.equal(trParts[1].images[0].data, '+/8=')
})

test('Responses replay only carries Gemini-compatible reasoning encrypted_content into thoughtSignature', () => {
  const nativeSig = Buffer.from('synthetic gemini thought signature').toString('base64')
  // OpenAI reasoning ciphertext is a Fernet token: 0x80 version byte plus a big-endian timestamp, so `gAAAAA...`.
  const fernetToken = `gAAAAABo${Buffer.from('synthetic fernet-style reasoning token fixture').toString('base64url')}`
  const thinkingEnvelope = `anthropic-thinking-v1:${Buffer.from(
    JSON.stringify({ type: 'thinking', thinking: 'Earlier thought.', signature: 'fixture' }),
  )
    .toString('base64')
    .replace(/=+$/, '')}`
  const replay = (encryptedContent, tail) =>
    parseInboundToGemini('openai-responses', {
      model: 'gemini-4-carbon',
      include: ['reasoning.encrypted_content'],
      input: [
        { role: 'user', content: 'List the files.' },
        { type: 'reasoning', encrypted_content: encryptedContent, summary: [] },
        ...tail,
        { role: 'user', content: 'Continue.' },
      ],
    })
  const toolTail = [
    { type: 'function_call', call_id: 'call_list_1', name: 'shell', arguments: '{"cmd":"ls"}' },
    { type: 'function_call_output', call_id: 'call_list_1', output: 'README.md' },
  ]
  const compactionTail = [{ type: 'compaction', content: 'Earlier work was summarized.' }]
  const build = (ir) => [
    buildGeminiRequest(ir, { target: 'gemini' }),
    buildGeminiRequest(ir, { target: 'antigravity' }),
  ]
  const partWhere = (body, pick) => body.contents.flatMap((c) => c.parts).find(pick)
  const isCall = (p) => p.functionCall
  const isSummary = (p) => p.text === 'Earlier work was summarized.'

  for (const foreign of [fernetToken, thinkingEnvelope]) {
    const toolIr = replay(foreign, toolTail)
    assert.equal(toolIr.messages.flatMap((m) => m.parts).find((p) => p.kind === 'tool_call')?.signature, '')
    const [direct, agy] = build(toolIr)
    assert.equal(partWhere(direct, isCall).thoughtSignature, SKIP_THOUGHT_SIGNATURE)
    assert.equal(Object.hasOwn(partWhere(agy, isCall), 'thoughtSignature'), false)
    for (const body of [...build(toolIr), ...build(replay(foreign, compactionTail))]) {
      assert.equal(JSON.stringify(body).includes(foreign), false)
    }
    for (const body of build(replay(foreign, compactionTail))) {
      assert.equal(Object.hasOwn(partWhere(body, isSummary), 'thoughtSignature'), false)
    }
  }
  // A foreign reasoning item after a Gemini one clears the earlier signature: the call that follows is foreign.
  const foreignAfterNative = [{ type: 'reasoning', encrypted_content: fernetToken, summary: [] }, ...toolTail]
  const [mixedDirect, mixedAgy] = build(replay(nativeSig, foreignAfterNative))
  assert.equal(partWhere(mixedDirect, isCall).thoughtSignature, SKIP_THOUGHT_SIGNATURE)
  assert.equal(Object.hasOwn(partWhere(mixedAgy, isCall), 'thoughtSignature'), false)

  // Empty or absent ciphertext does not replace a pending native signature.
  for (const encrypted of ['', undefined]) {
    for (const tail of [toolTail, compactionTail]) {
      const emptyAfterNative = [{ type: 'reasoning', encrypted_content: encrypted, summary: [] }, ...tail]
      for (const body of build(replay(nativeSig, emptyAfterNative))) {
        assert.equal(partWhere(body, tail === toolTail ? isCall : isSummary).thoughtSignature, nativeSig)
      }
    }
  }

  for (const sig of [nativeSig, 'sig_enc_123']) {
    for (const body of build(replay(sig, toolTail))) assert.equal(partWhere(body, isCall).thoughtSignature, sig)
    for (const body of build(replay(sig, compactionTail)))
      assert.equal(partWhere(body, isSummary).thoughtSignature, sig)
  }
})

test('Responses replay skips encrypted_content message parts instead of rejecting the request', () => {
  const fernetToken = `gAAAAABo${Buffer.from('synthetic fernet-style message part fixture').toString('base64url')}`
  const ir = parseInboundToGemini('openai-responses', {
    model: 'gemini-4-carbon',
    input: [
      { role: 'user', content: 'Summarize the plan.' },
      {
        type: 'message',
        role: 'assistant',
        content: [
          { type: 'encrypted_content', encrypted_content: fernetToken },
          { type: 'output_text', text: 'Here is the plan.' },
        ],
      },
      // A message that carries nothing but ciphertext is dropped rather than sent with no parts.
      { type: 'message', role: 'assistant', content: [{ type: 'encrypted_content', encrypted_content: fernetToken }] },
      { role: 'user', content: 'Continue.' },
    ],
  })
  const assistant = ir.messages.filter((m) => m.role === 'assistant')
  assert.equal(assistant.length, 1)
  assert.deepEqual(
    assistant[0].parts.map((p) => [p.kind, p.text]),
    [['text', 'Here is the plan.']],
  )
  for (const target of ['gemini', 'antigravity']) {
    const body = buildGeminiRequest(ir, { target })
    assert.equal(JSON.stringify(body).includes(fernetToken), false)
    assert.equal(
      body.contents.every((c) => c.parts.length > 0),
      true,
    )
  }
})

test('Gemini routes preserve overloaded_error type when internal 503s rewrite to 429 across non-Gemini wire protocols', async () => {
  assert.equal(
    formatGeminiProtocolError('anthropic', 429, 'gemini_host_unavailable', '负载过高稍后重试', null, 'overloaded_error')
      .error.type,
    'overloaded_error',
  )
  assert.equal(
    formatGeminiProtocolError('openai-chat', 429, 'scheduler_unavailable', '负载过高稍后重试', null, 'overloaded_error')
      .error.type,
    'overloaded_error',
  )
  assert.equal(
    formatGeminiProtocolError('gemini', 429, 'gemini_host_unavailable', '负载过高稍后重试', null, 'overloaded_error')
      .error.status,
    'RESOURCE_EXHAUSTED',
  )
  assert.match(
    formatGeminiProtocolStreamError(
      'anthropic',
      429,
      'scheduler_unavailable',
      '负载过高稍后重试',
      null,
      'overloaded_error',
    ),
    /"type":"overloaded_error"/,
  )

  let nextErr = Object.assign(new Error('ENOENT /run/private-gemini.sock'), {
    code: 'gemini_host_socket_missing',
    status: 503,
  })
  const handler = createGeminiPublicHandler({
    json: (res, status, body) => {
      res.statusCode = status
      res.body = body
      return res
    },
    readBody: async (r) => r.body || {},
    scheduler: {
      catalog: async () => ({ models: ['gemini-4-neon'], environments: [] }),
      complete: async () => {
        throw nextErr
      },
      stream: async () => {
        throw nextErr
      },
    },
  })
  const call = async (url, body) => {
    const headers = {}
    const res = new EventEmitter()
    res.statusCode = 200
    res.body = null
    res.headers = headers
    res.setHeader = (k, v) => {
      headers[k.toLowerCase()] = v
    }
    res.getHeader = (k) => headers[k.toLowerCase()]
    const req = new EventEmitter()
    req.method = 'POST'
    req.url = url
    req.headers = { 'content-type': 'application/json' }
    req.body = body
    req.apiKeyKind = 'managed'
    req.apiKeyRecord = { group_type: 'gemini' }
    await handler(req, res)
    return res
  }

  const rChat = await call('/v1/chat/completions', {
    model: 'gemini-4-neon',
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(rChat.statusCode, 429)
  assert.equal(rChat.body.error.type, 'overloaded_error')
  assert.equal(rChat.body.error.code, 'gemini_host_unavailable')

  const rAnt = await call('/v1/messages', {
    model: 'gemini-4-neon',
    max_tokens: 32,
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(rAnt.statusCode, 429)
  assert.equal(rAnt.body.type, 'error')
  assert.equal(rAnt.body.error.type, 'overloaded_error')
  assert.equal(rAnt.body.error.code, 'gemini_host_unavailable')

  const rResp = await call('/v1/responses', { model: 'gemini-4-neon', input: 'hi' })
  assert.equal(rResp.statusCode, 429)
  assert.equal(rResp.body.error.type, 'overloaded_error')

  // Genuine 429 rate-limit error stays `rate_limit_error`.
  nextErr = Object.assign(new Error('API key rate limit exceeded'), {
    code: 'api_key_rate_limit',
    status: 429,
  })
  const rRate = await call('/v1/messages', {
    model: 'gemini-4-neon',
    max_tokens: 32,
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.equal(rRate.statusCode, 429)
  assert.equal(rRate.body.error.type, 'rate_limit_error')
})

test('a history functionCall without a name is repaired from its functionResponse or dropped, not a 400', () => {
  const parse = (contents) =>
    parseInboundToGemini('gemini', { contents }, { routeModel: 'gemini-4-hydrogen', routeStream: false })
  const toolCalls = (ir) => ir.messages.flatMap((m) => m.parts).filter((p) => p.kind === 'tool_call')

  // Repaired: the answer with the same id carries the name.
  const repaired = parse([
    { role: 'user', parts: [{ text: 'read it' }] },
    { role: 'model', parts: [{ functionCall: { id: 'call_1', args: { file_path: 'a.txt' } } }] },
    { role: 'user', parts: [{ functionResponse: { id: 'call_1', name: 'read_file', response: { output: 'x' } } }] },
    { role: 'user', parts: [{ text: 'go on' }] },
  ])
  assert.deepEqual(
    toolCalls(repaired).map((p) => [p.id, p.name]),
    [['call_1', 'read_file']],
  )
  const out = buildGeminiRequest(repaired, { target: 'gemini' })
  const calls = out.contents.flatMap((c) => c.parts || []).filter((p) => p.functionCall)
  assert.equal(calls.length, 1)
  assert.equal(calls[0].functionCall.name, 'read_file')

  // Dropped: a call nobody answered (a cut-off stream the client kept); the rest of the history stays.
  const dropped = parse([
    { role: 'user', parts: [{ text: 'list it' }] },
    {
      role: 'model',
      parts: [{ text: 'looking' }, { functionCall: { args: { dir_path: '.' } } }],
    },
    { role: 'user', parts: [{ text: 'go on' }] },
  ])
  assert.deepEqual(toolCalls(dropped), [])
  assert.ok(dropped.messages.some((m) => m.role === 'assistant' && m.parts.some((p) => p.kind === 'text')))

  // A model turn that held only the nameless call disappears instead of leaving an empty turn.
  const emptied = parse([
    { role: 'user', parts: [{ text: 'list it' }] },
    { role: 'model', parts: [{ functionCall: { args: { dir_path: '.' } } }] },
    { role: 'user', parts: [{ text: 'go on' }] },
  ])
  assert.ok(emptied.messages.every((m) => m.parts.length > 0))
  assert.equal(toolCalls(emptied).length, 0)
})

test('a nameless history functionCall is repaired from a padded id, and malformed contents still fail as a 400', () => {
  const parse = (contents) =>
    parseInboundToGemini('gemini', { contents }, { routeModel: 'gemini-4-hydrogen', routeStream: false })
  const toolCalls = (ir) => ir.messages.flatMap((m) => m.parts).filter((p) => p.kind === 'tool_call')

  // The call and its answer may carry the same id with different surrounding whitespace.
  const padded = parse([
    { role: 'user', parts: [{ text: 'read it' }] },
    { role: 'model', parts: [{ functionCall: { id: ' call_7 ', args: { file_path: 'a.txt' } } }] },
    { role: 'user', parts: [{ functionResponse: { id: 'call_7  ', name: 'read_file', response: { output: 'x' } } }] },
    { role: 'user', parts: [{ text: 'go on' }] },
  ])
  assert.deepEqual(
    toolCalls(padded).map((p) => [p.id, p.name]),
    [['call_7', 'read_file']],
  )

  // The id lookup pass must not turn a malformed contents entry into a TypeError (no status); the later loop owns the 400.
  for (const contents of [[null], [{ role: 'user' }], [{ role: 'user', parts: [{ text: 'ok' }] }, 'text']]) {
    assert.throws(
      () => parse(contents),
      (error) => error.status === 400 && /parts array/.test(error.message),
      JSON.stringify(contents),
    )
  }
})

test('Google Gemini missing or invalid thinking params fall back to semantic auto across all 4 inbound protocols while preserving disable and clamping', () => {
  // 1. Missing thinking params across all 4 protocols default to semantic auto even when buildThinkingConfig omits defaultEffort
  const bareCases = [
    [
      'gemini',
      { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      { routeModel: 'gemini-4-neon', routeStream: false },
    ],
    ['openai-chat', { model: 'gemini-3-pro', messages: [{ role: 'user', content: 'hi' }] }, {}],
    ['openai-responses', { model: 'gemini-4-carbon', input: 'hi' }, {}],
    ['anthropic', { model: 'gemini-3.8-flash', max_tokens: 128, messages: [{ role: 'user', content: 'hi' }] }, {}],
  ]
  for (const [proto, body, opts] of bareCases) {
    const ir = parseInboundToGemini(proto, body, opts)
    assert.deepEqual(
      buildThinkingConfig(ir, ir.model),
      { includeThoughts: true, thinkingLevel: 'medium' },
      `[${proto}] bare Google model should default to semantic auto (medium)`,
    )
  }

  // 2. Invalid thinking params across all 4 protocols + invalid parenthesized model effort fallback to semantic auto (never 400 or drop)
  const invalidCases = [
    [
      'gemini-invalid-level',
      'gemini',
      {
        contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
        generationConfig: { thinkingConfig: { thinkingLevel: 'turbo' } },
      },
      { routeModel: 'gemini-4-neon', routeStream: false },
    ],
    [
      'gemini-non-object-tc',
      'gemini',
      {
        contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
        generation_config: { thinking_config: 'not-an-object' },
      },
      { routeModel: 'gemini-3-pro', routeStream: false },
    ],
    [
      'gemini-invalid-budget',
      'gemini',
      {
        contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
        generationConfig: { thinkingConfig: { thinkingBudget: -99 } },
      },
      { routeModel: 'gemini-3-pro', routeStream: false },
    ],
    [
      'gemini-empty-tc',
      'gemini',
      {
        contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
        generationConfig: { thinkingConfig: {} },
      },
      { routeModel: 'gemini-4-neon', routeStream: false },
    ],
    [
      'openai-chat-invalid-effort-and-paren',
      'openai-chat',
      { model: 'gemini-4-neon(bogus)', reasoning_effort: 'turbo', messages: [{ role: 'user', content: 'hi' }] },
      {},
    ],
    [
      'openai-chat-non-string-effort',
      'openai-chat',
      { model: 'gemini-3-pro', reasoning_effort: 123, messages: [{ role: 'user', content: 'hi' }] },
      {},
    ],
    [
      'openai-chat-invalid-thinking-type',
      'openai-chat',
      { model: 'gemini-3-pro', thinking: { type: 'unknown_mode' }, messages: [{ role: 'user', content: 'hi' }] },
      {},
    ],
    [
      'openai-responses-invalid-effort',
      'openai-responses',
      { model: 'gemini-4-carbon', reasoning: { effort: 'not_a_tier' }, input: 'hi' },
      {},
    ],
    [
      'anthropic-invalid-effort-and-thinking',
      'anthropic',
      {
        model: 'gemini-4-argon',
        max_tokens: 128,
        thinking: { type: 'bogus' },
        output_config: { effort: 'bogus' },
        messages: [{ role: 'user', content: 'hi' }],
      },
      {},
    ],
  ]
  for (const [label, proto, body, opts] of invalidCases) {
    const ir = parseInboundToGemini(proto, body, opts)
    assert.equal(ir.model.includes('('), false, `[${label}] invalid paren must be stripped from model`)
    const out = buildGeminiRequest(ir, { target: 'gemini' })
    assert.deepEqual(
      out.generationConfig?.thinkingConfig,
      { includeThoughts: true, thinkingLevel: 'medium' },
      `[${label}] invalid thinking param must fall back to semantic auto (medium)`,
    )
    assert.equal(
      out.generationConfig?.thinking_config,
      undefined,
      `[${label}] snake_case thinking_config must not leak`,
    )
  }

  // Gemini 2.5 invalid thinking param falls back to 8192 (medium budget)
  const invalid25 = parseInboundToGemini(
    'gemini',
    {
      contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
      generationConfig: { thinkingConfig: { thinkingBudget: 'bad' } },
    },
    { routeModel: 'gemini-2.5-pro(invalid)', routeStream: false },
  )
  assert.equal(invalid25.model, 'gemini-2.5-pro')
  assert.deepEqual(buildGeminiRequest(invalid25, { target: 'gemini' }).generationConfig?.thinkingConfig, {
    includeThoughts: true,
    thinkingBudget: 8192,
  })

  // 3. Explicit disable and valid out-of-range clamping remain intact
  const offIr = parseInboundToGemini(
    'gemini',
    {
      contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
      generationConfig: { thinkingConfig: { thinkingLevel: 'off' } },
    },
    { routeModel: 'gemini-4-neon', routeStream: false },
  )
  assert.deepEqual(buildThinkingConfig(offIr, 'gemini-4-neon'), {
    thinkingLevel: 'low',
    includeThoughts: false,
  })
  const clampedIr = parseInboundToGemini('openai-chat', {
    model: 'gemini-4-carbon',
    reasoning_effort: 'xhigh',
    messages: [{ role: 'user', content: 'hi' }],
  })
  assert.deepEqual(buildThinkingConfig(clampedIr, 'gemini-4-carbon'), {
    includeThoughts: true,
    thinkingLevel: 'high',
  })
})
