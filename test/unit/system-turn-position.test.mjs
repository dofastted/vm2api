import assert from 'node:assert/strict'
import test from 'node:test'
import { isLegalCrag321Request, rectifyCrag321Request } from '../../src/lib/protocol/crag-321-rectifier.mjs'
import { deferSystemTurnsFollowedByUser, normalizeAnthropicMessages } from '../../src/lib/protocol/sanitize.mjs'
import { classifyUpstreamResult, repairAnthropicRequest } from '../../src/lib/pool/upstream-error-policy.mjs'

const roles = (messages) => messages.map((message) => message.role)
const textBlock = (text) => [{ type: 'text', text }]

test('OpenAI-style user | developer | user defers the developer turn to the end', () => {
  const body = {
    model: 'claude-opus-5-5',
    messages: [
      { role: 'user', content: textBlock('hi.') },
      { role: 'developer', content: textBlock('agent rules') },
      { role: 'user', content: 'task' },
      { role: 'user', content: textBlock('more') },
    ],
  }
  const out = normalizeAnthropicMessages(structuredClone(body))
  assert.deepEqual(roles(out.messages), ['user', 'system'])
  assert.deepEqual(out.messages[1].content, textBlock('agent rules'))
  assert.equal(out.system, undefined)
})

test('a system turn followed by a user moves to just before the next assistant', () => {
  const messages = [
    { role: 'user', content: 'a' },
    { role: 'assistant', content: 'b' },
    { role: 'user', content: 'c' },
    { role: 'system', content: 'rule' },
    { role: 'user', content: 'd' },
    { role: 'assistant', content: 'e' },
    { role: 'user', content: 'f' },
  ]
  const out = deferSystemTurnsFollowedByUser(messages)
  assert.deepEqual(roles(out), ['user', 'assistant', 'user', 'user', 'system', 'assistant', 'user'])
  assert.equal(out[4].content, 'rule')
})

test('legal placements are returned by reference', () => {
  const legal = [
    { role: 'user', content: 'a' },
    { role: 'system', content: 'rule' },
    { role: 'system', content: [], output_config: { effort: 'high' } },
    { role: 'assistant', content: 'b' },
    { role: 'user', content: 'c' },
    { role: 'system', content: 'tail' },
  ]
  assert.equal(deferSystemTurnsFollowedByUser(legal), legal)
  const serverTool = [
    { role: 'user', content: 'a' },
    {
      role: 'assistant',
      content: [
        { type: 'server_tool_use', id: 'srv_1', name: 'web_search', input: { query: 'x' } },
        { type: 'web_search_tool_result', tool_use_id: 'srv_1', content: [] },
      ],
    },
    { role: 'system', content: textBlock('post-server-tool reminder') },
    { role: 'user', content: 'continue' },
  ]
  assert.equal(deferSystemTurnsFollowedByUser(serverTool), serverTool)
})

test('CRAG rectifier defers a user-anchored system turn that precedes another user', () => {
  const body = {
    model: 'claude-opus-5-5',
    max_tokens: 64,
    messages: [
      { role: 'user', content: textBlock('hi.') },
      { role: 'system', content: textBlock('agent rules') },
      { role: 'user', content: textBlock('task') },
    ],
  }
  assert.equal(isLegalCrag321Request(body), false)
  const out = rectifyCrag321Request(structuredClone(body))
  assert.equal(out.messages.at(-1).role, 'system')
  assert.deepEqual(out.messages.at(-1).content, textBlock('agent rules'))
  assert.ok(out.messages.slice(0, -1).every((message) => message.role === 'user'))
  assert.equal(isLegalCrag321Request(out), true)
})

test('CRAG strict passthrough keeps the caller order for upstream to judge', () => {
  const body = {
    model: 'claude-opus-5-5',
    max_tokens: 64,
    messages: [
      { role: 'user', content: textBlock('hi.') },
      { role: 'system', content: textBlock('agent rules') },
      { role: 'user', content: textBlock('task') },
    ],
  }
  assert.equal(rectifyCrag321Request(body, { strictPassthrough: true }), body)
})

test('the upstream position 400 repairs by lifting system turns instead of schema repair', () => {
  const message =
    "messages.1: role 'system' must precede an 'assistant' message or end the array; the directive-only form (content: [] with output_config) is allowed anywhere"
  const policy = classifyUpstreamResult(
    { status: 400, body: { error: { type: 'invalid_request_error', message } } },
    { model: 'claude-opus-5-5' },
  )
  assert.equal(policy.action, 'repair-and-retry')
  assert.equal(policy.reason, 'system_position_repairable')
  const repaired = repairAnthropicRequest(
    {
      model: 'claude-opus-5-5',
      messages: [
        { role: 'user', content: 'hi.' },
        { role: 'system', content: 'agent rules' },
        { role: 'user', content: 'task' },
      ],
    },
    policy,
  )
  assert.ok(repaired.messages.every((m) => m.role !== 'system'))
  assert.deepEqual(repaired.system, [{ type: 'text', text: 'agent rules' }])
})
