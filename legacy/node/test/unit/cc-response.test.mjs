import assert from 'node:assert/strict'
import test from 'node:test'
import { captureCcIdentity } from '../../src/lib/identity/cc-response.mjs'

const slot = { device_id: 'slot', account_uuid: 'account', session_id: 'internal' }
const event = { type: 'message_start', message: { id: 'internal', metadata: { user_id: JSON.stringify(slot) } } }
const data = `data: ${JSON.stringify(event)}`
const read = (caller) => JSON.parse(JSON.parse(caller.line(data).slice(5)).message.metadata.user_id)

test('CC uses this turn, not another request with the same session or reused slot', () => {
  const body = { metadata: { user_id: { deviceId: 'a', sessionId: 'same', accountUuid: '' } } }
  const first = captureCcIdentity(body, { 'x-claude-code-session-id': 'parent' })
  body.metadata.user_id.deviceId = 'b'
  const next = captureCcIdentity(body, {})
  assert.deepEqual(read(next), { session_id: 'same', device_id: 'b', account_uuid: '' })
  assert.deepEqual(read(first), { session_id: 'same', device_id: 'a', account_uuid: '' })
  const received = {}
  first.responseHeaders(
    {
      setHeader: (k, v) => {
        received[k] = v
      },
    },
    { 'X-Claude-Code-Session-Id': 'internal', 'x-kin-provider-result': 'private' },
  )
  assert.deepEqual(received, { 'x-claude-code-session-id': 'parent' })
  assert.deepEqual(read(captureCcIdentity({}, { 'x-session-id': 'only' })), { session_id: 'only' })
  assert.deepEqual(read(captureCcIdentity({ metadata: { user_id: '{"device_id":"only"}' } }, {})), {
    device_id: 'only',
  })
  assert.deepEqual(read(captureCcIdentity({}, {})), {})
})

test('CC legacy identity, JSON errors and SSE never rewrite tool input, text, signatures or message IDs', () => {
  const caller = captureCcIdentity({ metadata: { user_id: 'user_dev_account_acct_session_public' } }, {})
  const frame = {}
  assert.equal(caller.line('event: message_start', frame), 'event: message_start')
  assert.equal(caller.line('data: {"type":"message_start","message":{', frame), null)
  const completed = caller.line('data: "metadata":{"user_id":{"device_id":"internal"}}}}', frame)
  assert.deepEqual(JSON.parse(completed.slice(5)).message.metadata.user_id, { device_id: 'dev' })
  const retry = {}
  assert.equal(caller.line('data: {"type":"message_start",', frame), null)
  assert.equal(caller.line('data: {"type":"ping"}', retry), 'data: {"type":"ping"}')
  const opaque = [
    { type: 'tool_use', input: slot },
    { type: 'text', text: 'internal' },
    { type: 'thinking', signature: 'internal' },
  ]
  const message = {
    id: 'internal',
    metadata: { user_id: 'user_slot_account_account_session_internal' },
    content: opaque,
  }
  const restored = caller.message(message)
  assert.equal(restored.metadata.user_id, 'user_dev_account_acct_session_public')
  assert.equal(restored.id, message.id)
  assert.equal(restored.content, opaque)
  assert.equal(caller.message({ metadata: { user_id: 'unstructured' } }).metadata.user_id, 'unstructured')
  const delta = `data: ${JSON.stringify({ type: 'content_block_delta', delta: { partial_json: JSON.stringify(slot) } })}`
  assert.equal(caller.line(delta), delta)
  const error = caller.line('data: {"type":"error","error":{"session_id":"internal","message":"internal"}}')
  assert.deepEqual(JSON.parse(error.slice(5)).error, { session_id: 'public', message: 'internal' })
})
