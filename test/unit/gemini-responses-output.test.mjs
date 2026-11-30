import assert from 'node:assert/strict'
import test from 'node:test'
import { createResponsesOutputCollector } from '../../src/lib/gemini/responses-output.mjs'

test('terminal snapshot retains finished reasoning and in-flight text and tools in output order', () => {
  const output = createResponsesOutputCollector()
  output.record({ id: 'reason', type: 'reasoning', summary: [{ type: 'summary_text', text: 'plan' }] }, 0, true)
  output.record(
    { id: 'tool', type: 'function_call', call_id: 'call_1', name: 'read', namespace: 'files', arguments: '' },
    2,
  )
  output.record({ id: 'message', type: 'message', role: 'assistant', content: [] }, 1)
  output.text({ output_index: 1, item_id: 'message', content_index: 0 }, 'answer')
  output.arguments({ output_index: 2, item_id: 'tool' }, 'arguments', '{"path":')
  const tool = output.arguments({ output_index: 2, item_id: 'tool' }, 'arguments', '"a"}')
  assert.equal(tool.arguments, '{"path":"a"}')
  const result = output.result()
  assert.deepEqual(
    result.map((item) => item.id),
    ['reason', 'message', 'tool'],
  )
  assert.equal(result[1].content[0].text, 'answer')
  assert.equal(result[2].namespace, 'files')
  assert.equal(result[2].call_id, 'call_1')
  assert.equal(result[0].summary[0].text, 'plan')
})

test('text done and item done replace accumulated text without duplicating completed items', () => {
  const output = createResponsesOutputCollector()
  output.record({ id: 'm', type: 'message', content: [] }, 0)
  output.text({ output_index: 0 }, 'hel')
  output.text({ output_index: 0 }, 'lo')
  output.text({ item_id: 'm' }, 'hello', true)
  output.text({ item_id: 'm' }, 'ignored late delta')
  const completed = {
    id: 'm',
    type: 'message',
    status: 'completed',
    content: [
      { type: 'output_text', text: 'hello', annotations: [{ type: 'url_citation', url: 'https://example.test' }] },
    ],
  }
  output.record(completed, 0, true)
  output.record(completed, 0, true)
  output.record({ id: 'm', type: 'message', content: [] }, 0)
  assert.deepEqual(output.result(), [completed])
})

test('text before added keeps its stable message id and clipped content', () => {
  const output = createResponsesOutputCollector()
  assert.equal(output.text({ output_index: 3 }, 'unidentified'), false)
  assert.equal(output.text({ item_id: 'm', content_index: 0 }, 'clip'), true)
  output.record({ id: 'm', type: 'message', role: 'assistant', status: 'in_progress', content: [] }, 3)
  output.text({ output_index: 3 }, 'clip', true)
  output.record({ id: 'm', type: 'message', content: [{ type: 'output_text', text: 'clip' }] }, 3, true)
  assert.equal(output.result()[0].id, 'm')
  assert.equal(output.result()[0].content[0].text, 'clip')
})

test('multiple content parts remain separate and done overwrites only its own part', () => {
  const output = createResponsesOutputCollector()
  output.record({ id: 'm', type: 'message', content: [] }, 0)
  output.text({ item_id: 'm', content_index: 0 }, 'first')
  output.text({ item_id: 'm', content_index: 1 }, 'second')
  output.text({ item_id: 'm', content_index: 1 }, 'second final', true)
  assert.deepEqual(
    output.result()[0].content.map((part) => part.text),
    ['first', 'second final'],
  )
})

test('tool argument done overwrites partial data, custom input stays distinct, late deltas do not duplicate', () => {
  const output = createResponsesOutputCollector()
  output.record({ id: 'f', type: 'function_call', call_id: 'call_f', name: 'read', arguments: '' }, 0)
  output.arguments({ item_id: 'f' }, 'arguments', '{')
  output.arguments({ item_id: 'f' }, 'arguments', '{"a":1}', true)
  output.arguments({ item_id: 'f' }, 'arguments', '}')
  output.record({ id: 'c', type: 'custom_tool_call', call_id: 'call_c', name: 'script', input: '' }, 1)
  output.arguments({ output_index: 1 }, 'input', 'print(')
  const custom = output.arguments({ item_id: 'c' }, 'input', 'print(1)', true)
  assert.equal(custom.input, 'print(1)')
  assert.equal(output.result()[0].arguments, '{"a":1}')
  assert.equal(output.arguments({ item_id: 'missing' }, 'arguments', '{}'), null)
})

test('collector rejects conflicting indexes, ids, item kinds and call identities', () => {
  for (const mutation of [
    (output) => output.record({ id: 'different', type: 'function_call' }, 0),
    (output) => output.record({ id: 'same', type: 'function_call' }, 1),
    (output) => output.record({ id: 'same', type: 'message' }, 0),
    (output) => output.record({ id: 'same', type: 'function_call', call_id: 'other' }, 0),
    (output) => output.text({ output_index: 0 }, 'not tool arguments'),
    (output) => output.arguments({ output_index: 0 }, 'input', 'wrong kind'),
  ]) {
    const output = createResponsesOutputCollector()
    output.record({ id: 'same', type: 'function_call', call_id: 'call_1' }, 0)
    assert.throws(() => mutation(output))
  }
  const output = createResponsesOutputCollector()
  assert.throws(() => output.record({ id: 'a' }, -1))
  assert.equal(output.record({ type: 'message' }), false)
})

test('input snapshots, returned updates and returned results cannot mutate collector state', () => {
  const output = createResponsesOutputCollector()
  const original = { id: 'm', type: 'message', content: [{ type: 'output_text', text: 'safe' }] }
  const recorded = output.record(original, 0)
  original.content[0].text = 'outside'
  recorded.content[0].text = 'outside'
  output.result()[0].content[0].text = 'outside'
  assert.equal(output.result()[0].content[0].text, 'safe')
})

test('one call_id cannot create duplicate tool items under different output identities', () => {
  const output = createResponsesOutputCollector()
  output.record(
    { id: 'f1', type: 'function_call', call_id: 'shared', name: 'read', namespace: 'files', arguments: '{}' },
    0,
  )
  assert.throws(() => output.record({ id: 'f2', type: 'function_call', call_id: 'shared', name: 'read' }, 1))
  assert.throws(() => output.record({ id: 'f1', type: 'function_call', call_id: 'shared', name: 'write' }, 0))
  assert.throws(() => output.record({ id: 'f1', type: 'function_call', call_id: 'shared', namespace: 'other' }, 0))
  output.record({ id: 'f1', type: 'function_call', arguments: '{"path":"a"}' }, 0, true)
  assert.equal(output.result()[0].namespace, 'files')
  assert.equal(output.result()[0].call_id, 'shared')
})
