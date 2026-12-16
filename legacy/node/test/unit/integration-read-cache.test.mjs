import assert from 'node:assert/strict'
import { test } from 'node:test'
import { IntegrationTokenStore } from '../../src/lib/admin/integration-tokens.mjs'
import {
  createIntegrationHandler,
  createIntegrationReadCache,
  INTEGRATION_DELEGATED,
} from '../../src/lib/admin/integration-routes.mjs'
import { readBody } from '../../src/lib/http/respond.mjs'

function memorySettings() {
  const map = new Map()
  return {
    get: (k, d = null) => (map.has(k) ? structuredClone(map.get(k)) : d),
    set: (k, v) => map.set(k, structuredClone(v)),
    has: (k) => map.has(k),
    remove: (k) => map.delete(k),
  }
}

function setup({ freshMs = 10_000, staleMs = 120_000 } = {}) {
  const store = new IntegrationTokenStore({ settings: memorySettings(), hashSecret: 's', env: {} })
  const { token } = store.createToken({ name: 'afo', scopes: ['vms:read', 'vms:write', 'overview:read'] })
  const { token: other } = store.createToken({ name: 'afo-2', scopes: ['vms:read'] })
  const { token: noRead } = store.createToken({ name: 'no-read', scopes: ['overview:read'] })
  const clock = { t: 1_000_000 }
  const panel = { builds: 0, fail: 0, version: 1, gate: null, writeGate: null }
  const handlePanel = async (req, res, url) => {
    assert.equal(req[INTEGRATION_DELEGATED], true)
    if (req.method === 'GET' && url.pathname === '/api/panel/vms') {
      panel.builds += 1
      if (panel.gate) await panel.gate
      if (panel.fail > 0) {
        panel.fail -= 1
        res._integrationJson(res, 503, { ok: false, error: { code: 'controller_draining', message: 'draining' } })
        return true
      }
      const owner = url.searchParams.get('owner_user_id')
      res._integrationJson(res, 200, { ok: true, data: { items: [{ id: 'vm-1', v: panel.version, owner }] } })
      return true
    }
    if (req.method === 'DELETE' && url.pathname === '/api/panel/vms/vm-1') {
      // A real write takes a while and only changes the state when it lands, not when it is received.
      if (panel.writeGate) await panel.writeGate
      panel.version += 1
      res._integrationJson(res, 200, { ok: true, deleted: 'vm-1' })
      return true
    }
    return false
  }
  const answers = []
  const handler = createIntegrationHandler({
    tokenStore: store,
    handlePanel,
    readBody,
    json: (res, status, body) => answers.push({ status, body, cache: res.headers['x-integration-cache'] }),
    readCache: { enabled: true, freshMs, staleMs, now: () => clock.t },
  })
  const call = async (path, tok = token, method = 'GET') => {
    const url = new URL(`http://127.0.0.1${path}`)
    const res = {
      headers: {},
      setHeader(k, v) {
        this.headers[k.toLowerCase()] = v
      },
    }
    await handler(
      { method, url: path, headers: { authorization: `Bearer ${tok}` }, socket: { remoteAddress: '127.0.0.1' } },
      res,
      url,
    )
    return answers.at(-1)
  }
  return { call, clock, panel, other, noRead }
}

const flush = () => new Promise((r) => setImmediate(r))

test('integration list reads share one copy, refresh it in the background, and keep it through failures', async () => {
  const { call, clock, panel, other, noRead } = setup()
  let a = await call('/api/integration/v1/vms')
  assert.equal(a.status, 200)
  assert.equal(a.cache, 'miss')
  assert.equal(a.body.data.items[0].v, 1)
  assert.equal(panel.builds, 1)

  // Fresh: no rebuild, whichever token with the scope asks.
  panel.version = 2
  a = await call('/api/integration/v1/vms', other)
  assert.equal(a.cache, 'hit')
  assert.equal(a.body.data.items[0].v, 1)
  assert.equal(panel.builds, 1)

  // A token without the scope is still refused.
  a = await call('/api/integration/v1/vms', noRead)
  assert.equal(a.status, 403)

  // Stale: answered at once, one background rebuild for any number of callers.
  clock.t += 11_000
  a = await call('/api/integration/v1/vms')
  await call('/api/integration/v1/vms')
  assert.equal(a.cache, 'stale')
  assert.equal(a.body.data.items[0].v, 1)
  await flush()
  assert.equal(panel.builds, 2)
  a = await call('/api/integration/v1/vms')
  assert.equal(a.cache, 'hit')
  assert.equal(a.body.data.items[0].v, 2)

  // A failed background rebuild keeps the last copy until it is too old.
  clock.t += 11_000
  panel.fail = 100
  panel.version = 3
  a = await call('/api/integration/v1/vms')
  assert.equal(a.cache, 'stale')
  await flush()
  clock.t += 100_000
  a = await call('/api/integration/v1/vms')
  assert.equal(a.status, 200)
  assert.equal(a.body.data.items[0].v, 2)
  clock.t += 20_000 // now older than staleMs: the caller waits for the rebuild, which fails
  a = await call('/api/integration/v1/vms')
  assert.equal(a.status, 503)
  assert.equal(a.body.error.code, 'controller_draining')
  panel.fail = 0
  a = await call('/api/integration/v1/vms')
  assert.equal(a.cache, 'miss')
  assert.equal(a.body.data.items[0].v, 3)
})

test('integration list cache: refresh=1 rebuilds, queries are separate, writes clear, concurrent misses share', async () => {
  const { call, panel } = setup()
  await call('/api/integration/v1/vms')
  panel.version = 2
  let a = await call('/api/integration/v1/vms?refresh=1')
  assert.equal(a.cache, 'bypass')
  assert.equal(a.body.data.items[0].v, 2)

  a = await call('/api/integration/v1/vms?owner_user_id=u1')
  assert.equal(a.cache, 'miss')
  assert.equal(a.body.data.items[0].owner, 'u1')
  const builds = panel.builds

  // A write through the integration API drops the copies, so its effect shows on the next read.
  await call('/api/integration/v1/vms/vm-1', undefined, 'DELETE')
  panel.version = 3
  a = await call('/api/integration/v1/vms')
  assert.equal(a.cache, 'miss')
  assert.equal(a.body.data.items[0].v, 3)

  // Two callers that both miss wait for one build.
  let open
  panel.gate = new Promise((r) => {
    open = r
  })
  const before = panel.builds
  const p1 = call('/api/integration/v1/vms?owner_user_id=u2')
  const p2 = call('/api/integration/v1/vms?owner_user_id=u2')
  await flush()
  open()
  panel.gate = null
  await Promise.all([p1, p2])
  assert.equal(panel.builds, before + 1)
  assert.ok(builds > 0)
})

test('a read that lands while a write is in flight does not re-cache the pre-write list', async () => {
  const { call, panel } = setup()
  await call('/api/integration/v1/vms') // prime with v1
  let land
  panel.writeGate = new Promise((r) => {
    land = r
  })
  const del = call('/api/integration/v1/vms/vm-1', undefined, 'DELETE')
  await flush()
  // The poller reads while the delete is still running: it may serve the pre-write list...
  const during = await call('/api/integration/v1/vms')
  assert.equal(during.body.data.items[0].v, 1)
  land()
  panel.writeGate = null
  await del
  // ... but once the write has landed, the next read must not be answered from that copy.
  const after = await call('/api/integration/v1/vms')
  assert.equal(after.body.data.items[0].v, 2, 'read after the write must not serve the pre-write copy')
  assert.notEqual(after.cache, 'hit')
})

test('a rebuild started before a write does not land its pre-write result after the cache was cleared', async () => {
  const { call, clock, panel } = setup()
  await call('/api/integration/v1/vms') // prime with v1
  clock.t += 11_000 // stale: the next read answers at once and starts a background rebuild
  let open
  panel.gate = new Promise((r) => {
    open = r
  })
  const stale = await call('/api/integration/v1/vms')
  assert.equal(stale.cache, 'stale')
  panel.gate = null // the rebuild already in flight stays blocked; nothing after it is
  await call('/api/integration/v1/vms/vm-1', undefined, 'DELETE') // version -> 2, cache cleared
  open() // the pre-write rebuild now finishes, carrying v1
  await flush()
  await flush()
  const after = await call('/api/integration/v1/vms')
  assert.equal(after.body.data.items[0].v, 2, 'a rebuild from before the clear must not be stored')
  assert.notEqual(after.cache, 'hit')
})

test('integration list cache can be switched off', async () => {
  const c = createIntegrationReadCache({ enabled: false })
  assert.equal(c.covers('/api/panel/vms'), false)
  const on = createIntegrationReadCache({ enabled: true })
  assert.equal(on.covers('/api/panel/vms'), true)
  assert.equal(on.covers('/api/panel/gemini'), true)
  assert.equal(on.covers('/api/panel/dashboard'), true)
  assert.equal(on.covers('/api/panel/vms/vm-1'), false)
})

test('cached lists go out as stored bytes: fields cut items, ETag answers 304, gzip once', async () => {
  const { gunzipSync } = await import('node:zlib')
  const store = new IntegrationTokenStore({ settings: memorySettings(), hashSecret: 's', env: {} })
  const { token } = store.createToken({ name: 'afo', scopes: ['vms:read'] })
  let builds = 0
  const handler = createIntegrationHandler({
    tokenStore: store,
    readBody,
    json: () => assert.fail('cached list should not go through json()'),
    handlePanel: async (_req, res) => {
      builds += 1
      const items = Array.from({ length: 50 }, (_, i) => ({
        id: `vm-${i}`,
        status: 'running',
        fingerprint: 'x'.repeat(200),
      }))
      res._integrationJson(res, 200, { ok: true, data: { items, total: items.length } })
      return true
    },
    readCache: { enabled: true },
  })
  const call = async (path, headers = {}) => {
    const out = { headers: {} }
    const res = {
      setHeader(k, v) {
        out.headers[k.toLowerCase()] = v
      },
      removeHeader(k) {
        delete out.headers[k.toLowerCase()]
      },
      writeHead(status, h) {
        out.status = status
        Object.assign(out.headers, h)
      },
      end(b) {
        out.body = b
      },
    }
    await handler(
      {
        method: 'GET',
        url: path,
        headers: { authorization: `Bearer ${token}`, ...headers },
        socket: { remoteAddress: '127.0.0.1' },
      },
      res,
      new URL(`http://127.0.0.1${path}`),
    )
    return out
  }
  const full = await call('/api/integration/v1/vms', { 'accept-encoding': 'gzip' })
  assert.equal(full.status, 200)
  assert.equal(full.headers['content-encoding'], 'gzip')
  assert.match(full.headers.etag, /^W\/"/)
  assert.equal(JSON.parse(gunzipSync(full.body)).data.items[0].fingerprint.length, 200)

  const cut = await call('/api/integration/v1/vms?fields=status,nope-x')
  assert.equal(builds, 1, 'a field list reuses the full copy')
  const cutBody = JSON.parse(cut.body)
  assert.deepEqual(cutBody.data.items[0], { id: 'vm-0', status: 'running' })
  assert.equal(cutBody.data.total, 50)
  assert.notEqual(cut.headers.etag, full.headers.etag)

  const again = await call('/api/integration/v1/vms?fields=status', { 'if-none-match': cut.headers.etag })
  assert.equal(again.status, 304)
  assert.equal(again.body, undefined)
  const other = await call('/api/integration/v1/vms', { 'if-none-match': cut.headers.etag })
  assert.equal(other.status, 200)
})
