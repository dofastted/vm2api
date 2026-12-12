import assert from 'node:assert/strict'
import { test } from 'node:test'
import { isJevBypassApiKeyId } from '../../src/lib/protocol/jev-intercept.mjs'

test('JEV bypass matches only the configured authenticated API key record ID', () => {
  const config = { bypass_api_key_id: 'api-key-selected' }
  assert.equal(isJevBypassApiKeyId('api-key-selected', config), true)
  assert.equal(isJevBypassApiKeyId('api-key-other', config), false)
  assert.equal(isJevBypassApiKeyId('', config), false)
  assert.equal(isJevBypassApiKeyId(null, config), false)
})

test('legacy fingerprint bypass settings are inert', () => {
  assert.equal(isJevBypassApiKeyId('api-key-selected', { bypass_keys: ['api-key-selected'] }), false)
})
