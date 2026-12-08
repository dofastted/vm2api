import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { once } from 'node:events'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { reloadSharedEgress } from '../../src/lib/vm/egress.mjs'
import { ProxyPool, parseSocks5Fields, parseSocks5Line } from '../../src/lib/vm/proxy-pool.mjs'
import { ProxiesRepo, proxyColumnValues } from '../../src/lib/db/repos/proxies-repo.mjs'
import { resolveImportProxy } from '../../src/lib/vm/proxy-resolve.mjs'
import { openTestDatabase } from '../lib/pg-test-db.mjs'
import { socksProxyUrl } from '../../src/lib/vm/socks-address.mjs'

async function makePool(t) {
  const testDb = await openTestDatabase({ prefix: 'proxy_http', global: true })
  const pool = new ProxyPool({ db: testDb.db })
  pool.updateConfig({ enabled: false })
  t.after(async () => {
    pool.stopScheduler()
    await testDb.close()
  })
  return pool
}

test('parses http:// proxy lines and fields as scheme http', () => {
  const url = parseSocks5Line('http://us%3Aer:p%40ss@203.0.113.7:8080')
  assert.equal(url.scheme, 'http')
  assert.equal(url.host, '203.0.113.7')
  assert.equal(url.port, 8080)
  assert.equal(url.username, 'us:er')
  assert.equal(url.password, 'p@ss')
  assert.equal(parseSocks5Line('http://proxy.example').port, 80)
  assert.equal(parseSocks5Fields({ scheme: 'http', host: 'h.example', port: 3128 }).scheme, 'http')
  assert.equal(parseSocks5Fields({ protocol: 'socks5h', host: 'h.example', port: 1080 }).scheme, 'socks5')
  // Bare lines keep the SOCKS5 default.
  assert.equal(parseSocks5Line('203.0.113.7:8080').scheme, 'socks5')
})

test('rejects https://, unknown schemes and page URLs', () => {
  assert.equal(parseSocks5Line('https://203.0.113.7:8443'), null)
  assert.equal(parseSocks5Line('ftp://203.0.113.7:21'), null)
  assert.equal(parseSocks5Line('http://203.0.113.7:8080/path'), null)
  assert.equal(parseSocks5Fields({ scheme: 'https', host: 'h.example', port: 443 }), null)
})

test('http rows import, dedupe per scheme, serialize as http://, and keep scheme on edit', async (t) => {
  const pool = await makePool(t)
  const first = pool.importLines('http://u:p@203.0.113.7:8080\nu:p@203.0.113.7:8080\nhttp://u:p@203.0.113.7:8080')
  assert.equal(first.added, 2)
  assert.equal(first.skipped, 1)
  const httpRow = first.items.find((p) => p.scheme === 'http')
  assert.equal(httpRow.kind, 'http')
  const full = pool.getProxyByIdWithAuth(httpRow.id)
  assert.equal(full.scheme, 'http')
  assert.equal(full.url, 'http://u:p@203.0.113.7:8080')
  assert.equal(socksProxyUrl(full), 'http://u:p@203.0.113.7:8080')
  assert.equal(socksProxyUrl({ url: 'http://203.0.113.7' }), 'http://203.0.113.7:80')
  const edited = pool.update(httpRow.id, { port: 3128 })
  assert.equal(edited.ok, true)
  assert.equal(edited.proxy.scheme, 'http')
  assert.equal(pool.getProxyByIdWithAuth(httpRow.id).url, 'http://u:p@203.0.113.7:3128')
})

async function fakeHttpProxy(t, reply) {
  const seen = []
  const server = net.createServer((socket) => {
    socket.once('data', (data) => {
      seen.push(data.toString('latin1'))
      socket.end(reply)
    })
  })
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  t.after(() => server.close())
  return { port: server.address().port, seen }
}

test('probes http proxies with CONNECT and Basic auth', async (t) => {
  const pool = await makePool(t)
  const ok = await fakeHttpProxy(t, 'HTTP/1.1 200 Connection established\r\n\r\n')
  const row = pool.importLines(`http://user:secret@127.0.0.1:${ok.port}`).items[0]
  const { probe } = await pool.probeById(row.id)
  assert.equal(probe.ok, true)
  assert.match(ok.seen[0], /^CONNECT 1\.1\.1\.1:443 HTTP\/1\.1\r\n/)
  assert.match(ok.seen[0], new RegExp(`Proxy-Authorization: Basic ${Buffer.from('user:secret').toString('base64')}`))

  const denied = await fakeHttpProxy(t, 'HTTP/1.1 407 Proxy Authentication Required\r\n\r\n')
  const bad = pool.importLines(`http://user:wrong@127.0.0.1:${denied.port}`).items[0]
  assert.match((await pool.probeById(bad.id)).probe.error, /^proxy_auth_failed/)

  const socksPort = await fakeHttpProxy(t, Buffer.from([0x05, 0x00]))
  const wrong = pool.importLines(`http://127.0.0.1:${socksPort.port}`).items[0]
  assert.match((await pool.probeById(wrong.id)).probe.error, /^not_http_proxy/)
})

test('real PG18 incremental ProxyPool persistence roundtrips upsert/delete and ships idx_vms_proxy_id', async (t) => {
  const testDb = await openTestDatabase({ prefix: 'proxy_inc', global: true })
  const pool = new ProxyPool({ db: testDb.db, pgPool: testDb.pgPool })
  t.after(async () => {
    pool.stopScheduler()
    await testDb.close()
  })

  const imported = pool.importLines('socks5://u:p@203.0.113.11:1080\nhttp://203.0.113.12:8080')
  const [p1, p2] = imported.items
  pool.bind(p1.id, 'vm-pg-1')
  pool.update(p1.id, { label: 'pg-primary' })
  pool.remove(p2.id)
  await pool.flush()

  const reloaded = new ProxyPool({ db: testDb.db, pgPool: testDb.pgPool })
  reloaded.stopScheduler()
  await reloaded.loadAsync()
  assert.equal(reloaded.getById(p1.id)?.label, 'pg-primary')
  assert.equal(reloaded.findByVmId('vm-pg-1')?.id, p1.id)
  assert.equal(reloaded.getById(p2.id), null)

  const idx = await testDb.pgPool.query(
    `SELECT indexname, indexdef FROM pg_indexes WHERE schemaname = current_schema() AND tablename = 'vms' AND indexname = 'idx_vms_proxy_id'`,
  )
  assert.equal(idx.rows.length, 1, 'migration 026 must create idx_vms_proxy_id on vms(proxy_id)')
  assert.match(idx.rows[0].indexdef, /\(proxy_id\)/)
})

function makeTmpDir(prefix = 'kin-proxy-') {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix))
}

function makeStubDb() {
  return {
    prepare: () => ({
      all: () => [],
      get: () => null,
      run: () => ({ changes: 0 }),
    }),
    exec() {},
  }
}

function makeFakePgPool({ failOn = null } = {}) {
  const queries = []
  const pool = {
    queries,
    async query(sql, params = []) {
      const text = String(sql).trim()
      if (typeof failOn === 'function' && failOn(text, params)) {
        throw new Error('injected_pg_failure')
      }
      queries.push({ sql: text, params })
      if (/^SELECT \* FROM proxies\b/i.test(text)) return { rows: [] }
      if (/^SELECT\b.*\bFROM settings\b/i.test(text)) return { rows: [] }
      return { rows: [], rowCount: 0 }
    },
    async connect() {
      return {
        query: (sql, params) => pool.query(sql, params),
        release() {},
      }
    },
  }
  return pool
}

test('ProxyPool PG save performs dirty-row incremental upsert/delete without DELETE FROM proxies and retains dirty state on failure', async (t) => {
  let shouldFailUpsert = false
  let shouldFailDelete = false
  const pgPool = makeFakePgPool({
    failOn: (sql) => {
      if (shouldFailUpsert && /INSERT INTO proxies\b/i.test(sql)) return true
      if (shouldFailDelete && /DELETE FROM proxies WHERE id = ANY/i.test(sql)) return true
      return false
    },
  })
  const pool = new ProxyPool({ db: makeStubDb(), pgPool })
  pool.stopScheduler()
  t.after(() => pool.stopScheduler())

  const imported = pool.importLines(
    'socks5://u:secret@10.1.0.1:1080\nsocks5://u:secret@10.1.0.2:1080\nsocks5://u:secret@10.1.0.3:1080',
  )
  await pool.flush()
  const [p1, p2, p3] = imported.items

  assert.equal(
    pgPool.queries.some((q) => /^DELETE FROM proxies$/i.test(q.sql)),
    false,
    'incremental PG save must never execute full-table DELETE FROM proxies',
  )
  const initialUpserts = pgPool.queries.filter((q) => /ON CONFLICT \(id\) DO UPDATE SET/i.test(q.sql))
  assert.equal(initialUpserts.length, 1)
  // IDs inside VALUES must be sorted ascending to avoid PostgreSQL 40P01 deadlocks.
  const sortedIds = [p1.id, p2.id, p3.id].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0))
  const colCount = initialUpserts[0].params.length / 3
  assert.deepEqual(
    [0, 1, 2].map((i) => initialUpserts[0].params[i * colCount]),
    sortedIds,
  )

  // Mutating a single row upserts only that row (not all 3).
  pgPool.queries.length = 0
  pool.update(p1.id, { label: 'edge-1' })
  await pool.flush()
  const singleUpserts = pgPool.queries.filter((q) => /ON CONFLICT \(id\) DO UPDATE SET/i.test(q.sql))
  assert.equal(singleUpserts.length, 1)
  assert.equal(singleUpserts[0].params.length, colCount)
  assert.equal(singleUpserts[0].params[0], p1.id)

  // Failed upsert retains dirty state so the next save flushes both p2 and p3 together.
  pgPool.queries.length = 0
  shouldFailUpsert = true
  pool.update(p2.id, { label: 'failed-first' })
  await pool.flush()
  assert.equal(pool._pgDirtyRetained, true)

  shouldFailUpsert = false
  pool.update(p3.id, { label: 'second-triggers-retry' })
  await pool.flush()
  assert.equal(pool._pgDirtyRetained, false)
  const retryUpserts = pgPool.queries.filter((q) => /ON CONFLICT \(id\) DO UPDATE SET/i.test(q.sql))
  assert.equal(retryUpserts.length, 1)
  const retriedIds = [retryUpserts[0].params[0], retryUpserts[0].params[colCount]]
  assert.deepEqual(
    retriedIds,
    [p2.id, p3.id].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0)),
  )

  // Failed delete retains pending delete until the next save succeeds.
  pgPool.queries.length = 0
  shouldFailDelete = true
  pool.remove(p1.id)
  await pool.flush()
  assert.equal(pool._pgDirtyRetained, true)

  shouldFailDelete = false
  pool.save()
  await pool.flush()
  assert.equal(pool._pgDirtyRetained, false)
  const delCalls = pgPool.queries.filter((q) => /DELETE FROM proxies WHERE id = ANY/i.test(q.sql))
  assert.equal(delCalls.length, 1)
  assert.deepEqual(delCalls[0].params, [[p1.id]])

  // O(1) lookups return redacted public views without plaintext password.
  pool.bind(p2.id, 'vm-o1')
  const byId = pool.getById(p2.id)
  const byVm = pool.findByVmId('vm-o1')
  assert.equal(byId?.id, p2.id)
  assert.equal(byId?.password, undefined)
  assert.equal(byId?.has_auth, true)
  assert.equal(byVm?.id, p2.id)
  assert.equal(byVm?.password, undefined)
  assert.equal(pool.getById(p1.id), null)
  assert.equal(pool.findByVmId('vm-missing'), null)
  await pool.flush()
})

test('ProxiesRepo.upsertManyAsync deduplicates, sorts by id, and chunks past 50 rows', async (t) => {
  const pgPool = makeFakePgPool()
  const pool = new ProxyPool({ db: makeStubDb(), pgPool })
  pool.stopScheduler()
  t.after(() => pool.stopScheduler())

  const rows = []
  for (let i = 60; i >= 1; i -= 1) {
    rows.push({ id: `px-${String(i).padStart(3, '0')}`, host: '10.0.0.1', port: 1000 + i, scheme: 'socks5' })
  }
  rows.push({ id: 'px-005', host: '10.0.0.9', port: 9999, scheme: 'http' })
  const count = await pool.repo.upsertManyAsync(rows)
  assert.equal(count, 60)
  const inserts = pgPool.queries.filter((q) => /ON CONFLICT \(id\) DO UPDATE SET/i.test(q.sql))
  assert.equal(inserts.length, 2, '60 unique rows must split into 50 + 10 chunks')
  const colCount = inserts[0].params.length / 50
  assert.equal(inserts[0].params[0], 'px-001')
  assert.equal(inserts[0].params[4 * colCount + 1], 'http', 'duplicate id keeps last row')
  assert.equal(inserts[1].params[0], 'px-051')
  assert.equal(await pool.repo.upsertManyAsync([]), 0)
  assert.equal(await pool.repo.deleteByIdsAsync([]), 0)
})

test('detectGeoAll batches persistence instead of calling save() per proxy', async (t) => {
  const pool = new ProxyPool({
    db: makeStubDb(),
    geoLookup: async () => ({ ok: true, geo: { ip: '198.51.100.1', country_code: 'US', timezone: 'UTC' } }),
    geoV6Lookup: async () => ({ ok: false, error: 'no_v6' }),
  })
  pool.stopScheduler()
  t.after(() => pool.stopScheduler())
  const lines = Array.from({ length: 120 }, (_, i) => `10.2.0.${(i % 250) + 1}:${2000 + i}`).join('\n')
  pool.importLines(lines)
  let saveCalls = 0
  const origSave = pool.save.bind(pool)
  pool.save = () => {
    saveCalls += 1
    return origSave()
  }
  const out = await pool.detectGeoAll({ force: true })
  assert.equal(out.total, 120)
  assert.equal(saveCalls, 3, '120 proxies should flush in batches of 50 (50 + 50 + 20)')
})

test('ProxyPool loadAsync advances _baselineEpoch so stale in-flight PG flush cannot overwrite baseline', async (t) => {
  const queries = []
  let pauseNextUpsert = false
  let markEntered
  const upsertEntered = new Promise((resolve) => {
    markEntered = resolve
  })
  let releaseUpsert
  const upsertGate = new Promise((resolve) => {
    releaseUpsert = resolve
  })
  const dbRows = []
  const pgPool = {
    async query(sql, params) {
      const text = String(sql)
      queries.push({ sql: text, params })
      if (/ON CONFLICT \(id\) DO UPDATE SET/i.test(text) && pauseNextUpsert) {
        pauseNextUpsert = false
        markEntered()
        await upsertGate
      }
      if (/SELECT[\s\S]*FROM\s+proxies/i.test(text)) {
        return { rows: dbRows.map((r) => ({ ...r })) }
      }
      return { rows: [], rowCount: 1 }
    },
    async connect() {
      return {
        query: (sql, params) => pgPool.query(sql, params),
        release() {},
      }
    },
  }
  const pool = new ProxyPool({ db: makeStubDb(), pgPool })
  pool.stopScheduler()
  t.after(() => pool.stopScheduler())
  pool.importLines('10.3.0.1:1080')
  await pool.flush()
  const p1 = pool.state.proxies[0]

  // Start an in-flight save with label='stale-v2' and pause inside upsertManyAsync.
  pauseNextUpsert = true
  pool.update(p1.id, { label: 'stale-v2' })
  await upsertEntered

  // Concurrently reload a newer row from PG ('db-v3') sharing every other column with p1.
  const baseRow = {
    id: p1.id,
    protocol: p1.scheme || 'socks5',
    host: p1.host,
    port: p1.port,
    username: p1.username ?? null,
    password: p1.password ?? null,
    raw: p1.raw ?? null,
    status: p1.status,
    enabled: p1.enabled ? 1 : 0,
    name: p1.name ?? null,
    label: 'db-v3',
    owner_user_id: p1.owner_user_id ?? null,
    bound_vm_id: null,
    consecutive_failures: 0,
    latency_ms: null,
    last_probe_at: null,
    last_error: null,
    geo_ip: null,
    geo_country: null,
    geo_country_code: null,
    geo_region: null,
    geo_city: null,
    geo_isp: null,
    geo_timezone: null,
    geo_checked_at: null,
    geo_error: null,
    geo_v6_ip: null,
    geo_v6_country: null,
    geo_v6_country_code: null,
    geo_v6_region: null,
    geo_v6_city: null,
    geo_v6_isp: null,
    geo_v6_timezone: null,
    geo_v6_checked_at: null,
    geo_v6_error: null,
    created_at: p1.created_at ?? null,
    updated_at: p1.updated_at ?? null,
    domain_forward: p1.domain_forward ? 1 : 0,
    dns_disable_svcb_https: p1.dns_disable_svcb_https ? 1 : 0,
  }
  dbRows.push(baseRow)
  await pool.loadAsync()
  assert.equal(pool.getById(p1.id)?.label, 'db-v3')

  // Let the stale flush finish; it must NOT overwrite _persistedRows with 'stale-v2'.
  releaseUpsert()
  await pool.flush()
  assert.equal(
    pool._persistedRows.get(p1.id)?.[10],
    'db-v3',
    'stale in-flight PG flush must not overwrite baseline after loadAsync',
  )

  // Updating back to 'stale-v2' must still emit a real PG upsert against baseline 'db-v3'.
  queries.length = 0
  pool.update(p1.id, { label: 'stale-v2' })
  await pool.flush()
  const postReloadUpserts = queries.filter((q) => /ON CONFLICT \(id\) DO UPDATE SET/i.test(q.sql))
  assert.equal(postReloadUpserts.length, 1, 'stale flush must not mask subsequent diff back to stale-v2')
})

test('resolveImportProxy uses O(1) getById/findByVmId/getConfig without calling snapshot()', (t) => {
  const pool = new ProxyPool({ db: makeStubDb() })
  pool.stopScheduler()
  t.after(() => pool.stopScheduler())
  const {
    items: [px],
  } = pool.importLines('socks5://u:pw@10.9.0.1:1080')
  pool.bind(px.id, 'vm-fast')
  pool.snapshot = () => {
    throw new Error('snapshot() must not be called on hot path')
  }
  const resolved = resolveImportProxy({
    vm: { id: 'vm-fast', proxy: { id: px.id, host: '10.9.0.1', port: 1080 } },
    proxyPool: pool,
  })
  assert.equal(resolved.ok, true)
  assert.equal(resolved.proxyUrl, 'socks5h://u:pw@10.9.0.1:1080')
})

test('GET /api/panel/proxies keeps full shape by default and supports optional limit/offset pagination', async (t) => {
  const root = makeTmpDir('kin-panel-')
  fs.mkdirSync(path.join(root, 'data'), { recursive: true })
  const pool = new ProxyPool({ db: makeStubDb() })
  pool.stopScheduler()
  t.after(() => {
    pool.stopScheduler()
    fs.rmSync(root, { recursive: true, force: true })
  })
  pool.importLines('10.10.0.1:1080\n10.10.0.2:1080\n10.10.0.3:1080\n10.10.0.4:1080\n10.10.0.5:1080')
  let response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: root }, vm: { id: null } },
    routingConfig: {},
    requireAuth(req) {
      req.panelRole = 'admin'
      req.panelUser = 'admin'
      return true
    },
    json(_res, status, payload) {
      response = { status, body: payload }
      return true
    },
    readBody: async () => ({}),
    proxyPool: pool,
  })
  const call = (pathname) =>
    handlePanel({ method: 'GET', headers: {} }, {}, new URL(`http://localhost${pathname}`)).then(() => response)

  const full = await call('/api/panel/proxies')
  assert.equal(full.status, 200)
  assert.equal(full.body.data.proxies.length, 5)
  assert.equal(full.body.data.totals.total, 5)
  assert.equal(Object.hasOwn(full.body.data, 'pagination'), false)

  const page1 = await call('/api/panel/proxies?limit=2&offset=1')
  assert.equal(page1.status, 200)
  assert.equal(page1.body.data.proxies.length, 2)
  assert.equal(page1.body.data.proxies[0].id, full.body.data.proxies[1].id)
  assert.equal(page1.body.data.totals.total, 5)
  assert.deepEqual(page1.body.data.pagination, { total: 5, limit: 2, offset: 1, has_more: true })

  const tail = await call('/api/panel/proxies?limit=2&offset=4')
  assert.equal(tail.body.data.proxies.length, 1)
  assert.deepEqual(tail.body.data.pagination, { total: 5, limit: 2, offset: 4, has_more: false })
})

test('PUT /api/panel/proxies/config reloads persisted eg-shared helper when DNS settings change', async (t) => {
  const root = makeTmpDir('kin-panel-')
  fs.mkdirSync(path.join(root, 'data', 'run', 'egress', 'eg-shared'), { recursive: true })
  fs.writeFileSync(
    path.join(root, 'data', 'run', 'egress', 'eg-shared', 'egress.json'),
    JSON.stringify({
      proxy_id: 'eg-shared',
      routes: [{ vm_ip: '100.64.0.2', proxy_url: 'socks5h://10.10.0.1:1080' }],
    }),
  )
  const pool = new ProxyPool({ db: makeStubDb() })
  pool.stopScheduler()
  const savedMock = process.env.KIN_CRS_MOCK
  delete process.env.KIN_CRS_MOCK
  t.after(() => {
    if (savedMock === undefined) delete process.env.KIN_CRS_MOCK
    else process.env.KIN_CRS_MOCK = savedMock
    pool.stopScheduler()
    fs.rmSync(root, { recursive: true, force: true })
  })
  pool.importLines('10.10.0.1:1080')
  const reloads = []
  let reqBody = {}
  let response = {}
  const handlePanel = createPanelHandler({
    cfg: { paths: { project: root }, vm: { id: null } },
    routingConfig: {},
    requireAuth(req) {
      req.panelRole = 'admin'
      req.panelUser = 'admin'
      return true
    },
    json(_res, status, payload) {
      response = { status, body: payload }
      return true
    },
    readBody: async () => reqBody,
    proxyPool: pool,
    ensureSharedEgress: async (_root, opts) => {
      reloads.push(opts)
      return { ok: true }
    },
  })
  reqBody = { dns_primary: '8.8.8.8:53', dns_disable_svcb_https: true }
  await handlePanel({ method: 'PUT', headers: {} }, {}, new URL('http://localhost/api/panel/proxies/config'))
  assert.equal(response.status, 200)
  assert.equal(reloads.length, 1)
  assert.equal(reloads[0].nodeId, '')
  assert.match(reloads[0].dnsUpstream, /^8\.8\.8\.8:53/)
  assert.deepEqual(reloads[0].dnsEmptyTypes, [64, 65])
  assert.ok(response.body.data.egress.some((e) => e.proxy_id === 'eg-shared' && e.ok === true))

  // Concurrency regression: a concurrent shared slot boot holding the per-proxy lock
  // appends a new route to egress.json before releasing; PUT /config must read
  // persistedEgressRoutes INSIDE the lock so the new route is never dropped.
  reloads.length = 0
  let markEntered
  const holderEntered = new Promise((resolve) => {
    markEntered = resolve
  })
  let releaseHolder
  const holderGate = new Promise((resolve) => {
    releaseHolder = resolve
  })
  const egressFile = path.join(root, 'data', 'run', 'egress', 'eg-shared', 'egress.json')
  const holder = reloadSharedEgress(root, {
    nodeId: '',
    start: async () => {
      markEntered()
      await holderGate
      fs.writeFileSync(
        egressFile,
        JSON.stringify({
          proxy_id: 'eg-shared',
          routes: [
            { vm_ip: '100.64.0.2', proxy_url: 'socks5h://10.10.0.1:1080' },
            { vm_ip: '100.64.0.3', proxy_url: 'socks5h://10.10.0.1:1080' },
          ],
        }),
      )
      return { ok: true }
    },
  })
  await holderEntered
  reqBody = { dns_primary: '1.1.1.1:53' }
  const putPromise = handlePanel(
    { method: 'PUT', headers: {} },
    {},
    new URL('http://localhost/api/panel/proxies/config'),
  )
  await new Promise((resolve) => setTimeout(resolve, 20))
  assert.equal(reloads.length, 0, 'PUT /config must wait for runExclusiveProxyEgress lock')
  releaseHolder()
  await Promise.all([holder, putPromise])
  assert.equal(response.status, 200)
  assert.equal(reloads.length, 1)
  assert.deepEqual(
    reloads[0].members.map((m) => m.ip).sort(),
    ['100.64.0.2', '100.64.0.3'],
    'in-lock reload must preserve routes added while waiting for the lock',
  )
})

test('ProxiesRepo.replaceAll/replaceAllAsync deduplicate IDs and coerce PG18 NOT NULL name + INTEGER columns', async (t) => {
  const fakePg = makeFakePgPool()
  const fakeRepo = new ProxiesRepo(makeStubDb(), { pgPool: fakePg })

  await fakeRepo.replaceAllAsync([
    null,
    { id: '   ', host: '10.9.0.1', port: 1080 },
    {
      id: 'px-b',
      host: '10.9.0.2',
      port: '1081',
      scheme: 'socks5',
      latency_ms: 42.9,
      consecutive_failures: -3,
    },
    { id: 10, scheme: 'local', name: null, latency_ms: Number.NaN },
    {
      id: ' px-b ',
      host: '10.9.0.9',
      port: 8080,
      scheme: 'http',
      latency_ms: 18.7,
      consecutive_failures: 2.8,
    },
  ])

  const inserts = fakePg.queries.filter((q) => /^INSERT INTO proxies\b/i.test(q.sql))
  assert.equal(inserts.length, 1, 'deduplicated 2 rows fit in a single chunk')
  const colCount = inserts[0].params.length / 2
  // Sorted ascending: '10' before 'px-b'
  assert.equal(inserts[0].params[0], '10')
  assert.equal(inserts[0].params[9], '10', 'missing name/host/port falls back to non-null string id')
  assert.equal(inserts[0].params[colCount + 0], 'px-b')
  assert.equal(inserts[0].params[colCount + 1], 'http', 'duplicate trimmed id keeps latest entry')
  assert.equal(inserts[0].params[colCount + 3], 8080)
  assert.equal(inserts[0].params[colCount + 13], 2)
  assert.equal(inserts[0].params[colCount + 14], 18)

  const namelessVals = proxyColumnValues({ id: null, name: null })
  assert.equal(namelessVals[0], null)
  assert.equal(namelessVals[9], '', 'name column is always a non-null string for PG18')

  // Real PG18 roundtrip: duplicate IDs, float latency_ms, and null name without host/port succeed without 23505/23502/22P02
  const testDb = await openTestDatabase({
    prefix: 'proxies_repo_replace',
    global: false,
  })
  t.after(async () => {
    await testDb.close()
  })
  const pgRepo = new ProxiesRepo(testDb.db, { pgPool: testDb.pgPool })
  await pgRepo.replaceAllAsync([
    {
      id: 'px-2',
      host: '10.8.0.2',
      port: 1080,
      scheme: 'socks5',
      latency_ms: 95.6,
    },
    {
      id: 'px-1',
      scheme: 'local',
      name: null,
      latency_ms: 12.4,
      consecutive_failures: '3',
    },
    {
      id: 'px-2',
      host: '10.8.0.22',
      port: 8888,
      scheme: 'http',
      latency_ms: 33.9,
    },
  ])
  const loadedAsync = await pgRepo.loadAllAsync()
  assert.deepEqual(
    loadedAsync.map((r) => ({
      id: r.id,
      scheme: r.scheme,
      port: r.port,
      name: r.name,
      latency_ms: r.latency_ms,
      consecutive_failures: r.consecutive_failures,
    })),
    [
      {
        id: 'px-1',
        scheme: 'local',
        port: null,
        name: 'px-1',
        latency_ms: 12,
        consecutive_failures: 3,
      },
      {
        id: 'px-2',
        scheme: 'http',
        port: 8888,
        name: '10.8.0.22:8888',
        latency_ms: 33,
        consecutive_failures: 0,
      },
    ],
  )

  // Sync replaceAll also deduplicates and handles null/empty safely against real PG18
  pgRepo.replaceAll([
    { id: 7, scheme: 'local', name: null },
    {
      id: '7',
      host: '10.8.0.7',
      port: 1087,
      scheme: 'socks5',
      latency_ms: 7.8,
    },
  ])
  const loadedSync = pgRepo.loadAll()
  assert.equal(loadedSync.length, 1)
  assert.equal(loadedSync[0].id, '7')
  assert.equal(loadedSync[0].host, '10.8.0.7')
  assert.equal(loadedSync[0].latency_ms, 7)

  await pgRepo.replaceAllAsync(null)
  assert.deepEqual(await pgRepo.loadAllAsync(), [])
})
