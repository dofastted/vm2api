import test from 'node:test'
import assert from 'node:assert/strict'
import { createNativeHandoffState } from '../../src/lib/protocol/native-handoff.mjs'

test('compaction stop survives native handoff but still needs a terminal event', () => {
  const result = {
    type: 'kin_provider_result',
    schema_version: 2,
    provider_complete: true,
    usage_complete: true,
    model: 'claude-sonnet-4-6',
    message_id: 'msg_compact',
    stop_reason: 'compaction',
    usage: { input_tokens: 120, output_tokens: 7 },
  }
  const body = () => ({
    type: 'message',
    role: 'assistant',
    model: result.model,
    id: result.message_id,
    content: [{ type: 'compaction', content: 'Summary.' }],
    stop_reason: 'compaction',
    usage: result.usage,
  })
  const state = createNativeHandoffState()
  state.observeResult(result)
  assert.equal(state.finish(body(), { stream: true, sawMessageStop: true }).stop_reason, 'compaction')
  const interrupted = createNativeHandoffState()
  interrupted.observeResult(result)
  assert.throws(() => interrupted.finish(body(), { stream: true }), { code: 'native_handoff_incomplete' })
  const bad = createNativeHandoffState()
  bad.observeResult({ ...result, stop_reason: 'unexpected_stop' })
  assert.throws(() => bad.finish(body()), { code: 'native_handoff_invalid' })
})
