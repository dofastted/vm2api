import assert from 'node:assert/strict'
import test from 'node:test'
import { mergeOpenAIQuotaPolicy, normalizeOpenAIQuotaPolicy } from '../../src/lib/pool/openai-quota-policy.mjs'

test('Codex continuation threshold survives partial saves and can be disabled', () => {
  const legacy = normalizeOpenAIQuotaPolicy({ limit_5h: 0.95 })
  assert.equal(Object.hasOwn(legacy, 'new_session_ratio'), false)
  const next = mergeOpenAIQuotaPolicy(legacy, { new_session_ratio: 0.9 })
  assert.equal(mergeOpenAIQuotaPolicy(next, { max_rpm: 20 }).new_session_ratio, 0.9)
  assert.deepEqual(mergeOpenAIQuotaPolicy(next, { new_session_ratio: 0 }), legacy)
  for (const bad of [-1, null, 0.1, 1.1, '0.9']) {
    assert.throws(() => mergeOpenAIQuotaPolicy(next, { new_session_ratio: bad }))
  }
})
