import test from 'node:test'
import assert from 'node:assert/strict'
import { startGateway, api } from '../harness.mjs'

test('public health routes expose only liveness status', async () => {
  const gw = await startGateway()
  try {
    for (const path of ['/health', '/']) {
      const response = await fetch(gw.baseUrl + path)
      assert.equal(response.status, 200)
      assert.deepEqual(await response.json(), { status: 'ok' })
    }

    const invalid = await fetch(gw.baseUrl + '/health', {
      headers: { authorization: 'Bearer invalid-key' },
    })
    assert.equal(invalid.status, 401)
  } finally {
    await gw.stop()
  }
})

test('authenticated health preserves operational diagnostics', async () => {
  const gw = await startGateway()
  try {
    const r = await api(gw, 'GET', '/health')
    assert.equal(r.status, 200)
    assert.equal(r.json.status, 'ok')
    assert.equal(r.json.capabilities.workspace_default, 'client')
    assert.equal(r.json.capabilities.client_tools, true)
    assert.equal(r.json.capabilities.multi_turn_native, true)
    assert.equal(r.json.capabilities.worker, 'go-slot-worker')
    assert.equal(r.json.capabilities.forward_default, 'relay')
    assert.match(r.json.limitations.forward, /Go worker/i)
    assert.match(r.json.limitations.oauth, /sole refresh (owner|manager)/i)
    assert.equal(r.json.active_vm, 'vm-sim-01')
    assert.ok(Object.hasOwn(r.json, 'stats'))
    assert.ok(Object.hasOwn(r.json, 'health_probe'))
  } finally {
    await gw.stop()
  }
})

test('/v1/meta requires authentication and preserves authenticated metadata', async () => {
  const gw = await startGateway()
  try {
    const anonymous = await fetch(gw.baseUrl + '/v1/meta')
    assert.equal(anonymous.status, 401)

    const invalid = await fetch(gw.baseUrl + '/v1/meta', {
      headers: { 'x-api-key': 'invalid-key' },
    })
    assert.equal(invalid.status, 401)

    const authenticated = await api(gw, 'GET', '/v1/meta')
    assert.equal(authenticated.status, 200)
    assert.equal(authenticated.json.vm.id, 'vm-sim-01')
    assert.equal(authenticated.json.vm.email, 'seed@kin.test')
    assert.equal(authenticated.json.capabilities.workspace_default, 'client')
  } finally {
    await gw.stop()
  }
})

test('GET /v1/models is harvested from mock catalog strings', async () => {
  const gw = await startGateway()
  try {
    const r = await api(gw, 'GET', '/v1/models')
    assert.equal(r.status, 200)
    const ids = (r.json.data || r.json.models || []).map((m) => m.id || m)
    assert.ok(ids.includes('claude-haiku-4-5-20251001'), JSON.stringify(ids))
  } finally {
    await gw.stop()
  }
})

test('missing API key → 401', async () => {
  const gw = await startGateway()
  try {
    const res = await fetch(gw.baseUrl + '/v1/models')
    assert.equal(res.status, 401)
  } finally {
    await gw.stop()
  }
})
