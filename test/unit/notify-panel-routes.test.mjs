import assert from 'node:assert/strict'
import test from 'node:test'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'

// GET /api/panel/notify/efficiency and /api/panel/notify/deliveries read their
// query string from the panel handler's parsed URL; both used to reference an
// undeclared `u` and threw ReferenceError on every call.
function panelWith(notifyMonitor) {
  let response = null
  const panel = createPanelHandler({
    cfg: { paths: {} },
    routingConfig: { notify: {} },
    notifyMonitor,
    requireAuth(req) {
      req.panelUser = 'operator'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, body) {
      response = { status, body }
    },
  })
  return async (pathAndQuery) => {
    response = null
    await panel({ method: 'GET', headers: {}, url: pathAndQuery }, {}, new URL(pathAndQuery, 'http://localhost'))
    return response
  }
}

test('notify efficiency passes the range query to the monitor', async () => {
  const ranges = []
  const get = panelWith({
    getEfficiency(range) {
      ranges.push(range)
      return { range, totals: { sent: 3 } }
    },
  })
  const withRange = await get('/api/panel/notify/efficiency?range=7d')
  assert.equal(withRange.status, 200)
  assert.deepEqual(withRange.body, { ok: true, data: { range: '7d', totals: { sent: 3 } } })
  const defaulted = await get('/api/panel/notify/efficiency')
  assert.equal(defaulted.status, 200)
  assert.deepEqual(ranges, ['7d', '24h'])
})

test('notify deliveries passes every filter and the cursor to the monitor', async () => {
  const calls = []
  const get = panelWith({
    listDeliveries(filter) {
      calls.push(filter)
      return { items: [{ id: 1 }], next_cursor: 'c2', has_more: true }
    },
  })
  const res = await get('/api/panel/notify/deliveries?decision=sent&category=slot&channel=telegram&limit=20&cursor=c1')
  assert.equal(res.status, 200)
  assert.deepEqual(res.body.data, { items: [{ id: 1 }], next_cursor: 'c2', has_more: true })
  assert.deepEqual(calls, [{ decision: 'sent', category: 'slot', channel: 'telegram', limit: 20, cursor: 'c1' }])
  await get('/api/panel/notify/deliveries')
  assert.deepEqual(calls[1], { decision: '', category: '', channel: '', limit: 50, cursor: '' })
})
