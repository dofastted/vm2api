// One Gemini environment per proxy row by default (`bind_limit_gemini`). The use is counted from the
// Gemini host's own environment list and in-flight creates; nothing Gemini is written onto a proxy row.
import assert from 'node:assert/strict'
import { after, test } from 'node:test'
import { createGeminiPanelHandler } from '../../src/lib/gemini/routes.mjs'
import { ProxyPool } from '../../src/lib/vm/proxy-pool.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'

const ROOT = '/api/panel/gemini/environments'
const pools = []

after(() => {
  for (const pool of pools) pool.stopScheduler()
})

/** A real pool on a throwaway store with `n` healthy SOCKS5 rows on TEST-NET; ids in order. */
async function pool(t, n) {
  const pg = await openTestDatabase({ global: true, prefix: 'kin_gemini_seats' })
  const offline = async () => ({ ok: false, error: 'offline' })
  const p = new ProxyPool({ db: pg.db, geoLookup: offline, geoV6Lookup: offline })
  t.after(async () => {
    await p.flush()
    await pg.close()
  })
  p.stopScheduler()
  // updateConfig() restarts the probe loop; switching the pool's scheduler off keeps tests off the network.
  p.state.config.enabled = false
  pools.push(p)
  for (let i = 0; i < n; i++) p.importLines(`198.51.100.${i + 1}:1080`)
  const ids = p.state.proxies.map((row) => row.id)
  for (const row of p.state.proxies) row.status = 'ok'
  await p.flush()
  return { p, ids }
}

/**
 * Panel handler over a fake host whose environments live in `envProxy` ({ envId: proxyId }).
 * `beforeCreate` / `beforeBind` run inside the host `create` / `proxy-bind` calls, so a test can
 * hold a create or a move in flight.
 */
function panel(p, envProxy, { beforeCreate = null, beforeBind = null } = {}) {
  const operations = []
  let nextId = 0
  const env = (id) => ({ id, name: id, proxy_id: envProxy[id], auth_method: 'oauth', auth_state: 'authorized' })
  const handler = createGeminiPanelHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async (req) => req.body,
    proxyPool: () => p,
    callHost: async (operation, payload = {}) => {
      operations.push(operation)
      if (operation === 'list') return { environments: Object.keys(envProxy).map(env) }
      if (operation === 'create') {
        if (beforeCreate) await beforeCreate(payload)
        const id = payload.id || `gemini-new-${++nextId}`
        envProxy[id] = payload.proxy_id
        return { ...env(id), name: payload.name }
      }
      if (operation === 'delete') {
        delete envProxy[payload.id]
        return { deleted: true }
      }
      if (operation === 'proxy-bind') {
        if (beforeBind) await beforeBind(payload)
        envProxy[payload.id] = payload.proxy_id
      }
      return env(payload.id)
    },
  })
  const run = (method, pathname, body) => handler({ method, pathname, body }, { setHeader() {} }, pathname)
  return { run, operations }
}

/** A promise the fake host waits on, plus the hooks to see it entered and to let it go. */
function gate() {
  let open
  let entered
  const opened = new Promise((resolve) => {
    open = resolve
  })
  const reached = new Promise((resolve) => {
    entered = resolve
  })
  return { opened, reached, open, entered }
}

test('bind_limit_gemini defaults to 1, is set through updateConfig like bind_limit, and leaves Claude seats alone', async (t) => {
  const { p } = await pool(t, 1)
  assert.equal(p.snapshot().config.bind_limit_gemini, 1)
  assert.equal(p.bindLimitFor('gemini'), 1)
  assert.equal(p.bindLimitFor('claude'), p.bindLimit())
  assert.equal(p.updateConfig({ bind_limit_gemini: 2 }).ok, true)
  assert.equal(p.bindLimitFor('gemini'), 2)
  assert.equal(p.snapshot().config.bind_limit_gemini, 2)
  for (const bad of [0, 33, 1.5, 'x']) {
    const result = p.updateConfig({ bind_limit_gemini: bad })
    assert.equal(result.ok, false, String(bad))
    assert.equal(result.error, 'invalid_bind_limit_gemini')
    assert.deepEqual([result.min, result.max], [1, 32])
  }
  assert.equal(p.bindLimitFor('gemini'), 2, 'a rejected patch changes nothing')
  // A refused patch is validated before anything else is applied.
  const before = p.snapshot().config.bind_limit
  assert.equal(p.updateConfig({ bind_limit: 3, bind_limit_gemini: 0 }).ok, false)
  assert.equal(p.snapshot().config.bind_limit, before)
  // The setting survives a reload from the store; rows carry nothing Gemini.
  await p.flush()
  p.reload()
  assert.equal(p.bindLimitFor('gemini'), 2)
  assert.deepEqual(p.snapshot().proxies[0].bound_vm_ids, [])
  assert.equal(p.snapshot().totals.slots_used, 0)
})

test('create, PATCH, re-import and PUT /proxy refuse a row whose Gemini seat another environment holds', async (t) => {
  const { p, ids } = await pool(t, 2)
  const [px1, px2] = ids
  const envProxy = { 'gemini-a': px1, 'gemini-b': px2 }
  const { run, operations } = panel(p, envProxy)
  for (const [method, pathname, body] of [
    ['POST', ROOT, { name: 'New', proxy_id: px1 }],
    ['PATCH', `${ROOT}/gemini-b`, { proxy_id: px1 }],
    ['POST', `${ROOT}/gemini-b/import`, { proxy_id: px1, auth_method: 'api_key', api_key: 'k'.repeat(39) }],
    ['PUT', `${ROOT}/gemini-b/proxy`, { proxy_id: px1 }],
  ]) {
    const res = await run(method, pathname, body)
    assert.equal(res.status, 409, `${method} ${pathname}`)
    assert.equal(res.body.error.code, 'gemini_proxy_seat_taken', `${method} ${pathname}`)
    assert.equal(res.body.error.message, '这条代理的 Gemini 环境名额已满，请换一条有空位的代理')
  }
  assert.deepEqual(
    operations.filter((op) => op !== 'get' && op !== 'list'),
    [],
    'a refusal reaches the host with reads only',
  )
  assert.deepEqual(envProxy, { 'gemini-a': px1, 'gemini-b': px2 })
})

test('the environment already on a row is never refused, and a free row is taken', async (t) => {
  const { p, ids } = await pool(t, 2)
  const [px1, px2] = ids
  const envProxy = { 'gemini-a': px1 }
  const { run } = panel(p, envProxy)
  assert.equal((await run('PUT', `${ROOT}/gemini-a/proxy`, { proxy_id: px1 })).status, 200)
  const reimport = await run('POST', `${ROOT}/gemini-a/import`, {
    proxy_id: px1,
    auth_method: 'api_key',
    api_key: 'k'.repeat(39),
  })
  assert.equal(reimport.status, 200, JSON.stringify(reimport.body))
  const [replacement] = Object.keys(envProxy)
  assert.deepEqual(envProxy, { [replacement]: px1 }, 're-import replaced the environment on the same row')
  const moved = await run('PUT', `${ROOT}/${replacement}/proxy`, { proxy_id: px2 })
  assert.equal(moved.status, 200)
  assert.equal(envProxy[replacement], px2)
  const created = await run('POST', ROOT, { name: 'New', proxy_id: px1 })
  assert.equal(created.status, 200, JSON.stringify(created.body))
  assert.equal(envProxy[created.body.data.id], px1)
})

test('a larger bind_limit_gemini allows that many environments per row', async (t) => {
  const { p, ids } = await pool(t, 1)
  p.updateConfig({ bind_limit_gemini: 2 })
  const envProxy = { 'gemini-a': ids[0] }
  const { run } = panel(p, envProxy)
  assert.equal((await run('POST', ROOT, { name: 'Second', proxy_id: ids[0] })).status, 200)
  const third = await run('POST', ROOT, { name: 'Third', proxy_id: ids[0] })
  assert.equal(third.status, 409)
  assert.equal(third.body.error.code, 'gemini_proxy_seat_taken')
})

test('two chosen-row creates on one row: the second is refused while the first is in flight; a failed create frees the seat', async (t) => {
  const { p, ids } = await pool(t, 1)
  const envProxy = {}
  const hold = gate()
  let failNext = false
  const { run } = panel(p, envProxy, {
    beforeCreate: async (payload) => {
      if (payload.name === 'First') {
        hold.entered()
        await hold.opened
      }
      if (failNext) {
        failNext = false
        throw Object.assign(new Error('gemini_host_timeout'), { code: 'gemini_host_timeout' })
      }
    },
  })
  const first = run('POST', ROOT, { name: 'First', proxy_id: ids[0] })
  await hold.reached
  const second = await run('POST', ROOT, { name: 'Second', proxy_id: ids[0] })
  assert.equal(second.status, 409)
  assert.equal(second.body.error.code, 'gemini_proxy_seat_taken')
  failNext = true
  hold.open()
  assert.notEqual((await first).status, 200, 'the first create failed in the host')
  const third = await run('POST', ROOT, { name: 'Third', proxy_id: ids[0] })
  assert.equal(third.status, 200, 'nothing holds the row after the failure')
})

test('a seat moved onto by PUT /proxy is held until the move settles', async (t) => {
  const { p, ids } = await pool(t, 2)
  const [px1, px2] = ids
  const envProxy = { 'gemini-a': px1 }
  const hold = gate()
  // The host has not applied the move yet while it waits here, so its list still shows px1.
  const { run } = panel(p, envProxy, {
    beforeBind: async (payload) => {
      if (payload.proxy_id !== px2) return
      hold.entered()
      await hold.opened
    },
  })
  const moving = run('PUT', `${ROOT}/gemini-a/proxy`, { proxy_id: px2 })
  await hold.reached
  const created = await run('POST', ROOT, { name: 'New', proxy_id: px2 })
  assert.equal(created.status, 409)
  assert.equal(created.body.error.code, 'gemini_proxy_seat_taken')
  hold.open()
  assert.equal((await moving).status, 200)
  assert.equal(envProxy['gemini-a'], px2)
  assert.equal((await run('POST', ROOT, { name: 'New', proxy_id: px1 })).status, 200, 'the row it left is free')
  // Once the move has settled only the environment itself holds px2: when it leaves, px2 is free again.
  delete envProxy['gemini-a']
  assert.equal((await run('POST', ROOT, { name: 'Later', proxy_id: px2 })).status, 200, 'the move released its hold')
})

test('an automatic pick keeps its unique allocation and is not refused by its own reservation', async (t) => {
  const { p, ids } = await pool(t, 2)
  const envProxy = { 'gemini-a': ids[0] }
  const { run } = panel(p, envProxy)
  const created = await run('POST', ROOT, { name: 'Auto', auto_allocate_proxy: true })
  assert.equal(created.status, 200, JSON.stringify(created.body))
  assert.equal(envProxy[created.body.data.id], ids[1])
  const none = await run('POST', ROOT, { name: 'Auto 2', auto_allocate_proxy: true })
  assert.equal(none.status, 409)
  assert.equal(none.body.error.code, 'gemini_no_unique_proxy')
})

test('a chosen row cannot be taken while an automatic create is reserving it, nor the other way round', async (t) => {
  const { p, ids } = await pool(t, 1)
  const envProxy = {}
  const hold = gate()
  const { run } = panel(p, envProxy, {
    beforeCreate: async (payload) => {
      if (payload.name !== 'Held') return
      hold.entered()
      await hold.opened
    },
  })
  const auto = run('POST', ROOT, { name: 'Held', auto_allocate_proxy: true })
  await hold.reached
  const manual = await run('POST', ROOT, { name: 'Manual', proxy_id: ids[0] })
  assert.equal(manual.status, 409)
  assert.equal(manual.body.error.code, 'gemini_proxy_seat_taken')
  hold.open()
  assert.equal((await auto).status, 200)

  const { p: p2, ids: ids2 } = await pool(t, 1)
  const hold2 = gate()
  const second = panel(
    p2,
    {},
    {
      beforeCreate: async (payload) => {
        if (payload.name !== 'Held') return
        hold2.entered()
        await hold2.opened
      },
    },
  )
  const chosen = second.run('POST', ROOT, { name: 'Held', proxy_id: ids2[0] })
  await hold2.reached
  const picked = await second.run('POST', ROOT, { name: 'Auto', auto_allocate_proxy: true })
  assert.equal(picked.status, 409)
  assert.equal(picked.body.error.code, 'gemini_no_unique_proxy', 'the held row is not offered to an automatic pick')
  hold2.open()
  assert.equal((await chosen).status, 200)
})

test('a pool without the setting (test stubs, older pools) never refuses and adds no host call', async () => {
  const operations = []
  const proxy = { id: 'px-stub', enabled: true, status: 'ok', owner_user_id: null }
  const handler = createGeminiPanelHandler({
    json: (_res, status, body) => ({ status, body }),
    readBody: async (req) => req.body,
    proxyPool: () => ({
      snapshot: () => ({ proxies: [proxy] }),
      getProxyByIdWithAuth: (id) => (id === proxy.id ? { url: 'socks5h://198.51.100.10:1080' } : null),
    }),
    callHost: (operation, payload = {}) => {
      operations.push(operation)
      return { id: payload.id || 'gemini-x', proxy_id: proxy.id, auth_state: 'authorized' }
    },
  })
  const pathname = `${ROOT}/gemini-x/proxy`
  const res = await handler({ method: 'PUT', pathname, body: { proxy_id: proxy.id } }, { setHeader() {} }, pathname)
  assert.equal(res.status, 200)
  // A rebind also asks the host to drop a stale eligibility block; the seat check itself adds no call.
  assert.deepEqual(operations, ['get', 'proxy-bind', 'clear-eligibility'])
})
