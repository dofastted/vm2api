import test from 'node:test'
import assert from 'node:assert/strict'
import { classifyErrorClass } from '../../src/lib/scheduler/scheduler-runtime.mjs'

for (const errorCode of ['gemini_account_verification_required', 'gemini_location_unsupported']) {
  for (const status of [0, 403]) {
    test(`${errorCode} remains recoverable with status ${status}`, () => {
      assert.equal(classifyErrorClass({ status, errorCode }), 'auth_error')
    })
  }
}
for (const errorCode of ['account_ineligible', 'gemini_account_ineligible']) {
  for (const reason of ['subscription_required', 'insufficient_tier']) {
    test(`${errorCode}/${reason} remains recoverable`, () => {
      assert.equal(classifyErrorClass({ status: 403, errorCode, reason }), 'auth_error')
    })
  }
}
test('confirmed bans and other ineligibility retain their permanent classification', () => {
  for (const errorCode of [
    'permanent_ban',
    'account_banned',
    'organization_disabled',
    'oauth_revoked',
    'invalid_grant',
    'token_revoked',
    'gemini_account_ineligible',
  ]) {
    assert.equal(classifyErrorClass({ status: 403, errorCode }), 'permanent_ban', errorCode)
  }
  assert.equal(
    classifyErrorClass({ status: 403, errorCode: 'account_banned', reason: 'verification_required' }),
    'permanent_ban',
  )
  assert.equal(
    classifyErrorClass({ status: 403, errorCode: 'gemini_account_ineligible', reason: 'not_subscription_required' }),
    'permanent_ban',
  )
})
test('transport and timeout precedence remains intact', () => {
  assert.equal(
    classifyErrorClass({ status: 403, errorCode: 'gemini_account_verification_required', scope: 'proxy' }),
    'transport',
  )
  assert.equal(classifyErrorClass({ status: 504, errorCode: 'gemini_location_unsupported' }), 'timeout')
})
