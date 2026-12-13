import assert from 'node:assert/strict'
import { test } from 'node:test'
import { ApiKeyStore } from '../../src/lib/admin/api-keys.mjs'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { isJevBypassApiKeyId } from '../../src/lib/protocol/jev-intercept.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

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

test('JEV bypass panel rejects unknown records without replacing the selected key', async (t) => {
  const { db, close } = await openTestDatabase({ global: true, prefix: 'jev_bypass' })
  t.after(close)
  const apiKeyStore = new ApiKeyStore({ db })
  const selected = apiKeyStore.create({ name: 'selected' })
  const handler = createPanelHandler({
    cfg: { paths: { project: process.cwd() } },
    apiKeyStore,
    requireAuth(req) {
      req.panelRole = 'admin'
      req.panelUser = 'admin'
      return true
    },
    readBody: async (req) => req.body,
    json: (res, status, body) => Object.assign(res, { status, body }),
  })
  const callPanel = async (method, body) => {
    const res = {}
    await handler({ method, headers: {}, body }, res, new URL('http://localhost/api/panel/jev-intercept'))
    return res
  }

  const saved = await callPanel('PUT', { bypass_api_key_id: selected.id })
  assert.equal(saved.status, 200)
  assert.equal(saved.body.data.bypass_api_key_id, selected.id)
  const rejected = await callPanel('PUT', { bypass_api_key_id: 'missing-key-record' })
  assert.equal(rejected.status, 400)
  assert.equal(rejected.body.error.code, 'invalid_jev_intercept')
  const current = await callPanel('GET')
  assert.equal(current.status, 200)
  assert.equal(current.body.data.bypass_api_key_id, selected.id)
  assert.equal(JSON.stringify(current.body).includes(selected.key), false)
  assert.equal((await callPanel('PUT', { bypass_api_key_id: '' })).status, 200)
  assert.equal((await callPanel('GET')).body.data.bypass_api_key_id, '')
})
