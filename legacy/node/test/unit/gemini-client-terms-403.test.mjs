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
