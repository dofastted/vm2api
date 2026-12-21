import assert from 'node:assert/strict'
import test from 'node:test'
import { classifyUpstream403 } from '../../src/lib/gemini/direct-client.mjs'
import { isConfirmedPermanentBan403 } from '../../src/lib/gemini/error-policy.mjs'

test('GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT is a client rejection, never a TOS ban', () => {
  const message = 'Terms of service are not supported by this client'
  const reason = 'GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT'
  const cls = classifyUpstream403({ error: { code: 403, message, details: [{ reason }] } }, message)
  assert.equal(cls.code, 'gemini_client_unsupported')
  assert.equal(cls.reason, reason)
  assert.equal(isConfirmedPermanentBan403({ upstreamReason: reason, message }, 'gemini_client_unsupported'), false)
  const tos = classifyUpstream403({ error: { code: 403, message, details: [{ reason: 'TOS_VIOLATION' }] } }, message)
  assert.equal(tos.code, 'gemini_account_ineligible')
  assert.equal(isConfirmedPermanentBan403({ upstreamReason: 'TOS_VIOLATION', message }, tos.code), true)
})

test('an explicit ban code next to the client-terms signal still bans, whatever its position', () => {
  const message = 'Terms of service are not supported by this client'
  const terms = 'GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT'
  for (const [ban, code] of [
    ['TOS_VIOLATION', 'gemini_account_ineligible'],
    ['ACCOUNT_SUSPENDED', 'gemini_account_suspended'],
  ]) {
    for (const error of [
      { details: [{ reason: terms }, { reason: ban }] },
      { details: [{ reason: ban }, { reason: terms }] },
      { reason: ban, details: [{ reason: terms }] },
      { reasonCode: ban, details: [{ reason: terms }] },
    ]) {
      const cls = classifyUpstream403({ error: { code: 403, message, ...error } }, message)
      assert.deepEqual([cls.code, cls.reason], [code, ban], JSON.stringify(error))
      assert.equal(isConfirmedPermanentBan403({ upstreamReason: cls.reason, message }, cls.code), true)
    }
  }
})
