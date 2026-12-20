import assert from 'node:assert/strict'
import test from 'node:test'
import { resolveEffectiveAgyAcpPolicy } from '../../src/lib/gemini/agy-acp-spec.mjs'
import { validateAntigravityTargetAdmission } from '../../src/lib/protocol/gemini-convert.mjs'

// #4579: admin `acp_overrides` 1 MiB + `reject` against the worker's 190000 / `truncate`.
const routingOverrides = { max_acp_prompt_text_bytes: 1048576, prompt_overflow_policy: 'reject' }
const targetProtocolCapabilities = { max_acp_prompt_text_bytes: 190000, prompt_overflow_policy: 'truncate' }

test('admin reject is kept and the byte cap takes the smaller of admin and worker', () => {
  const policy = resolveEffectiveAgyAcpPolicy({ routingOverrides, targetProtocolCapabilities })
  assert.equal(policy.maxAcpPromptTextBytes, 190000)
  assert.equal(policy.promptOverflowPolicy, 'reject')
})

test('a single turn over the worker cap is rejected with 400 under admin reject', () => {
  const body = { contents: [{ role: 'user', parts: [{ text: 'a'.repeat(260000) }] }] }
  assert.throws(
    () =>
      validateAntigravityTargetAdmission('gemini', body, {
        routeModel: 'gemini-3-pro',
        routingOverrides,
        targetProtocolCapabilities,
      }),
    (err) =>
      err.status === 400 &&
      err.details?.reason === 'prompt_part_too_long' &&
      err.details.limit === 190000 &&
      err.details.actual === 260000 &&
      /exceeds 190000 UTF-8 bytes/.test(err.message),
  )
})
